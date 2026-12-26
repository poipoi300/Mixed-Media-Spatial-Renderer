//! How the fly camera turns: look-drags, the roll keys and easing back to a
//! level horizon, in the [`CameraMode`] the user picked.
//!
//! The camera's rotation is its `Transform`'s and nothing else. Look angles
//! are derived from it only for what is outside: the command line, saved
//! views, and the level mode's pitch limit.

use std::f32::consts::FRAC_PI_2;

use bevy::prelude::*;
use spatial_viewer_ui::CameraMode;

/// The steepest a level camera looks up or down, in radians.
pub(crate) const MAX_CAMERA_PITCH: f32 = 1.48;
/// How far off level the camera's right axis may point, as a sine, for its
/// horizon to count as level.
const LEVEL_EPSILON: f32 = 1e-5;
/// How fast a held roll key turns the view, in radians per second, and how
/// quickly it gets there.
const ROLL_SPEED: f32 = 1.6;
const ROLL_RESPONSE_PER_SECOND: f32 = 9.0;
/// Self-levelling waits this long after the last turn.
const STILL_SECONDS: f32 = 0.25;
/// Self-levelling fades out between these elevations: near straight up or
/// down the horizon is out of view, and levelling it would spin the view.
const SELF_LEVELLING_FADE: (f32, f32) = (1.05, 1.31);

/// How fast the horizon eases back to level.
struct Easing {
    /// Of the angle left, per second.
    response: f32,
    /// Radians per second at most.
    max_speed: f32,
}

/// The gentle return of the self-levelling mode.
const DRIFT: Easing = Easing {
    response: 2.5,
    max_speed: 1.2,
};
/// The level key, and a level camera that starts out tilted.
const RIGHTING: Easing = Easing {
    response: 9.0,
    max_speed: 6.0,
};
/// How quickly the easing picks up speed.
const EASE_IN_PER_SECOND: f32 = 10.0;
/// Longer frames are taken in steps this long, so easing looks the same at
/// any frame rate.
const MAX_STEP_SECONDS: f32 = 1.0 / 240.0;

/// What this frame's input asks of the camera's rotation.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct LookInput {
    /// Radians to turn right and down.
    pub turn: Vec2,
    /// 1 rolls the view left, -1 right.
    pub roll: f32,
    /// The level key went down.
    pub level: bool,
    /// Righting jumps to level: animations are off.
    pub instant: bool,
}

/// The camera's turning motion.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct Steering {
    roll_speed: f32,
    level_speed: f32,
    /// The level key was pressed and the horizon is on its way back.
    righting: bool,
    /// The user turned or rolled the view since something else placed it, so
    /// it may level itself.
    by_hand: bool,
    /// Since the last turn or held roll key.
    still_seconds: f32,
}

impl Steering {
    /// The rotation one frame of `seconds` after `rotation`. However the same
    /// time is cut into frames, the same input ends in the same place.
    pub(crate) fn step(
        &mut self,
        rotation: Quat,
        input: LookInput,
        mode: CameraMode,
        seconds: f32,
    ) -> Quat {
        let mut next = rotation;
        let free = mode != CameraMode::LevelHorizon;
        let roll = if free { input.roll } else { 0.0 };
        if input.turn != Vec2::ZERO || roll != 0.0 {
            self.by_hand = true;
            self.righting = false;
            self.still_seconds = 0.0;
        }
        if input.level {
            self.righting = true;
            // What is left of a roll would work against it.
            self.roll_speed = 0.0;
        }
        let steps = (seconds / MAX_STEP_SECONDS).ceil().max(1.0);
        let step = seconds / steps;
        let turn = input.turn / steps;
        for _ in 0..steps as u32 {
            if turn != Vec2::ZERO {
                next = if free {
                    turned_freely(next, turn)
                } else {
                    turned_level(next, turn)
                };
            }
            next = self.rolled(next, roll, step);
            next = self.eased_level(next, mode, step, input.instant);
            if roll == 0.0 {
                self.still_seconds += step;
            }
        }
        next
    }

