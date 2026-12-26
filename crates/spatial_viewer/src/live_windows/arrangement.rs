//! Where every window is, as undo keeps it: which windows are in the world,
//! each pinned at a pose or docked in a slot of the screen, and where the
//! screen is. The record follows the world each frame; undo and redo hand
//! back an earlier record to restore, which brings back windows deleted
//! since. A window that has closed since cannot come back, and the user is
//! told so.
//!
//! The history (`crate::arrangement_history`) makes a step of every change
//! to the record except those it is to take as they are: what a restore
//! did, and windows closing on their own, which are the applications'
//! doing.

use std::collections::{HashMap, HashSet};

use crate::discover_world::DiscoverGalleryBillboard;
use crate::window_frame::WindowFrame;
use bevy::prelude::*;
use desktop_windows::{list_windows, WindowId, WindowInfo};
use spatial_viewer_ui::{DiscoverInWorld, ViewSettings, ViewerNotices};

use super::keyboard::LiveWindowKeyboard;
use super::placement::{spawn_screen, start_window};
use super::{remove_window, spawn_live_window, LiveScreen, LiveWindow, LiveWindowAssets};
use crate::FlyCamera;

#[derive(Clone, Copy, Debug, PartialEq)]
enum WindowAnchor {
    Pinned(Transform),
    /// In this slot of the screen.
    Docked(usize),
}

#[derive(Clone, Debug)]
struct PlacedWindow {
    id: WindowId,
    /// Tells the window apart from a later one given the same id.
    process_id: u32,
    /// For telling the user about it.
    title: String,
    anchor: WindowAnchor,
    size: UVec2,
}

/// Every window's place, in id order.
#[derive(Clone, Debug, Default)]
pub(crate) struct WindowArrangementSnapshot {
    windows: Vec<PlacedWindow>,
    /// The screen's pose, while it holds windows.
    screen: Option<Transform>,
    gallery_size: UVec2,
    // Opening or summoning the gallery starts a fresh placement. A move
    // within this placement is an edit, just like moving a window.
    gallery: Option<Gallery>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct Gallery {
    placement: (Entity, u32),
    pose: Transform,
}

impl WindowArrangementSnapshot {
    /// Earlier edits can still change the size, but cannot take the panel
    /// back to the player's previous location.
    pub(crate) fn adopt_gallery_placement(&mut self, latest: &Self) -> bool {
        if self.gallery.map(|g| g.placement) == latest.gallery.map(|g| g.placement) {
            return false;
        }
        self.gallery = latest.gallery;
        true
    }
}

/// The same windows in the same places. Titles are left out: applications
/// retitle their windows as they please, which moves nothing.
impl PartialEq for WindowArrangementSnapshot {
    fn eq(&self, other: &Self) -> bool {
        self.screen == other.screen
            && self.gallery_size == other.gallery_size
            && self.gallery == other.gallery
            && self.windows.len() == other.windows.len()
            && self
                .windows
                .iter()
                .zip(&other.windows)
                .all(|(own, theirs)| {
                    own.id == theirs.id
                        && own.process_id == theirs.process_id
                        && own.size == theirs.size
                        && own.anchor == theirs.anchor
                })
    }
}

#[derive(Resource, Default)]
pub(crate) struct WindowArrangement {
    current: WindowArrangementSnapshot,
    /// Moves on with every change to `current`.
    revision: u64,
    /// Application replies and closures pending the next history sample.
    changed_by_app: HashSet<WindowId>,
    restore: Option<WindowArrangementSnapshot>,
}

impl WindowArrangement {
    pub(crate) fn revision(&self) -> u64 {
        self.revision
    }

    pub(crate) fn snapshot(&self) -> &WindowArrangementSnapshot {
        &self.current
    }

    /// A restore is asked for and not carried out yet.
    pub(crate) fn restoring(&self) -> bool {
        self.restore.is_some()
    }

