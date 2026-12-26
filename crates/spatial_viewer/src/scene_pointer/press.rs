//! Presses on the scene: which button began one, when each press and release
//! happens, and where a held one has the pointer.

use std::collections::VecDeque;

use bevy::ecs::system::SystemParam;
use bevy::prelude::*;
use spatial_viewer_ui::{Action, ControlInput, UiPointerInput};

use super::{PointerOwner, PointerTarget, Region, DRAG_MOTION_THRESHOLD};
use crate::video_controls::ray_plane_hit;

/// A motionless press held at least this long is a hold rather than a click.
const CLICK_HOLD_SECONDS: f32 = 0.35;

/// A button that presses.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum PressedBy {
    /// The action that selects.
    Select,
    /// The left button where it does not select, which the interface uses.
    LeftButton,
}

/// What a button did in a frame.
#[derive(Clone, Copy, Debug)]
struct ButtonFrame {
    down: bool,
    pressed: bool,
    released: bool,
}

impl ButtonFrame {
    /// How often it went up or down, having been down before or not. One
    /// that is down without a press belongs to something past, such as a
    /// menu that has closed since.
    fn turns(self, was_down: bool) -> usize {
        if !was_down && !self.pressed {
            return 0;
        }
        usize::from(was_down != self.down) + 2 * usize::from(self.pressed && self.released)
    }
}

/// The buttons that press.
#[derive(SystemParam)]
pub(super) struct PressInput<'w> {
    actions: ControlInput<'w>,
    buttons: UiPointerInput<'w>,
}

impl PressInput<'_> {
    fn frame(&self, by: PressedBy) -> ButtonFrame {
        match by {
            PressedBy::Select => ButtonFrame {
                down: self.actions.pressed(Action::Select),
                pressed: self.actions.just_pressed(Action::Select),
                released: self.actions.just_released(Action::Select),
            },
            PressedBy::LeftButton => ButtonFrame {
                down: self.buttons.primary_pressed(),
                pressed: self.buttons.primary_just_pressed(),
                released: self.buttons.primary_just_released(),
            },
        }
    }

    pub(super) fn pressed_now(&self) -> bool {
        [PressedBy::Select, PressedBy::LeftButton]
            .into_iter()
            .any(|by| self.frame(by).pressed)
    }
}

/// Where the pointer is, in each of the frames of reference it is asked for.
#[derive(Clone, Copy, Debug, Default)]
pub(super) struct Aim {
    pub(super) cursor: Option<Vec2>,
    pub(super) render_position: Option<Vec2>,
    pub(super) ray: Option<Ray3d>,
    pub(super) view_ray: Option<Vec3>,
}

/// The button that is down.
#[derive(Clone, Copy, Debug)]
struct Down {
    by: PressedBy,
    since: f32,
    travelled: f32,
}

/// A press or a release, as it happened.
#[derive(Clone, Debug)]
pub(super) enum Edge {
    Begin(Press),
    End { aim: Aim, clicks: bool },
}

/// The presses and releases, in order. Everyone reads the pointer once a
/// frame, so each frame tells one of them; the others wait.
#[derive(Debug, Default)]
pub(super) struct PressEdges {
    down: Option<Down>,
    waiting: VecDeque<Edge>,
}

impl PressEdges {
    /// Takes in a frame, `now`, in which the pointer moved by `travelled`.
    /// `held` is where the press held until now has the pointer, and `begin`
    /// a press where the pointer is.
    ///
    /// While a button is down, another one begins nothing.
    pub(super) fn read(
        &mut self,
        input: &PressInput,
        now: f32,
        travelled: f32,
        held: Aim,
        begin: &Press,
    ) {
        let mut ends_at = held;
        let mut turn = |edges: &mut Self, by| match edges.down.take() {
            Some(down) => edges.waiting.push_back(Edge::End {
                aim: std::mem::replace(&mut ends_at, begin.aim),
                clicks: down.travelled < DRAG_MOTION_THRESHOLD
                    && now - down.since < CLICK_HOLD_SECONDS,
            }),
            None => {
                edges.waiting.push_back(Edge::Begin(Press {
                    by,
                    ..begin.clone()
                }));
                edges.down = Some(Down {
                    by,
                    since: now,
                    travelled: 0.0,
                });
            }
        };
        let mut turns = 0;
        if let Some(down) = &mut self.down {
            down.travelled += travelled;
            let by = down.by;
            turns = input.frame(by).turns(true);
            for _ in 0..turns {
                turn(self, by);
            }
        }
        if self.down.is_none() && turns < 2 {
            let next = [PressedBy::Select, PressedBy::LeftButton]
                .into_iter()
                .map(|by| (by, input.frame(by).turns(false)))
                .find(|(_, turns)| *turns > 0);
            if let Some((by, turns)) = next {
                for _ in 0..turns {
                    turn(self, by);
                }
            }
        }
    }

    /// The next one to tell.
    pub(super) fn pop(&mut self) -> Option<Edge> {
        self.waiting.pop_front()
    }

    /// Everything that happened is told.
    pub(super) fn is_told(&self) -> bool {
        self.waiting.is_empty()
    }

    /// How far the pointer moved with the button down.
    pub(super) fn travelled(&self) -> f32 {
        self.down.map_or(0.0, |down| down.travelled)
    }