    /// Rolls for `seconds` at a speed closing in on `roll` times
    /// [`ROLL_SPEED`].
    fn rolled(&mut self, rotation: Quat, roll: f32, seconds: f32) -> Quat {
        let wanted = roll * ROLL_SPEED;
        if wanted == 0.0 && self.roll_speed == 0.0 {
            return rotation;
        }
        let from = self.roll_speed - wanted;
        let left = from * (-ROLL_RESPONSE_PER_SECOND * seconds).exp();
        let mut angle = wanted * seconds + (from - left) / ROLL_RESPONSE_PER_SECOND;
        self.roll_speed = wanted + left;
        if wanted == 0.0 && self.roll_speed.abs() < 1e-3 {
            // The rest of the glide, too little to see.
            angle += self.roll_speed / ROLL_RESPONSE_PER_SECOND;
            self.roll_speed = 0.0;
        }
        (rotation * Quat::from_rotation_z(angle)).normalize()
    }

    fn eased_level(
        &mut self,
        rotation: Quat,
        mode: CameraMode,
        seconds: f32,
        instant: bool,
    ) -> Quat {
        let righting = self.righting || mode == CameraMode::LevelHorizon;
        let drifting = mode == CameraMode::SelfLevelling
            && self.by_hand
            && self.roll_speed == 0.0
            && self.still_seconds >= STILL_SECONDS;
        let share = if righting {
            1.0
        } else if drifting {
            let elevation = (rotation * Vec3::NEG_Z).y.clamp(-1.0, 1.0).asin().abs();
            let (from, to) = SELF_LEVELLING_FADE;
            1.0 - ((elevation - from) / (to - from)).clamp(0.0, 1.0)
        } else {
            0.0
        };
        if share == 0.0 || is_level(rotation) {
            self.level_speed = 0.0;
            self.righting = false;
            return rotation;
        }
        let easing = if righting { RIGHTING } else { DRIFT };
        let level = level_rotation(rotation);
        let angle = angle_between(rotation, level);
        let wanted = (angle * easing.response).min(easing.max_speed) * share;
        self.level_speed +=
            (wanted - self.level_speed) * (1.0 - (-EASE_IN_PER_SECOND * seconds).exp());
        let step = self.level_speed * seconds;
        // Closer than anyone can see: done, rather than ever nearer.
        if step >= angle || angle < 1e-3 || (righting && instant) {
            level
        } else {
            rotation.slerp(level, step / angle).normalize()
        }
    }

    /// Halts where the view is, as a menu opens over it.
    pub(crate) fn halt(&mut self) {
        self.roll_speed = 0.0;
        self.level_speed = 0.0;
    }

    /// Forgets all motion, for a view placed by something else.
    pub(crate) fn placed(&mut self) {
        *self = Self::default();
    }
}

/// The angle between two rotations, which stays exact when it is tiny,
/// unlike `Quat::angle_between`.
pub(crate) fn angle_between(from: Quat, to: Quat) -> f32 {
    let turn = from.inverse() * to;
    2.0 * turn.xyz().length().atan2(turn.w.abs())
}

/// Turns `rotation` around its own axes.
fn turned_freely(rotation: Quat, turn: Vec2) -> Quat {
    (rotation * Quat::from_scaled_axis(Vec3::new(-turn.y, -turn.x, 0.0))).normalize()
}

/// Turns `rotation` around the world's up axis and tilts it up to the pitch
/// limit. Any tilt of the horizon it still has is kept.
fn turned_level(rotation: Quat, turn: Vec2) -> Quat {
    let (yaw, pitch) = yaw_pitch_from_rotation(rotation);
    // A view already past the limit is not pulled back to it at once.
    let limit = MAX_CAMERA_PITCH.max(pitch.abs());
    let turned = fly_camera_rotation(yaw - turn.x, (pitch - turn.y).clamp(-limit, limit));
    if is_level(rotation) {
        turned
    } else {
        (turned * level_rotation(rotation).inverse() * rotation).normalize()
    }
}