    /// Asks for the world to be put back as `snapshot` has it.
    pub(crate) fn request_restore(&mut self, snapshot: WindowArrangementSnapshot) {
        self.restore = Some(snapshot);
    }

    pub(super) fn adopt_window(&mut self, id: WindowId) {
        self.changed_by_app.insert(id);
    }

    /// Update only the affected windows, leaving any simultaneous user
    /// edits for the history to compare. Removing a member also closes up
    /// its slot and may remove the screen entirely.
    pub(crate) fn adopt_into(&mut self, baseline: &mut WindowArrangementSnapshot) -> bool {
        if self.changed_by_app.is_empty() {
            return false;
        }
        // Resolve closures before copying final slot numbers. Several
        // docked clients may disappear or answer in the same frame.
        let changed = &self.changed_by_app;
        let mut removed = Vec::new();
        baseline.windows.retain(|old| {
            let closed =
                changed.contains(&old.id) && !self.current.windows.iter().any(|w| w.id == old.id);
            if closed {
                if let WindowAnchor::Docked(slot) = old.anchor {
                    removed.push(slot);
                }
            }
            !closed
        });
        if !removed.is_empty() {
            baseline.screen = self.current.screen;
        }
        for old in &mut baseline.windows {
            if let WindowAnchor::Docked(slot) = &mut old.anchor {
                *slot -= removed.iter().filter(|&&gone| gone < *slot).count();
                if changed.contains(&old.id) {
                    baseline.screen = self.current.screen;
                }
            }
            if changed.contains(&old.id) {
                if let Some(latest) = self.current.windows.iter().find(|w| w.id == old.id) {
                    *old = latest.clone();
                }
            }
        }
        self.changed_by_app.clear();
        true
    }