    #[cfg(test)]
    pub(super) fn hold_for_test(&mut self, travelled: f32) {
        self.down = Some(Down {
            by: PressedBy::Select,
            since: 0.0,
            travelled,
        });
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum PressPhase {
    Began,
    Held,
    Ended,
}

/// A press, and who has it.
#[derive(Clone, Debug)]
pub(super) struct Press {
    pub(super) owner: PointerOwner,
    pub(super) by: PressedBy,
    pub(super) phase: PressPhase,
    /// How far the pointer moved with it.
    pub(super) travelled: f32,
    /// It ended as a click: quick and motionless.
    pub(super) clicks: bool,
    /// Where it has the pointer.
    pub(super) aim: Aim,
    /// The plane through where it was made, square to the view then.
    square_on: GlobalTransform,
    /// Its last place on the window.
    cursor: Option<Vec2>,
    /// That place, from the window's cursor.
    offset: Vec2,
    /// A look-drag has had the cursor since.
    adrift: bool,
    /// Where that left the cursor.
    left_at: Option<Vec2>,
}

impl Press {
    /// One beginning where the pointer is, by a button still to be told.
    pub(super) fn beginning(owner: PointerOwner, aim: Aim, view: &GlobalTransform) -> Self {
        let at = owner.target().map_or(Vec3::ZERO, |hit| hit.point);
        let square_on = Transform::from_translation(at).with_rotation(view.rotation());
        Self {
            owner,
            by: PressedBy::Select,
            phase: PressPhase::Began,
            travelled: 0.0,
            clicks: false,
            aim,
            square_on: square_on.into(),
            cursor: aim.cursor,
            offset: Vec2::ZERO,
            adrift: false,
            left_at: None,
        }
    }

    /// Where a look-drag leaves the cursor: at its last place in the view,
    /// where that is what it goes on from.
    pub(super) fn returns_to(&self) -> Option<Vec2> {
        self.cursor
            .filter(|_| self.phase != PressPhase::Ended && !self.stays_in_world())
    }

    /// Whether the pointer stays with a spot in the world when the view turns
    /// (on a slider, a window or a plugin's primitive), rather than with its
    /// place in the view.
    fn stays_in_world(&self) -> bool {
        self.owner.target().is_some_and(|hit| match hit.target {
            PointerTarget::Surface(_) => hit.region != Region::Handle,
            PointerTarget::PluginPrimitive { .. } => true,
            _ => false,
        })
    }

    /// The plane the pointer is followed on, for what has one.
    fn plane(&self, surfaces: &Query<&GlobalTransform>) -> Option<GlobalTransform> {
        let hit = self.owner.target()?;
        match hit.target {
            PointerTarget::Surface(surface) => surfaces.get(surface).ok().copied(),
            PointerTarget::PluginPrimitive { .. } => Some(self.square_on),
            _ => None,
        }
    }

    /// Follows the window's cursor for a frame. After a look-drag, which
    /// leaves the cursor somewhere else and the view turned, the pointer goes
    /// on as if it were still on what it holds.
    pub(super) fn follow(
        &mut self,
        cursor: Option<Vec2>,
        surfaces: &Query<&GlobalTransform>,
        on_window: impl Fn(Vec3) -> Option<Vec2>,
        aim_at: impl Fn(Vec2) -> Aim,
    ) {
        let plane = self.plane(surfaces);
        let stays_in_world = self.stays_in_world();
        let hit = match &mut self.owner {
            PointerOwner::Target(hit) => Some(hit),
            _ => None,
        };
        self.aim = Aim::default();
        let Some(cursor) = cursor else {
            return;
        };
        if self.adrift {
            let spot = match (plane, &hit) {
                (Some(plane), Some(hit)) if stays_in_world => {
                    on_window(plane.transform_point(hit.local.extend(0.0)))
                }
                _ => self.cursor,
            };
            let left_at = self.left_at.take().unwrap_or(cursor);
            // Behind the viewer, it is out of reach until they turn back.
            let Some(spot) = spot else {
                return;
            };
            self.offset = spot - left_at;
            self.adrift = false;
        }
        self.cursor = Some(cursor + self.offset);
        self.aim = aim_at(cursor + self.offset);
        if let (Some(ray), Some(plane), Some(hit)) = (self.aim.ray, plane, hit) {
            if let Some(local) = ray_plane_hit(ray.origin, *ray.direction, &plane) {
                hit.local = local;
                hit.point = plane.transform_point(local.extend(0.0));
                hit.distance = hit.point.distance(ray.origin);
            }
        }
    }

    /// A look-drag has the cursor, for one more frame: whoever holds the
    /// press has none, so nothing held moves by it.
    pub(super) fn drift(&mut self, cursor: Option<Vec2>, surfaces: &Query<&GlobalTransform>) {
        self.aim = Aim::default();
        self.left_at = cursor;
        if std::mem::replace(&mut self.adrift, true) {
            return;
        }
        // What it holds may have moved since the pointer was last on it, as a
        // slider's knob does under the pointer.
        let plane = self.plane(surfaces);
        if let (Some(plane), PointerOwner::Target(hit)) = (plane, &mut self.owner) {
            let inverse = plane.to_matrix().inverse();
            hit.local = inverse.transform_point3(hit.point).truncate();
        }
    }
}
