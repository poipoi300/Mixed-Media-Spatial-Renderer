//! A history entry reverses one command or completed gesture. Picture and
//! folder edits keep their catalog snapshot. Windows contribute what the user
//! asked for before and after, never what an application made of it.
use bevy::prelude::*;
use spatial_viewer_ui::{Action, ControlInput, EditControls, EditRequest, PauseMenuState};

use crate::folders::{ArrangementSnapshot, ManualArrangement};
use crate::live_windows::{Client, WindowEdit};
use crate::scene_pointer::ScenePointer;

const MAX_UNDO_STEPS: usize = 100;

#[derive(Default)]
struct Step {
    pictures: Option<ArrangementSnapshot>,
    windows: Vec<WindowEdit>,
}

#[derive(Resource, Default)]
pub(crate) struct ArrangementHistory {
    current: Option<ArrangementSnapshot>,
    view: u64,
    undo: Vec<Step>,
    redo: Vec<Step>,
    // Moves and deletes may include both pictures and windows.
    gesture: Vec<WindowEdit>,
    pub(crate) row_shown: bool,
    pub(crate) gallery_shown: Option<(Entity, u32)>,
    pub(crate) request: Option<EditRequest>,
}

impl ArrangementHistory {
    pub(crate) fn can_undo(&self) -> bool {
        self.undo.iter().any(|step| self.has_target(step))
    }

    pub(crate) fn can_redo(&self) -> bool {
        self.redo.iter().any(|step| self.has_target(step))
    }

    #[cfg(all(test, target_os = "linux"))]
    pub(crate) fn depths(&self) -> [usize; 2] {
        [self.undo.len(), self.redo.len()]
    }

    fn has_target(&self, step: &Step) -> bool {
        step.pictures.is_some()
            || step.windows.iter().any(|edit| match edit {
                WindowEdit::Window { .. } => true,
                WindowEdit::Row { .. } => self.row_shown,
                WindowEdit::Gallery { shown, wishes } => {
                    wishes[0].1.is_some() || self.gallery_shown == Some(*shown)
                }
            })
    }

    /// The application closed this window: no step can reach it again.
    pub(crate) fn forget(&mut self, closed: Client) {
        let prune = |edits: &mut Vec<WindowEdit>| {
            edits.retain(
                |edit| !matches!(edit, WindowEdit::Window { client, .. } if *client == closed),
            );
            let is = |edit: &WindowEdit| matches!(edit, WindowEdit::Window { .. });
            let moved = edits.iter().any(is);
            edits.retain(|edit| moved || !matches!(edit, WindowEdit::Row { follows: true, .. }));
        };
        prune(&mut self.gesture);
        for steps in [&mut self.undo, &mut self.redo] {
            steps.iter_mut().for_each(|step| prune(&mut step.windows));
            steps.retain(|step| step.pictures.is_some() || !step.windows.is_empty());
        }
    }

    pub(crate) fn selected(&mut self, edit: WindowEdit) {
        self.gesture.push(edit);
    }

    /// An independent command can finish while a selection is still held.
    pub(crate) fn window(&mut self, windows: Vec<WindowEdit>) {
        self.push(Step {
            pictures: None,
            windows,
        });
    }

    fn push(&mut self, step: Step) {
        if step.pictures.is_none() && step.windows.is_empty() {
            return;
        }
        self.undo.push(step);
        if self.undo.len() > MAX_UNDO_STEPS {
            self.undo.remove(0);
        }
        self.redo.clear();
    }

    pub(crate) fn record(&mut self, arrangement: &ManualArrangement) {
        if self.view != arrangement.view() {
            *self = Self {
                view: arrangement.view(),
                ..default()
            };
        }
        let mut step = Step {
            windows: std::mem::take(&mut self.gesture),
            pictures: None,
        };
        if self
            .current
            .as_ref()
            .is_none_or(|s| s.revision != arrangement.revision())
        {
            let next = arrangement.snapshot();
            step.pictures = self
                .current
                .take()
                .filter(|old| old.contents != next.contents);
            self.current = Some(next);
        }
        self.push(step);
    }