/// The horizon runs straight across the view, the right way up.
pub(crate) fn is_level(rotation: Quat) -> bool {
    (rotation * Vec3::X).y.abs() <= LEVEL_EPSILON && (rotation * Vec3::Y).y >= -LEVEL_EPSILON
}

/// `rotation` with its horizon level, still looking the same way. Within a
/// few degrees of straight up or down it looks a little elsewhere instead,
/// where levelling alone could spin the view.
pub(crate) fn level_rotation(rotation: Quat) -> Quat {
    let (yaw, pitch) = yaw_pitch_from_rotation(rotation);
    fly_camera_rotation(yaw, pitch)
}

/// The level rotation that looks along `direction`. Straight up or down,
/// where every heading is level, it keeps the heading of `current`.
pub(crate) fn level_looking_along(direction: Vec3, current: Quat) -> Quat {
    let (yaw, pitch) = if direction.xz().length() > 1e-4 * direction.y.abs() {
        (
            (-direction.x).atan2(-direction.z),
            direction.y.atan2(direction.xz().length()),
        )
    } else {
        (
            yaw_pitch_from_rotation(current).0,
            FRAC_PI_2.copysign(direction.y),
        )
    };
    fly_camera_rotation(yaw, pitch)
}

/// The rotation `t` of the way from `from` to `to`: between two level views
/// the horizon stays level, and otherwise the turn is the shortest there is.
pub(crate) fn turn_between(from: Quat, to: Quat, t: f32) -> Quat {
    if !is_level(from) || !is_level(to) {
        return from.slerp(to, t).normalize();
    }
    let (from_yaw, from_pitch) = yaw_pitch_from_rotation(from);
    let (to_yaw, to_pitch) = yaw_pitch_from_rotation(to);
    let half_turn = std::f32::consts::PI;
    let yaw = (to_yaw - from_yaw + half_turn).rem_euclid(2.0 * half_turn) - half_turn;
    fly_camera_rotation(from_yaw + yaw * t, from_pitch.lerp(to_pitch, t))
}

/// The yaw and pitch of the level rotation closest to `rotation`: see
/// [`level_rotation`].
pub(crate) fn yaw_pitch_from_rotation(rotation: Quat) -> (f32, f32) {
    let forward = rotation * Vec3::NEG_Z;
    // Close to straight up or down the view's direction has next to no
    // heading. Its right axis does.
    let yaw = if forward.y.abs() > MAX_CAMERA_PITCH.sin() {
        let right = rotation * Vec3::X;
        (-right.z).atan2(right.x)
    } else {
        (-forward.x).atan2(-forward.z)
    };
    let heading = Vec3::new(-yaw.sin(), 0.0, -yaw.cos());
    (yaw, forward.y.atan2(forward.dot(heading).max(0.0)))
}

/// The rotation a view is placed with in `mode`: a level horizon leaves no
/// tilt to ease out of later.
pub(crate) fn placed_rotation(rotation: Quat, mode: CameraMode) -> Quat {
    if mode == CameraMode::LevelHorizon && !is_level(rotation) {
        level_rotation(rotation)
    } else {
        rotation
    }
}

pub(crate) fn fly_camera_rotation(yaw: f32, pitch: f32) -> Quat {
    Quat::from_axis_angle(Vec3::Y, yaw) * Quat::from_axis_angle(Vec3::X, pitch)
}

/// A rotation as angles in radians, for what people read and files keep.
/// Roll is counterclockwise, applied last.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct LookAngles {
    pub yaw: f32,
    pub pitch: f32,
    pub roll: f32,
}

