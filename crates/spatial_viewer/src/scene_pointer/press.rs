//! Presses on the scene: what began one, how it goes on and ends, and where a
//! held one has the pointer.
//!
//! A frame has at most one press or release
//! ([`InputFrames`](spatial_viewer_ui::InputFrames)), with the pointer where
//! it was then.

use bevy::ecs::system::SystemParam;
use bevy::prelude::*;
use spatial_viewer_ui::{Action, ControlInput, Input, InputTime, PanelButton, UiPointerInput};

use super::{PointerOwner, PointerTarget, Region, DRAG_MOTION_THRESHOLD};
use crate::video_controls::ray_plane_hit;

/// A motionless press held at least this long is a hold rather than a click.
const CLICK_HOLD_SECONDS: f64 = 0.35;

/// The most a system moves its cursor for a move of the mouse, whose own
/// motion is in other units, before the system sped it up.
const CURSOR_GAIN: f32 = 4.0;

/// What a click is on, and where on it.
pub(super) type Clicked = (PointerTarget, Region);

/// The keys and buttons that press.
#[derive(SystemParam)]
pub(super) struct PressInput<'w> {
    actions: ControlInput<'w>,
    pointer: UiPointerInput<'w>,
    time: InputTime<'w>,
}

impl PressInput<'_> {
    /// What began a press this frame, and whether it selects: the interface's
    /// button presses as well where something else selects.
    fn began(&self) -> Option<(Input, bool)> {
        let selects = self.actions.pressed_by(Action::Select);
        let presses = self.pointer.primary_just_pressed();
        selects
            .map(|by| (by, true))
            .or(presses.then_some((Input::INTERFACE, false)))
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
    /// The key or button that began it, which ends it, whatever else is
    /// pressed or bound to select meanwhile.
    by: Input,
    pub(super) selects: bool,
    since: f64,
    pub(super) phase: PressPhase,
    /// How far the pointer moved with it.
    pub(super) travelled: f32,
    /// It is a click so far: quick and motionless, with no turn of the view or
    /// of the wheel, which take what is held along.
    pub(super) is_click: bool,
    /// What a click with it is on: its owner, or what an arrow of the
    /// translate gizmo covers, for which a click means nothing.
    pub(super) clicks_on: PointerOwner,
    /// It adds to the selection: no part of a double-click.
    stands_alone: bool,
    /// Where it has the pointer.
    pub(super) aim: Aim,
    /// How the view was turned when it was made.
    view_turn: Quat,
    /// The plane through where it was made, square to the view then.
    square_on: GlobalTransform,
    /// Its last place on the window.
    cursor: Option<Vec2>,
    /// That place, as its direction in the view when a look-drag took the
    /// cursor: the window may change its size meanwhile.
    seen: Option<Vec3>,
    /// That place, from the window's cursor.
    offset: Vec2,
    /// A look-drag has had the cursor since the system last told its place.
    adrift: bool,
    /// Where the viewer put the cursor then.
    left_at: Option<Vec2>,
    /// Where the cursor was when the look began.
    looked_from: Option<Vec2>,
}

impl Press {
    /// The one that begins this frame, if any, where the pointer is.
    pub(super) fn beginning(
        input: &PressInput,
        owner: &PointerOwner,
        aim: Aim,
        view: &Transform,
    ) -> Option<Self> {
        let (by, selects) = input.began()?;
        let mut press = Self::new(owner.clone(), by, aim, view);
        press.selects = selects;
        press.stands_alone = input.actions.pressed(Action::AddToSelection);
        press.since = input.time.seconds();
        Some(press)
    }

    pub(super) fn new(owner: PointerOwner, by: Input, aim: Aim, view: &Transform) -> Self {
        let at = owner.target().map_or(Vec3::ZERO, |hit| hit.point);
        let square_on = Transform::from_translation(at).with_rotation(view.rotation);
        Self {
            clicks_on: owner.clone(),
            stands_alone: false,
            owner,
            by,
            selects: true,
            since: 0.0,
            phase: PressPhase::Began,
            travelled: 0.0,
            is_click: true,
            aim,
            view_turn: view.rotation,
            square_on: square_on.into(),
            cursor: aim.cursor,
            seen: None,
            offset: Vec2::ZERO,
            adrift: false,
            left_at: None,
            looked_from: None,
        }
    }