    fn record(&mut self, snapshot: WindowArrangementSnapshot) {
        if snapshot != self.current {
            self.revision += 1;
        }
        // Kept even when equal, for fresh titles.
        self.current = snapshot;
    }
}

/// Records where the windows are now.
pub(crate) fn track_window_arrangement(
    mut arrangement: ResMut<WindowArrangement>,
    windows: Query<(Entity, &LiveWindow, &Transform)>,
    screens: Query<(&LiveScreen, &Transform)>,
    frames: Query<&WindowFrame>,
    gallery: Query<(Entity, &Transform, &WindowFrame), With<DiscoverGalleryBillboard>>,
    pause: Res<spatial_viewer_ui::PauseMenuState>,
    settings: Res<ViewSettings>,
) {
    // Keep only the item being dragged at its last settled pose. An
    // unrelated app may close or reply meanwhile, and its adoption must
    // be consumed now, before the user's button-up.
    let screen = screens.iter().next();
    let members: &[Entity] = screen.map_or(&[], |(screen, _)| &screen.members);
    let mut placed: Vec<PlacedWindow> = windows
        .iter()
        .map(|(entity, window, pose)| {
            if frames.get(entity).is_ok_and(|frame| frame.resizing) {
                if let Some(previous) = arrangement
                    .current
                    .windows
                    .iter()
                    .find(|w| w.id == window.id)
                {
                    return previous.clone();
                }
            }
            let prediction = window
                .pending
                .filter(|request| request.waiting_since.is_some());
            PlacedWindow {
                id: window.id,
                process_id: window.process_id,
                title: window.title.clone(),
                size: prediction.map_or(window.frame_size, |pending| pending.size),
                anchor: match members.iter().position(|member| *member == entity) {
                    Some(slot) => WindowAnchor::Docked(slot),
                    None => {
                        // Keep the intended pose even when the client hasn't
                        // committed the requested size at button-up.
                        let pose = prediction
                            .map_or(*pose, |pending| pending.pose(window.frame_size, *pose));
                        WindowAnchor::Pinned(pose)
                    }
                },
            }
        })
        .collect();
    placed.sort_by_key(|window| window.id);
    let gallery = gallery.single().ok().and_then(|(entity, pose, frame)| {
        if frame.resizing {
            arrangement.current.gallery
        } else {
            Some(Gallery {
                placement: (entity, pause.discover_requests),
                pose: *pose,
            })
        }
    });
    let screen = if members
        .iter()
        .any(|&id| frames.get(id).is_ok_and(|frame| frame.resizing))
    {
        arrangement.current.screen
    } else {
        screen
            .filter(|(screen, _)| !screen.members.is_empty())
            .map(|(_, pose)| *pose)
    };
    arrangement.record(WindowArrangementSnapshot {
        windows: placed,
        gallery_size: settings.discover_size,
        gallery,
        screen,
    });
}

/// Each window's own pose, apart from the screens' and the camera's.
type WindowPoses<'w, 's> = Query<
    'w,
    's,
    (Entity, &'static mut LiveWindow, &'static mut Transform),
    (Without<LiveScreen>, Without<FlyCamera>),
>;

/// The screens' poses.
type ScreenPoses<'w, 's> = Query<
    'w,
    's,
    &'static mut Transform,
    (With<LiveScreen>, Without<LiveWindow>, Without<FlyCamera>),
>;

type GalleryPose<'w, 's> = Query<
    'w,
    's,
    (
        &'static mut Transform,
        &'static mut WindowFrame,
        &'static mut crate::manual_spacing::Placeable,
    ),
    (
        With<DiscoverGalleryBillboard>,
        Without<LiveWindow>,
        Without<LiveScreen>,
    ),
>;

#[derive(bevy::ecs::system::SystemParam)]
pub(super) struct GalleryRestore<'w, 's> {
    settings: ResMut<'w, ViewSettings>,
    in_world: ResMut<'w, DiscoverInWorld>,
    gallery: GalleryPose<'w, 's>,
}

impl GalleryRestore<'_, '_> {
    fn restore(&mut self, target: &WindowArrangementSnapshot) {
        self.settings.discover_size = target.gallery_size;
        self.in_world.size = target.gallery_size;
        if let Ok((mut pose, mut frame, mut placeable)) = self.gallery.single_mut() {
            if let Some(saved) = target.gallery {
                *pose = saved.pose;
            }
            if frame.geometry.pixels != target.gallery_size {
                frame.geometry = super::FramedSurfaceGeometry::from_pixel_size(
                    target.gallery_size,
                    frame.geometry.pixel_world_size,
                );
                *placeable = frame.geometry.placeable();
            }
        }
    }
}

/// Puts the world back as an undo or redo asked: takes out windows the
/// record does not have, starts again the ones it has that are not in the
/// world, and anchors each where the record says. A window that cannot be
/// started again is left out, and the user told why.
pub(super) fn restore_window_arrangement(
    clock: Res<Time<Real>>,
    mut commands: Commands,
    mut arrangement: ResMut<WindowArrangement>,
    mut notices: ResMut<ViewerNotices>,
    assets: Res<LiveWindowAssets>,
    mut materials: ResMut<Assets<StandardMaterial>>,
    mut windows: WindowPoses,
    mut screens: Query<&mut LiveScreen>,
    mut screen_poses: ScreenPoses,
    mut keyboard: ResMut<LiveWindowKeyboard>,
    mut gallery: GalleryRestore,
) {
    let Some(target) = arrangement.restore.take() else {
        return;
    };
    gallery.restore(&target);
    let mut present: HashMap<WindowId, Entity> = windows
        .iter()
        .map(|(entity, window, _)| (window.id, entity))
        .collect();
    present.retain(|id, entity| {
        let kept = target.windows.iter().any(|placed| placed.id == *id);
        if !kept {
            remove_window(*entity, &mut commands, &mut screens, &mut keyboard);
        }
        kept
    });
    let missing: Vec<&PlacedWindow> = target
        .windows
        .iter()
        .filter(|placed| !present.contains_key(&placed.id))
        .collect();
    let listed = if missing.is_empty() {
        Vec::new()
    } else {
        list_windows().unwrap_or_else(|error| {
            warn!("cannot list windows to bring them back: {error}");
            Vec::new()
        })
    };
    for placed in missing {
        arrangement.adopt_window(placed.id);
        match bring_back(placed, &listed) {
            Ok(info) => match start_window(info) {
                Ok(started) => {
                    // A docked window moves into its slot when the screen is
                    // next laid out.
                    let pose = match placed.anchor {
                        WindowAnchor::Pinned(pose) => pose,
                        WindowAnchor::Docked(_) => Transform::IDENTITY,
                    };
                    if started.frame_size != placed.size
                        && started.capture.resize_limits().is_some()
                    {
                        if let Err(error) = started
                            .capture
                            .request_resize(placed.size.to_array(), false)
                        {
                            notices.post(format!("Could not resize {}: {error}", placed.title));
                        }
                    }
                    let entity =
                        spawn_live_window(&mut commands, &assets, &mut materials, started, pose);
                    present.insert(placed.id, entity);
                }
                Err(error) => {
                    notices.post(format!("Could not bring back {}: {error}", placed.title));
                }
            },
            Err(reason) => notices.post(format!("Could not bring back {}: {reason}", placed.title)),
        }
    }

    let mut docked: Vec<(usize, Entity)> = Vec::new();
    for placed in &target.windows {
        let Some(&entity) = present.get(&placed.id) else {
            continue;
        };
        if let Ok((_, mut window, mut transform)) = windows.get_mut(entity) {
            // A restore supplies the final pose, even when it repeats a
            // request that the drag has already sent. A late reply must
            // never shift this pose by applying the old edge again.
            let outstanding = window.pending.take();
            if outstanding.is_some() || window.frame_size != placed.size {
                if window.capture.resize_limits().is_some() {
                    match window.capture.request_resize(placed.size.to_array(), false) {
                        Ok(size) => {
                            window.pending = Some(super::PendingResize {
                                waiting_since: Some(clock.elapsed()),
                                size: UVec2::from_array(size),
                                edge: None,
                            });
                        }
                        Err(error) => {
                            notices.post(format!("Could not resize {}: {error}", placed.title))
                        }
                    }
                }
                arrangement.adopt_window(placed.id);
            }
            if let WindowAnchor::Pinned(pose) = placed.anchor {
                *transform = pose;
            }
        }
        if let WindowAnchor::Docked(slot) = placed.anchor {
            docked.push((slot, entity));
        }
    }
    docked.sort_by_key(|(slot, _)| *slot);
    let members: Vec<Entity> = docked.into_iter().map(|(_, entity)| entity).collect();
    match screens.iter_mut().next() {
        // Left empty, it goes when the screens are next laid out.
        Some(mut screen) => screen.members = members,
        None => {
            if let (Some(pose), false) = (target.screen, members.is_empty()) {
                spawn_screen(&mut commands, &assets, pose, members);
            }
        }
    }
    if let (Some(pose), Some(mut screen_pose)) = (target.screen, screen_poses.iter_mut().next()) {
        *screen_pose = pose;
    }
}

/// The window `placed` records, if it is still open: the same id in the same
/// program.
fn bring_back<'a>(
    placed: &PlacedWindow,
    listed: &'a [WindowInfo],
) -> Result<&'a WindowInfo, &'static str> {
    listed
        .iter()
        .find(|info| info.id == placed.id && info.process_id == placed.process_id)
        .ok_or("the window is closed")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn snapshot(titles: [&str; 2], first: WindowAnchor) -> WindowArrangementSnapshot {
        WindowArrangementSnapshot {
            windows: vec![
                PlacedWindow {
                    id: WindowId::for_tests(1),
                    process_id: 1,
                    size: UVec2::new(640, 480),
                    title: titles[0].to_owned(),
                    anchor: first,
                },
                PlacedWindow {
                    id: WindowId::for_tests(2),
                    process_id: 1,
                    size: UVec2::new(640, 480),
                    title: titles[1].to_owned(),
                    anchor: WindowAnchor::Docked(0),
                },
            ],
            screen: Some(Transform::IDENTITY),
            gallery_size: ViewSettings::DEFAULT_DISCOVER_SIZE,
            gallery: None,
        }
    }

    #[test]
    fn undo_a_first_resize_returns_to_where_discover_opened() {
        use crate::arrangement_history::ArrangementHistory;
        use crate::folders::ManualArrangement;
        let mut windows = WindowArrangement::default();
        let mut catalog = ManualArrangement::default();
        let mut history = ArrangementHistory::default();
        let mut layout = snapshot(["a", "b"], WindowAnchor::Pinned(Transform::IDENTITY));
        windows.record(layout.clone());
        history.record(&catalog, &mut windows);
        let opened = Transform::from_xyz(3., 1., -6.);
        layout.gallery = Some(Gallery {
            placement: (Entity::PLACEHOLDER, 1),
            pose: opened,
        });
        windows.record(layout.clone());
        history.record(&catalog, &mut windows);
        assert!(!history.can_undo());
        layout.gallery.as_mut().unwrap().pose = Transform::from_xyz(4., 1., -6.);
        layout.gallery_size.x += 300;
        windows.record(layout);
        history.record(&catalog, &mut windows);
        assert!(history.undo(&mut catalog, &mut windows));
        let restored = windows.restore.unwrap();
        assert_eq!(restored.gallery.unwrap().pose, opened);
        assert_eq!(restored.gallery_size, ViewSettings::DEFAULT_DISCOVER_SIZE);
        assert!(!history.can_undo());
    }

    #[test]
    fn a_retitled_window_has_not_moved() {
        let pinned = WindowAnchor::Pinned(Transform::from_xyz(1.0, 2.0, 3.0));
        assert_eq!(
            snapshot(["a", "b"], pinned),
            snapshot(["a (2 new)", "b"], pinned)
        );
        assert_ne!(
            snapshot(["a", "b"], pinned),
            snapshot(["a", "b"], WindowAnchor::Docked(1))
        );
    }

    #[test]
    fn undo_puts_windows_back_and_takes_what_came_back_as_it_is() {
        use crate::arrangement_history::ArrangementHistory;
        use crate::folders::ManualArrangement;

        let pinned_at = |x| WindowAnchor::Pinned(Transform::from_xyz(x, 0.0, 0.0));
        let mut catalog = ManualArrangement::default();
        let mut windows = WindowArrangement::default();
        let mut history = ArrangementHistory::default();
        windows.record(snapshot(["a", "b"], pinned_at(0.0)));
        history.record(&catalog, &mut windows);
        // The user moves a window.
        windows.record(snapshot(["a", "b"], pinned_at(5.0)));
        history.record(&catalog, &mut windows);

        assert!(history.undo(&mut catalog, &mut windows));
        assert_eq!(
            windows
                .restore
                .as_ref()
                .map(|target| target.windows[0].anchor),
            Some(pinned_at(0.0))
        );
        history.record(&catalog, &mut windows);
        assert!(history.can_redo(), "waiting for the restore is no step");

        // The restore runs; one window could not come back.
        let mut restored = windows.restore.take().expect("asked for");
        windows.adopt_window(restored.windows.pop().unwrap().id);
        windows.record(restored);
        history.record(&catalog, &mut windows);
        assert!(history.can_redo(), "what came back is no new step");

        assert!(history.redo(&mut catalog, &mut windows));
        assert_eq!(
            windows
                .restore
                .as_ref()
                .map(|target| target.windows[0].anchor),
            Some(pinned_at(5.0))
        );
    }
}

#[cfg(all(test, target_os = "linux"))]
mod resize_tests;