impl LookAngles {
    pub(crate) fn of(rotation: Quat) -> Self {
        if is_level(rotation) {
            let (yaw, pitch) = yaw_pitch_from_rotation(rotation);
            return Self {
                yaw,
                pitch,
                roll: 0.0,
            };
        }
        // Close to straight up or down single precision loses degrees of yaw
        // and roll.
        let (yaw, pitch, roll) = rotation.as_dquat().normalize().to_euler(EulerRot::YXZ);
        Self {
            yaw: yaw as f32,
            pitch: pitch as f32,
            roll: roll as f32,
        }
    }

    pub(crate) fn rotation(self) -> Quat {
        fly_camera_rotation(self.yaw, self.pitch) * Quat::from_rotation_z(self.roll)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::f32::consts::PI;

    const FRAME: f32 = 1.0 / 60.0;

    /// Rotations spread over all of them, poles and upside down included.
    fn rotations() -> impl Iterator<Item = Quat> {
        let angles = |count: i32| (0..count).map(move |step| step as f32 / count as f32 * 2.0 * PI);
        angles(7).flat_map(move |yaw| {
            [
                -90f32, -88.0, -60.0, -5.0, 0.0, 35.0, 84.7, 85.0, 89.99, 90.0,
            ]
            .into_iter()
            .flat_map(move |pitch| {
                angles(9).map(move |roll| {
                    LookAngles {
                        yaw,
                        pitch: pitch.to_radians(),
                        roll,
                    }
                    .rotation()
                })
            })
        })
    }

    fn settle(steering: &mut Steering, mut rotation: Quat, mode: CameraMode) -> Quat {
        for _ in 0..600 {
            rotation = steering.step(rotation, LookInput::default(), mode, FRAME);
        }
        rotation
    }

    fn turn(x: f32, y: f32) -> LookInput {
        LookInput {
            turn: Vec2::new(x, y),
            ..default()
        }
    }

    #[test]
    fn a_level_rotation_looks_the_same_way_and_never_spins() {
        for rotation in rotations() {
            let level = level_rotation(rotation);
            assert!(is_level(level), "{rotation:?}");
            let forward = rotation * Vec3::NEG_Z;
            let moved = forward.angle_between(level * Vec3::NEG_Z);
            let past_limit = forward.y.abs() > MAX_CAMERA_PITCH.sin();
            assert!(moved < if past_limit { 0.1 } else { 1e-3 }, "{moved}");
            // At the poles there is always a level view next to this one.
            if past_limit {
                assert!(angle_between(rotation, level) < 0.2);
            }
        }
    }

    #[test]
    fn angles_give_back_the_rotation_they_came_from() {
        for rotation in rotations() {
            let back = LookAngles::of(rotation).rotation();
            assert!(angle_between(rotation, back) < 2e-5, "{rotation:?}");
        }
    }

    #[test]
    fn a_level_camera_turns_by_yaw_and_pitch_and_stops_at_the_limit() {
        let mut steering = Steering::default();
        let mut rotation = fly_camera_rotation(0.3, 0.1);
        let mode = CameraMode::LevelHorizon;
        rotation = steering.step(rotation, turn(0.2, -0.3), mode, FRAME);
        assert!(angle_between(rotation, fly_camera_rotation(0.1, 0.4)) < 1e-4);
        for _ in 0..100 {
            rotation = steering.step(rotation, turn(0.05, -0.2), mode, FRAME);
            assert!(is_level(rotation));
        }
        let (_, pitch) = yaw_pitch_from_rotation(rotation);
        assert!((pitch - MAX_CAMERA_PITCH).abs() < 1e-3);
    }

    #[test]
    fn a_level_drag_from_straight_down_starts_where_the_view_is() {
        // The gizmo's top view: straight down, with Z up the screen.
        let mut top = Transform::IDENTITY;
        top.look_to(Vec3::NEG_Y, Vec3::Z);
        let next = Steering::default().step(
            top.rotation,
            turn(0.01, 0.0),
            CameraMode::LevelHorizon,
            FRAME,
        );
        assert!(angle_between(top.rotation, next) < 0.02);
    }

    #[test]
    fn free_look_goes_over_the_top_at_an_even_speed() {
        let mut steering = Steering::default();
        let mut rotation = fly_camera_rotation(0.4, 0.0);
        let start = rotation;
        for _ in 0..100 {
            let next = steering.step(
                rotation,
                turn(0.0, -2.0 * PI / 100.0),
                CameraMode::FreeLook,
                FRAME,
            );
            assert!((angle_between(rotation, next) - 2.0 * PI / 100.0).abs() < 1e-3);
            rotation = next;
        }
        assert!(angle_between(rotation, start) < 1e-2, "a full loop");
    }

    #[test]
    fn circling_the_mouse_tilts_a_free_horizon_which_only_self_levelling_undoes() {
        for (mode, levels) in [
            (CameraMode::FreeLook, false),
            (CameraMode::SelfLevelling, true),
        ] {
            let mut steering = Steering::default();
            let mut rotation = Quat::IDENTITY;
            for step in 0..200 {
                let (y, x) = (step as f32 / 200.0 * 2.0 * PI).sin_cos();
                rotation = steering.step(rotation, turn(x * 0.02, y * 0.02), mode, FRAME);
            }
            let tilt = angle_between(rotation, level_rotation(rotation));
            assert!(tilt > 0.1, "circling tilts by {tilt}");
            let looked = rotation * Vec3::NEG_Z;
            let settled = settle(&mut steering, rotation, mode);
            assert_eq!(is_level(settled), levels);
            assert!(looked.angle_between(settled * Vec3::NEG_Z) < 1e-2);
        }
    }

    #[test]
    fn self_levelling_leaves_a_view_near_straight_up_alone() {
        let up = LookAngles {
            yaw: 0.2,
            pitch: 1.4,
            roll: 0.8,
        }
        .rotation();
        let mut steering = Steering::default();
        let up = steering.step(up, turn(1e-3, 0.0), CameraMode::SelfLevelling, FRAME);
        let settled = settle(&mut steering, up, CameraMode::SelfLevelling);
        assert!(angle_between(up, settled) < 1e-3);
    }

    #[test]
    fn the_level_key_rights_every_view_without_overshooting() {
        for rotation in rotations() {
            let mut steering = Steering::default();
            let level = level_rotation(rotation);
            let mut shown = steering.step(
                rotation,
                LookInput {
                    level: true,
                    ..default()
                },
                CameraMode::FreeLook,
                FRAME,
            );
            for _ in 0..180 {
                let next = steering.step(shown, LookInput::default(), CameraMode::FreeLook, FRAME);
                assert!(angle_between(next, level) <= angle_between(shown, level) + 1e-3);
                shown = next;
            }
            assert!(is_level(shown), "{rotation:?} ends at {shown:?}");
        }
    }

    #[test]
    fn roll_keys_tilt_a_free_camera_only() {
        let left = LookInput {
            roll: 1.0,
            ..default()
        };
        for mode in CameraMode::ALL {
            let mut steering = Steering::default();
            let mut rotation = fly_camera_rotation(1.0, 0.2);
            let forward = rotation * Vec3::NEG_Z;
            for _ in 0..30 {
                rotation = steering.step(rotation, left, mode, FRAME);
            }
            assert!(forward.angle_between(rotation * Vec3::NEG_Z) < 1e-3);
            assert_eq!(is_level(rotation), mode == CameraMode::LevelHorizon);
            // Rolling left lifts the right side of the view.
            assert!((rotation * Vec3::X).y >= -LEVEL_EPSILON);
        }
    }

    #[test]
    fn a_turn_between_level_views_stays_level_and_one_from_a_tilt_ends_level() {
        let to = fly_camera_rotation(-2.9, -0.4);
        for t in 0..=20 {
            let shown = turn_between(fly_camera_rotation(2.9, 0.7), to, t as f32 / 20.0);
            assert!(is_level(shown));
            // The short way round, across the back.
            assert!((shown * Vec3::NEG_Z).z > 0.5);
        }
        for from in rotations() {
            assert!(angle_between(turn_between(from, to, 0.0), from) < 2e-3);
            assert!(angle_between(turn_between(from, to, 1.0), to) < 2e-3);
        }
    }

    #[test]
    fn a_turn_from_or_to_a_tilt_takes_the_shortest_way() {
        let view = |yaw: f32, pitch: f32, roll: f32| {
            LookAngles {
                yaw: yaw.to_radians(),
                pitch: pitch.to_radians(),
                roll: roll.to_radians(),
            }
            .rotation()
        };
        // Upside down, either side of where the heading is read differently.
        let mut turns = vec![(view(0.0, 84.0, 179.0), view(0.0, 85.0, -179.0))];
        for from in rotations().filter(|&from| !is_level(from)) {
            for to in rotations() {
                turns.push((from, to));
                turns.push((to, from));
            }
        }
        for (from, to) in turns {
            let shown: Vec<Quat> = (0..=20)
                .map(|step| turn_between(from, to, step as f32 / 20.0))
                .collect();
            let turned: f32 = shown
                .windows(2)
                .map(|pair| angle_between(pair[0], pair[1]))
                .sum();
            let shortest = angle_between(from, to);
            assert!(
                (turned - shortest).abs() < 0.01,
                "turns {turned} for {shortest} from {from:?} to {to:?}"
            );
        }
    }

    #[test]
    fn looking_straight_down_keeps_the_heading() {
        let current = fly_camera_rotation(0.8, -0.3);
        let down = level_looking_along(Vec3::NEG_Y, current);
        assert!((down * Vec3::NEG_Z).distance(Vec3::NEG_Y) < 1e-4);
        assert!((down * Vec3::X).distance(current * Vec3::X) < 1e-4);
        let ahead = level_looking_along(Vec3::new(1.0, 0.5, -2.0), current);
        assert!(is_level(ahead));
        assert!((ahead * Vec3::NEG_Z).dot(Vec3::new(1.0, 0.5, -2.0).normalize()) > 0.9999);
    }

    #[test]
    fn angles_near_the_poles_give_back_the_rotation() {
        let near_down = Quat::from_xyzw(0.18574499, -0.682276, 0.6822756, 0.18573748).normalize();
        let sweep = (0..400).map(|step| {
            LookAngles {
                yaw: step as f32 * 0.37,
                pitch: FRAC_PI_2 - step as f32 * 1e-4,
                roll: step as f32 * 0.73,
            }
            .rotation()
        });
        for rotation in std::iter::once(near_down).chain(sweep) {
            let back = LookAngles::of(rotation).rotation();
            let off = angle_between(rotation, back);
            assert!(off < 2e-5, "{rotation:?} is off by {off}");
        }
    }

    #[test]
    fn the_level_key_stops_a_roll_still_gliding() {
        for mode in [CameraMode::FreeLook, CameraMode::SelfLevelling] {
            let mut steering = Steering::default();
            let mut rotation = Quat::IDENTITY;
            let roll = LookInput {
                roll: 1.0,
                ..default()
            };
            for _ in 0..30 {
                rotation = steering.step(rotation, roll, mode, FRAME);
            }
            let level = LookInput {
                level: true,
                ..default()
            };
            rotation = steering.step(rotation, level, mode, FRAME);
            // Well before drifting back could have done it.
            for _ in 0..60 {
                rotation = steering.step(rotation, LookInput::default(), mode, FRAME);
            }
            assert!(is_level(rotation), "{mode:?} ends at {rotation:?}");
        }
    }

    #[test]
    fn a_turn_or_a_held_roll_key_interrupts_levelling() {
        let tilted = Quat::from_rotation_z(2.0);
        let level = LookInput {
            level: true,
            ..default()
        };
        let roll = LookInput {
            roll: 1.0,
            ..default()
        };
        for interruption in [turn(0.01, 0.0), roll] {
            let mut steering = Steering::default();
            let mode = CameraMode::FreeLook;
            let mut rotation = steering.step(tilted, level, mode, FRAME);
            rotation = steering.step(rotation, interruption, mode, FRAME);
            assert!(!is_level(settle(&mut steering, rotation, mode)));
        }
    }

    #[test]
    fn a_placed_tilt_stays_until_the_user_turns() {
        let tilted = LookAngles {
            yaw: 0.4,
            pitch: 0.2,
            roll: 0.6,
        }
        .rotation();
        for mode in CameraMode::ALL {
            let mut steering = Steering::default();
            let placed = placed_rotation(tilted, mode);
            assert_eq!(is_level(placed), mode == CameraMode::LevelHorizon);
            assert_eq!(settle(&mut steering, placed, mode), placed, "{mode:?}");
            let nudged = steering.step(placed, turn(0.01, 0.0), mode, FRAME);
            assert_eq!(
                is_level(settle(&mut steering, nudged, mode)),
                mode != CameraMode::FreeLook
            );
        }
    }

    #[test]
    fn a_menu_over_a_view_drifting_back_only_pauses_it() {
        let mut steering = Steering::default();
        let mode = CameraMode::SelfLevelling;
        let tilted = steering.step(Quat::from_rotation_z(0.6), turn(0.01, 0.0), mode, FRAME);
        steering.halt();
        assert!(is_level(settle(&mut steering, tilted, mode)));
    }

    #[test]
    fn rolling_and_levelling_do_not_depend_on_the_frame_rate() {
        /// Holds Q for a second at one rate, then lets go for as long at
        /// another, and gives the tilt in degrees all along the second part.
        fn tilts(mode: CameraMode, held_hz: u32, idle_hz: u32, level: bool) -> [f32; 5] {
            let mut steering = Steering::default();
            let mut rotation = Quat::IDENTITY;
            let roll = LookInput {
                roll: 1.0,
                ..default()
            };
            for _ in 0..held_hz {
                rotation = steering.step(rotation, roll, mode, 1.0 / held_hz as f32);
            }
            let mut tilts = [0.0; 5];
            for frame in 0..idle_hz {
                let input = LookInput {
                    level: level && frame == 0,
                    ..default()
                };
                rotation = steering.step(rotation, input, mode, 1.0 / idle_hz as f32);
                let fifth = idle_hz / 5;
                if (frame + 1) % fifth == 0 {
                    let tilt = angle_between(rotation, level_rotation(rotation));
                    tilts[(frame / fifth) as usize] = tilt.to_degrees();
                }
            }
            tilts
        }
        // Turning at the same time, evenly for a second.
        let turned = |hz: u32| {
            let mut steering = Steering::default();
            let input = LookInput {
                turn: Vec2::new(1.2, -0.7) / hz as f32,
                roll: 1.0,
                ..default()
            };
            (0..hz).fold(Quat::IDENTITY, |rotation, _| {
                steering.step(rotation, input, CameraMode::FreeLook, 1.0 / hz as f32)
            })
        };
        for hz in [10, 30, 60, 144] {
            let off = angle_between(turned(hz), turned(240)).to_degrees();
            assert!(off < 0.2, "{off} degrees off at {hz} Hz");
        }
        for (mode, level) in [
            (CameraMode::FreeLook, false),
            (CameraMode::FreeLook, true),
            (CameraMode::SelfLevelling, false),
        ] {
            let smooth = tilts(mode, 240, 240, level);
            for (held, idle) in [(30, 240), (240, 30), (10, 10), (60, 145)] {
                let shown = tilts(mode, held, idle, level);
                for (shown, smooth) in shown.into_iter().zip(smooth) {
                    assert!(
                        (shown - smooth).abs() < 0.2,
                        "{mode:?} at {held} and {idle} Hz: {shown} instead of {smooth}"
                    );
                }
            }
        }
    }
}