    /// Goes on for a frame in which the pointer moved by `travelled` and the
    /// `wheel` turned, in this `view`, or ends.
    pub(super) fn go_on(
        &mut self,
        input: &PressInput,
        travelled: f32,
        wheel: &[f32],
        view: &Transform,
    ) {
        self.travelled += travelled;
        self.is_click &= self.travelled < DRAG_MOTION_THRESHOLD
            && input.time.seconds() - self.since < CLICK_HOLD_SECONDS
            && wheel.is_empty()
            && view.rotation == self.view_turn;
        self.phase = if input.actions.is_down(self.by) {
            PressPhase::Held
        } else {
            PressPhase::Ended
        };
    }

    /// Ends where it is, as no click.
    pub(super) fn let_go(&mut self) {
        self.phase = PressPhase::Ended;
        self.is_click = false;
    }

    /// What in the scene it clicked and when it came, if the click can be part
    /// of a double-click.
    pub(super) fn plain_click(&self) -> Option<(Clicked, f64)> {
        let is_plain = self.is_click && self.selects && !self.stands_alone;
        let on = self.clicks_on.target().filter(|_| is_plain)?;
        Some(((on.target.clone(), on.region), self.since))
    }

    /// What it is to the interface, when that is what it is made with.
    pub(super) fn panel_button(&self) -> PanelButton {
        match self.phase {
            _ if self.by != Input::INTERFACE => PanelButton::Up,
            PressPhase::Began => PanelButton::Pressed,
            PressPhase::Held => PanelButton::Held,
            PressPhase::Ended => PanelButton::Released,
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

    /// The window's cursor as last followed.
    pub(super) fn followed(&self) -> Option<Vec2> {
        self.cursor.map(|cursor| cursor - self.offset)
    }

    /// Follows the window's cursor for a frame in which the mouse `moved` it.
    /// After a look-drag, which leaves the cursor somewhere else and the view
    /// turned, the pointer goes on as if it were still on what it holds.
    ///
    /// Not every system lets the viewer put its cursor somewhere. Only what
    /// it says of the cursor next tells where that is, so until then the
    /// pointer stays, and then it goes as far as the cursor did: from where
    /// the viewer put it or else from where the look began, whichever the
    /// mouse's motion leads away from.
    pub(super) fn follow(
        &mut self,
        cursor: Option<Vec2>,
        moved: Vec2,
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
            // Behind the viewer, it is out of reach until they turn back.
            let Some(spot) = spot else {
                return;
            };
            self.adrift = self.left_at == Some(cursor);
            // How far a way is from one that the mouse's motion can make.
            let strays = |went: Vec2| {
                let gain = went.dot(moved) / moved.length_squared().max(f32::MIN_POSITIVE);
                let strays = (went - moved * gain.clamp(0.0, CURSOR_GAIN)).length();
                strays.max(moved.length() * 0.1)
            };
            let went = [self.left_at, self.looked_from]
                .into_iter()
                .flatten()
                .map(|from| cursor - from)
                .min_by(|left, right| strays(*left).total_cmp(&strays(*right)))
                .filter(|went| strays(*went) <= moved.length())
                .unwrap_or(moved);
            self.offset = spot + went - cursor;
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
    /// press has none, so nothing held moves by it. The cursor was at
    /// `looked_from` when it began.
    pub(super) fn drift(
        &mut self,
        cursor: Option<Vec2>,
        looked_from: Option<Vec2>,
        surfaces: &Query<&GlobalTransform>,
        in_view: impl Fn(Vec3) -> Option<Vec2>,
    ) {
        let was_adrift = std::mem::replace(&mut self.adrift, true);
        if !was_adrift {
            self.seen = self.aim.view_ray;
        }
        // Anything less is rounding, and would nudge what is held.
        let is_elsewhere = |place: &Vec2| self.cursor.is_none_or(|at| at.distance(*place) > 0.01);
        if let Some(place) = self.seen.and_then(in_view).filter(is_elsewhere) {
            self.cursor = Some(place);
        }
        self.aim = Aim::default();
        self.left_at = cursor;
        self.looked_from = looked_from;
        if was_adrift {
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