    /// Goes one step back or forward. `apply` says whether the windows'
    /// wishes changed anything; a step that changes nothing is dropped, and
    /// the next one is taken instead.
    pub(crate) fn step(
        &mut self,
        arrangement: &mut ManualArrangement,
        back: bool,
        mut apply: impl FnMut(&[WindowEdit]) -> bool,
    ) -> bool {
        self.record(arrangement);
        let (from, to) = if back {
            (&mut self.undo, &mut self.redo)
        } else {
            (&mut self.redo, &mut self.undo)
        };
        while let Some(mut step) = from.pop() {
            let changed = !step.windows.is_empty() && apply(&step.windows);
            step.pictures = step.pictures.map(|snapshot| {
                arrangement.restore(&snapshot);
                self.current
                    .replace(arrangement.snapshot())
                    .expect("recorded before stepping")
            });
            if changed || step.pictures.is_some() {
                to.push(step);
                return true;
            }
        }
        false
    }
}

/// Takes the edit pill's buttons and the undo and redo keys, and publishes
/// whether there is anything to undo or redo. The keys wait while a menu is
/// open or a drag is changing the arrangement.
pub(crate) fn apply_edit_requests(
    input: ControlInput,
    pause_menu: Res<PauseMenuState>,
    pointer: Res<ScenePointer>,
    mut history: ResMut<ArrangementHistory>,
    mut controls: ResMut<EditControls>,
) {
    let key_request = || {
        if pause_menu.paused || pointer.holds() {
            None
        } else if input.just_pressed(Action::Redo) {
            Some(EditRequest::Redo)
        } else if input.just_pressed(Action::Undo) {
            Some(EditRequest::Undo)
        } else {
            None
        }
    };
    if let Some(request) = controls.take_request().or_else(key_request) {
        history.request = Some(request);
    }
    let (can_undo, can_redo) = (history.can_undo(), history.can_redo());
    if controls.can_undo != can_undo || controls.can_redo != can_redo {
        controls.can_undo = can_undo;
        controls.can_redo = can_redo;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::folders::ManualPlacement;

    #[test]
    fn undo_and_redo_walk_the_steps_and_a_new_step_drops_the_redos() {
        let mut arrangement = ManualArrangement::default();
        let mut history = ArrangementHistory::default();
        history.record(&arrangement);
        arrangement.place(1, ManualPlacement::Loose(Vec3::X));
        history.record(&arrangement);
        arrangement.place(1, ManualPlacement::Loose(Vec3::Y));
        // Not yet recorded: undo takes it as the newest step.
        assert!(history.step(&mut arrangement, true, |_| unreachable!()));
        assert_eq!(
            arrangement.placement(1),
            Some(&ManualPlacement::Loose(Vec3::X))
        );
        assert!(history.step(&mut arrangement, true, |_| unreachable!()));
        assert_eq!(arrangement.placement(1), None);
        assert!(!history.step(&mut arrangement, true, |_| unreachable!()));

        assert!(history.step(&mut arrangement, false, |_| unreachable!()));
        assert_eq!(
            arrangement.placement(1),
            Some(&ManualPlacement::Loose(Vec3::X))
        );
        arrangement.place(2, ManualPlacement::Loose(Vec3::Z));
        history.record(&arrangement);
        assert!(!history.can_redo());
        assert!(history.can_undo());
    }

    #[test]
    fn pictures_and_windows_share_a_gesture_and_the_hundred_step_limit() {
        let row = || WindowEdit::Row {
            stands: default(),
            follows: false,
        };
        let mut history = ArrangementHistory::default();
        let mut arrangement = ManualArrangement::default();
        history.record(&arrangement);
        for _ in 0..100 {
            history.window(vec![row()]);
        }
        history.selected(row());
        arrangement.place(1, ManualPlacement::Loose(Vec3::Y));
        history.record(&arrangement);
        let mut visited = 0;
        let mut apply = |edits: &[WindowEdit]| {
            visited += edits.len();
            true
        };
        assert!(history.step(&mut arrangement, true, &mut apply));
        assert!(arrangement.placement(1).is_none());
        assert!(history.step(&mut arrangement, false, &mut apply));
        assert!(arrangement.placement(1).is_some());
        for _ in 0..100 {
            assert!(history.step(&mut arrangement, true, &mut apply));
        }
        assert!(!history.step(&mut arrangement, true, &mut apply));
        assert_eq!(visited, 102);
    }

    #[test]
    fn a_new_view_starts_a_fresh_history() {
        let mut arrangement = ManualArrangement::default();
        let mut history = ArrangementHistory::default();
        history.record(&arrangement);
        arrangement.place(1, ManualPlacement::Loose(Vec3::X));
        history.record(&arrangement);
        assert!(history.can_undo());
        arrangement.start_view(Default::default(), 0);
        history.record(&arrangement);
        assert!(!history.can_undo());
        assert!(!history.step(&mut arrangement, true, |_| unreachable!()));
    }
}
