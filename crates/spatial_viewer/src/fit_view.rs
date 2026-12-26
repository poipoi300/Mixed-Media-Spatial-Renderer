//! Fitting the view to the selection, or to everything: the camera flies to
//! where what it fits reaches the edges of the screen. It turns only to level
//! its horizon, which in free look it keeps as it is.

use std::collections::HashMap;

use bevy::ecs::system::SystemParam;
use bevy::prelude::*;
use spatial_viewer_ui::{
    Action, Animation, AnimationSettings, BillboardFacingSettings, CameraMode, ControlInput,
    PauseMenuState, UiInputCapture,
};

use crate::camera_look::{angle_between, is_level, level_rotation, placed_rotation, turn_between};
use crate::folders::Folder;
use crate::image_loading::{
    billboard_rotation, content_half_extents, BillboardPoint, MediaBillboard,
};
use crate::image_morph::ImageMorph;
use crate::manual_spacing::{Placeable, SelectionState};
use crate::scene_pointer::{PointerTarget, RightDragCursorState, ScenePointer};
use crate::{ExplorerScene, FlyCamera};
use spatial_viewer_ui::BillboardFacingAxis;

const FLIGHT_SECONDS: f32 = 0.35;
/// What leveling the horizon adds to a flight, per radian of tilt, so righting
/// an upside down view does not whirl it around.
const LEVELLING_SECONDS_PER_RADIAN: f32 = 0.15;
/// Flying by hand ends a flight.
const FLIGHT_ENDING_ACTIONS: [Action; 6] = [
    Action::MoveForward,
    Action::MoveBack,
    Action::MoveLeft,
    Action::MoveRight,
    Action::MoveUp,
    Action::MoveDown,
];
/// Closest a fit brings the camera to what it frames, in cubes.
const MIN_FIT_DISTANCE_CUBES: f32 = 0.6;

/// The camera's flight to a fitted view, while one is under way.
#[derive(Resource, Default)]
pub(crate) struct CameraFlight {
    flight: Option<Flight>,
}

struct Flight {
    from: Vec3,
    to: Vec3,
    path: Path,
    elapsed: f32,
}

enum Path {
    Straight { turn: Option<(Quat, Quat)> },
    Orbit { center: Vec3, from: Quat, to: Quat },
}

impl Flight {
    /// Ends in a view `mode` would keep.
    fn settle_in(&mut self, mode: CameraMode) {
        if let Path::Straight {
            turn: Some((_, to)),
        }
        | Path::Orbit { to, .. } = &mut self.path
        {
            *to = placed_rotation(*to, mode);
        }
    }

    fn duration(&self) -> f32 {
        match self.path {
            Path::Straight { turn: None } => FLIGHT_SECONDS,
            Path::Straight {
                turn: Some((from, _)),
            } => {
                let tilt = angle_between(from, level_rotation(from));
                FLIGHT_SECONDS + tilt * LEVELLING_SECONDS_PER_RADIAN
            }
            Path::Orbit { from, to, .. } => from.angle_between(to).clamp(0.5, 2.5),
        }
    }

    fn sample(&self, progress: f32) -> (Vec3, Option<Quat>) {
        match self.path {
            Path::Straight { turn } => {
                let t = 1.0 - (1.0 - progress).powi(3);
                (
                    self.from.lerp(self.to, t),
                    turn.map(|(from, to)| turn_between(from, to, t)),
                )
            }
            Path::Orbit { center, from, to } => {
                if progress >= 1. {
                    return (self.to, Some(to));
                }
                // Interpolate the offsets in camera space so even a half
                // turn keeps the subject in view and never cuts through it.
                let t = progress * progress * (3. - 2. * progress);
                let rotation = turn_between(from, to, t);
                let start = from.inverse() * (self.from - center);
                let end = to.inverse() * (self.to - center);
                (center + rotation * start.lerp(end, t), Some(rotation))
            }
        }
    }
}

impl CameraFlight {
    pub(crate) fn orbit_to(&mut self, from: &Transform, to: &Transform, center: Vec3) {
        self.flight = Some(Flight {
            from: from.translation,
            to: to.translation,
            path: Path::Orbit {
                center,
                from: from.rotation,
                to: to.rotation,
            },
            elapsed: 0.,
        });
    }

    pub(crate) fn is_active(&self) -> bool {
        self.flight.is_some()
    }

    pub(crate) fn cancel(&mut self) {
        self.flight = None;
    }

    /// Whether a flight that is no orbit is under way to within `reach` of
    /// `to`.
    fn flies_to(&self, to: Vec3, reach: f32) -> bool {
        self.flight.as_ref().is_some_and(|flight| {
            matches!(flight.path, Path::Straight { .. }) && flight.to.distance(to) <= reach
        })
    }
}

/// What the user does to the camera this frame.
#[derive(SystemParam)]
pub(crate) struct CameraByHand<'w> {
    pub input: ControlInput<'w>,
    look: Res<'w, RightDragCursorState>,
    pub mode: Res<'w, CameraMode>,
}

impl CameraByHand<'_> {
    /// The user flies or turns the camera. A level horizon answers to neither
    /// the roll keys nor the level key.
    fn flies(&self) -> bool {
        FLIGHT_ENDING_ACTIONS
            .iter()
            .any(|&action| self.input.pressed(action))
            // The motion rather than the button, which a flick can press and
            // release within a frame.
            || self.look.look_delta() != Vec2::ZERO
            || (*self.mode != CameraMode::LevelHorizon
                && (self.input.pressed(Action::RollLeft)
                    || self.input.pressed(Action::RollRight)
                    || self.input.just_pressed(Action::LevelHorizon)))
    }

    /// The user flies, turns or steps the camera.
    pub(crate) fn moves(&self) -> bool {
        self.flies()
            || [
                Action::StepRight,
                Action::StepLeft,
                Action::StepUp,
                Action::StepDown,
            ]
            .into_iter()
            .any(|action| self.input.just_pressed(action))
    }
}

/// Asks for the picture or video of this image id to be fitted to the view.
#[derive(Message, Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct FitPicture(pub(crate) usize);

/// The picture this frame's double-click flies to and selects. Two clicks on
/// a video stay two clicks.
pub(crate) fn double_clicked_picture(
    pointer: &ScenePointer,
    scene: &ExplorerScene,
) -> Option<usize> {
    let &PointerTarget::Picture(image_id) = pointer.double_clicked()? else {
        return None;
    };
    let is_picture = |point: &BillboardPoint| point.image_id == image_id && !point.is_video;
    let mut points = scene.image_points.iter();
    points.any(is_picture).then_some(image_id)
}

/// Every way to ask for something to be fitted to the view.
#[derive(SystemParam)]
pub(crate) struct FitRequests<'w, 's> {
    input: ControlInput<'w>,
    pointer: Res<'w, ScenePointer>,
    asked: MessageReader<'w, 's, FitPicture>,
}

impl FitRequests<'_, '_> {
    /// The one picture to fit, whatever is selected.
    fn picture(&mut self, scene: &ExplorerScene) -> Option<usize> {
        let asked = self.asked.read().last();
        asked
            .map(|&FitPicture(image_id)| image_id)
            .or_else(|| double_clicked_picture(&self.pointer, scene))
    }
}

/// Starts a flight that fits something to the view: the selection when the
/// fit key is pressed, everything the scene shows when nothing is selected or
/// the fit-all key is, and a picture that is double-clicked or asked for by
/// [`FitPicture`].
pub(crate) fn fit_selection_to_view(
    mut requests: FitRequests,
    mode: Res<CameraMode>,
    pause_menu: Res<PauseMenuState>,
    selection: Res<SelectionState>,
    scene: Res<ExplorerScene>,
    morph: Res<ImageMorph>,
    simulation: Option<Res<crate::scenery::Simulation>>,
    facing: Res<BillboardFacingSettings>,
    billboards: Query<&MediaBillboard>,
    placeables: Query<(Entity, &Placeable, &GlobalTransform, &InheritedVisibility)>,
    camera: Query<(&Transform, &Projection), With<FlyCamera>>,
    mut flight: ResMut<CameraFlight>,
) {
    let picture = requests.picture(&scene);
    let fit_all = requests.input.just_pressed(Action::FitAll);
    let fits = picture.is_some() || fit_all || requests.input.just_pressed(Action::FitSelection);
    if pause_menu.paused || !fits {
        return;
    }
    let everything = picture.is_none() && (fit_all || selection.is_empty());
    let is_fitted = |image_id: usize| match picture {
        Some(picture) => image_id == picture,
        None => selection.is_selected(image_id),
    };
    let Ok((camera_transform, Projection::Perspective(perspective))) = camera.single() else {
        return;
    };
    let settled = fitted_view(camera_transform, *mode);
    let cube_size = scene.billboard_world_size;
    let shown = |point: &BillboardPoint| {
        simulation
            .as_deref()
            .and_then(|sim| sim.position(point.image_id))
            .unwrap_or_else(|| morph.place_of(point))
    };
    let folder_center = |folder: &Folder| {
        simulation
            .as_deref()
            .and_then(|sim| sim.folder_position(&scene, &folder.key))
            .unwrap_or(folder.center)
    };
    let scene_corners: Vec<Vec3> = if everything {
        let rotation = settled.rotation;
        catalog_corners(&scene, rotation, facing.axis, shown, folder_center)
    } else {
        // At its own size: one under the pointer is left no room to grow by
        // a view it fills. What is loaded may know better what shape it is.
        let loaded: HashMap<usize, Vec2> = billboards
            .iter()
            .filter(|billboard| is_fitted(billboard.image_id))
            .map(|billboard| {
                (
                    billboard.image_id,
                    billboard.content_half_extents(cube_size),
                )
            })
            .collect();
        let pictures: Vec<(Vec3, Vec2)> = scene
            .image_points
            .iter()
            .filter(|point| is_fitted(point.image_id))
            .map(|point| {
                let half = loaded
                    .get(&point.image_id)
                    .copied()
                    .unwrap_or_else(|| content_half_extents(point.source_size, cube_size))
                    * point.scale;
                (shown(point), half)
            })
            .collect();
        let pictures: Vec<Vec3> = match pictures[..] {
            // It ends up straight ahead, so how it will be turned is known.
            [(center, half)] => {
                let (back, up) = (*settled.back(), *settled.up());
                let turned = billboard_rotation(back, back, up, facing.axis);
                billboard_view_corners(center, turned, half).into()
            }
            _ => pictures
                .into_iter()
                .flat_map(|(center, half)| {
                    picture_corners(center, half, settled.rotation, facing.axis)
                })
                .collect(),
        };
        let folders = selection
            .selected_folders()
            .filter(|_| picture.is_none())
            .filter_map(|key| scene.folders.get(key))
            .filter(|folder| folder.visible)
            .flat_map(|folder| folder_corners(folder_center(folder), folder.size));
        pictures.into_iter().chain(folders).collect()
    };
    let placeable_corners = placeables
        .iter()
        .filter(|(entity, _, _, visibility)| {
            let is_fitted =
                everything || picture.is_none() && selection.is_placeable_selected(*entity);
            visibility.get() && is_fitted
        })
        .flat_map(|(_, placeable, pose, _)| placeable.world_corners(pose));
    let corners: Vec<Vec3> = scene_corners.into_iter().chain(placeable_corners).collect();
    // With nothing selected, both taps of a double-tap fit everything. The
    // second lets the first one's flight finish rather than start it over.
    if everything
        && fit_destination(&settled, perspective, &corners, cube_size)
            .is_some_and(|to| flight.flies_to(to, cube_size * 0.01))
    {
        return;
    }
    fly_to_fit(
        &mut flight,
        camera_transform,
        perspective,
        &corners,
        cube_size,
        *mode,
    );
}

/// The corners of everything the catalog shows, seen by a camera turned by
/// `rotation`: every picture shown full size, loaded or not, as large as its
/// cube, and every folder's cube.
fn catalog_corners(
    scene: &ExplorerScene,
    rotation: Quat,
    axis: BillboardFacingAxis,
    picture_center: impl Fn(&BillboardPoint) -> Vec3,
    folder_center: impl Fn(&Folder) -> Vec3,
) -> Vec<Vec3> {
    let half_cube = scene.billboard_world_size * 0.5;
    let pictures = scene
        .image_points
        .iter()
        .filter(|point| point.scale >= 1.0)
        .flat_map(|point| {
            let half = Vec2::splat(half_cube * point.scale);
            picture_corners(picture_center(point), half, rotation, axis)
        });
    let folders = scene
        .folders
        .folders
        .iter()
        .filter(|folder| folder.visible)
        .flat_map(|folder| folder_corners(folder_center(folder), folder.size));
    pictures.chain(folders).collect()
}

/// The corners of one of several pictures, seen by a camera turned by
/// `rotation`: square to the view, or with a facing axis all of the room it
/// can turn in, since each faces the camera's place its own way.
fn picture_corners(
    center: Vec3,
    half: Vec2,
    rotation: Quat,
    axis: BillboardFacingAxis,
) -> impl Iterator<Item = Vec3> {
    let up = match axis {
        BillboardFacingAxis::All => None,
        BillboardFacingAxis::X => Some(Vec3::X),
        BillboardFacingAxis::Y => Some(Vec3::Y),
        BillboardFacingAxis::Z => Some(Vec3::Z),
    };
    let flat = up
        .is_none()
        .then(|| billboard_view_corners(center, rotation, half));
    let solid = up.map(|up| {
        let half = Vec3::splat(half.x) + up * (half.y - half.x);
        folder_corners(center, half * 2.0)
    });
    let flat = flat.into_iter().flatten();
    flat.chain(solid.into_iter().flatten())
}

/// Where a camera looking straight at the front of the catalog, level and
/// along the depth axis, stands for all of it to fill the view: what
/// [`fit_selection_to_view`] fits for that camera. `None` while the catalog
/// shows nothing.
pub(crate) fn whole_catalog_from_the_front(
    scene: &ExplorerScene,
    perspective: &PerspectiveProjection,
    axis: BillboardFacingAxis,
) -> Option<Vec3> {
    let corners = catalog_corners(
        scene,
        Quat::IDENTITY,
        axis,
        |point| point.position,
        |folder| folder.center,
    );
    fit_destination(
        &Transform::IDENTITY,
        perspective,
        &corners,
        scene.billboard_world_size,
    )
}

/// The corners of a folder's cube.
pub(crate) fn folder_corners(center: Vec3, size: Vec3) -> [Vec3; 8] {
    std::array::from_fn(|corner| {
        let sign = Vec3::new(
            if corner & 1 == 0 { -1.0 } else { 1.0 },
            if corner & 2 == 0 { -1.0 } else { 1.0 },
            if corner & 4 == 0 { -1.0 } else { 1.0 },
        );
        center + size * 0.5 * sign
    })
}

/// Four corners of a camera-aligned billboard centered at `center` with
/// `half_extents` along the view's right and up axes.
pub(crate) fn billboard_view_corners(
    center: Vec3,
    rotation: Quat,
    half_extents: Vec2,
) -> [Vec3; 4] {
    let right = rotation * Vec3::X;
    let up = rotation * Vec3::Y;
    [(-1.0, -1.0), (1.0, -1.0), (1.0, 1.0), (-1.0, 1.0)]
        .map(|(x, y)| center + right * (x * half_extents.x) + up * (y * half_extents.y))
}

/// Center and camera distance that frame `corners` in `perspective`, clamped
/// away from the camera by `MIN_FIT_DISTANCE_CUBES * cube_size`.
pub(crate) fn fit_view_distance(
    corners: &[Vec3],
    rotation: Quat,
    perspective: &PerspectiveProjection,
    cube_size: f32,
) -> Option<(Vec3, f32)> {
    let (center, distance) = fit_view(
        corners,
        rotation,
        (perspective.fov * 0.5).tan(),
        perspective.aspect_ratio,
    )?;
    Some((center, distance.max(MIN_FIT_DISTANCE_CUBES * cube_size)))
}

/// Pose in front of `camera` where a full-size billboard with `half_extents`
/// fills the view at the same focused framing used by `FitSelection`, without
/// moving the camera or changing selection.
pub(crate) fn focused_billboard_pose(
    camera: &Transform,
    perspective: &PerspectiveProjection,
    half_extents: Vec2,
    facing: BillboardFacingAxis,
    cube_size: f32,
) -> Transform {
    let to_camera = -*camera.forward();
    let rotation = billboard_rotation(
        to_camera,
        camera.rotation.mul_vec3(Vec3::Z),
        camera.rotation.mul_vec3(Vec3::Y),
        facing,
    );
    let corners = billboard_view_corners(Vec3::ZERO, rotation, half_extents);
    let distance = fit_view_distance(&corners, camera.rotation, perspective, cube_size)
        .map_or(MIN_FIT_DISTANCE_CUBES * cube_size, |(_, distance)| distance);
    let position = camera.translation + camera.forward() * distance;
    Transform {
        translation: position,
        rotation,
        scale: Vec3::ONE,
    }
}

/// Where a camera turned as this one is stands for `corners` to fill the
/// view.
fn fit_destination(
    camera_transform: &Transform,
    perspective: &PerspectiveProjection,
    corners: &[Vec3],
    cube_size: f32,
) -> Option<Vec3> {
    let (center, distance) =
        fit_view_distance(corners, camera_transform.rotation, perspective, cube_size)?;
    Some(center - camera_transform.forward() * distance)
}

/// The view a flight to a fit ends in: `camera` where it is, its horizon level
/// but in free look, where fitting never turns the view.
pub(crate) fn fitted_view(camera: &Transform, mode: CameraMode) -> Transform {
    match mode {
        CameraMode::FreeLook => *camera,
        CameraMode::LevelHorizon | CameraMode::SelfLevelling => {
            camera.with_rotation(level_rotation(camera.rotation))
        }
    }
}

/// Starts a flight to where `corners` fill the view as [`fitted_view`] has it.
pub(crate) fn fly_to_fit(
    flight: &mut CameraFlight,
    camera_transform: &Transform,
    perspective: &PerspectiveProjection,
    corners: &[Vec3],
    cube_size: f32,
    mode: CameraMode,
) {
    let settled = fitted_view(camera_transform, mode);
    let Some(to) = fit_destination(&settled, perspective, corners, cube_size) else {
        return;
    };
    let turn = (mode != CameraMode::FreeLook && !is_level(camera_transform.rotation))
        .then_some((camera_transform.rotation, settled.rotation));
    flight.flight = Some(Flight {
        from: camera_transform.translation,
        to,
        path: Path::Straight { turn },
        elapsed: 0.0,
    });
}

/// Starts a flight to `translation`, turning on the way to look along
/// `rotation`.
pub(crate) fn fly_to_pose(
    flight: &mut CameraFlight,
    camera_transform: &Transform,
    translation: Vec3,
    rotation: Quat,
) {
    flight.flight = Some(Flight {
        from: camera_transform.translation,
        to: translation,
        path: Path::Straight {
            turn: Some((camera_transform.rotation, rotation)),
        },
        elapsed: 0.0,
    });
}

/// Carries the camera along its flight, stilling whatever speed it had, or
/// straight to its end while [`Animation::CameraFlights`] does not play.
/// Flying by hand ends it.
pub(crate) fn fly_camera_to_fit(
    real_time: Res<Time<Real>>,
    animations: Res<AnimationSettings>,
    pause_menu: Option<Res<PauseMenuState>>,
    ui_capture: Option<Res<UiInputCapture>>,
    by_hand: CameraByHand,
    mut flight: ResMut<CameraFlight>,
    mut camera: Query<(&mut Transform, &mut FlyCamera)>,
) {
    if spatial_viewer_ui::pause_menu_captures_input(pause_menu.as_deref(), ui_capture.as_deref()) {
        return;
    }
    let Some(active) = flight.flight.as_mut() else {
        return;
    };
    let Ok((mut transform, mut fly_camera)) = camera.single_mut() else {
        return;
    };
    if by_hand.flies() {
        flight.flight = None;
        return;
    }
    fly_camera.halt();
    active.settle_in(*by_hand.mode);
    active.elapsed += animations.animation_seconds(real_time.delta_secs());
    let progress = if animations.plays(Animation::CameraFlights) {
        (active.elapsed / active.duration()).min(1.0)
    } else {
        1.0
    };
    let (translation, rotation) = active.sample(progress);
    transform.translation = translation;
    if let Some(rotation) = rotation {
        transform.rotation = rotation;
    }
    if progress >= 1.0 {
        fly_camera.placed();
        flight.flight = None;
    }
}

/// Where to center a view turned by `rotation` on `corners`, and how far
/// back from that center the camera stands so every corner shows, the
/// outermost at the edge of the view. `tan_half_fov` is the tangent of half
/// the vertical field of view; `aspect` is width over height. `None`
/// without corners.
fn fit_view(
    corners: &[Vec3],
    rotation: Quat,
    tan_half_fov: f32,
    aspect: f32,
) -> Option<(Vec3, f32)> {
    let right = rotation * Vec3::X;
    let up = rotation * Vec3::Y;
    let forward = rotation * Vec3::NEG_Z;
    let origin = *corners.first()?;
    let local = |corner: Vec3| {
        let offset = corner - origin;
        Vec3::new(offset.dot(right), offset.dot(up), offset.dot(forward))
    };
    let (low, high) = corners.iter().fold(
        (Vec3::splat(f32::INFINITY), Vec3::splat(f32::NEG_INFINITY)),
        |(low, high), &corner| (low.min(local(corner)), high.max(local(corner))),
    );
    let middle = (low + high) * 0.5;
    let center = origin + right * middle.x + up * middle.y + forward * middle.z;
    let tan_half_width = tan_half_fov * aspect;
    let distance = corners
        .iter()
        .map(|&corner| {
            let offset = local(corner) - middle;
            // Nearer corners need the camera further back to fit.
            let across = (offset.x.abs() / tan_half_width).max(offset.y.abs() / tan_half_fov);
            across - offset.z
        })
        .fold(0.0, f32::max);
    Some((center, distance))
}

#[cfg(test)]
impl CameraFlight {
    pub(crate) fn destination(&self) -> Option<Vec3> {
        self.flight.as_ref().map(|flight| flight.to)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::camera_look::{fly_camera_rotation, LookAngles};

    #[test]
    fn changing_horizon_views_keeps_the_collection_in_frame() {
        let center = Vec3::new(100., -6., 4.);
        let facing = |angle: f32, distance: f32| {
            let (x, z) = angle.to_radians().sin_cos();
            Transform::from_translation(center + Vec3::new(x, 0.058, z) * distance)
                .looking_at(center, Vec3::Y)
        };
        let start = facing(329., 7.4);
        let end = facing(229., 6.2);
        let mut flight = CameraFlight::default();
        flight.orbit_to(&start, &end, center);
        let active = flight.flight.unwrap();
        for frame in 0..=60 {
            let (eye, facing) = active.sample(frame as f32 / 60.);
            assert!(
                eye.distance(center) >= 6.19,
                "camera cut inside the row at {eye:?}"
            );
            let target = (center - eye).normalize();
            assert!((facing.unwrap() * Vec3::NEG_Z).dot(target) > 0.999);
        }
        assert_eq!(active.sample(1.).0, end.translation);
    }

    #[test]
    fn fitting_a_picture_ends_level_without_spinning_or_in_free_look_never_turns() {
        let perspective = PerspectiveProjection {
            fov: 45.0_f32.to_radians(),
            aspect_ratio: 16.0 / 9.0,
            ..default()
        };
        for (pitch, roll) in [
            (0.2, 0.7),
            (1.5, -2.0),
            (-1.57, 0.4),
            (0.0, 3.1),
            (-1.0, 0.0),
        ] {
            let angles = LookAngles {
                yaw: 0.6,
                pitch,
                roll,
            };
            let camera = Transform::from_xyz(3.0, -2.0, 7.0).with_rotation(angles.rotation());
            for mode in CameraMode::ALL {
                let settled = fitted_view(&camera, mode);
                let place = camera.translation + camera.forward() * 9.0;
                let corners = billboard_view_corners(place, settled.rotation, Vec2::splat(1.0));
                let mut flight = CameraFlight::default();
                fly_to_fit(&mut flight, &camera, &perspective, &corners, 2.0, mode);
                let flight = flight.flight.unwrap();
                let shown: Vec<Quat> = (0..=60)
                    .map(|frame| {
                        let (_, turned) = flight.sample(frame as f32 / 60.0);
                        turned.unwrap_or(camera.rotation)
                    })
                    .collect();
                if mode == CameraMode::FreeLook {
                    assert_eq!(shown, vec![camera.rotation; 61], "turns from {angles:?}");
                } else {
                    assert!(is_level(shown[60]), "ends tilted from {angles:?}");
                }
                let turned: f32 = shown
                    .windows(2)
                    .map(|pair| angle_between(pair[0], pair[1]))
                    .sum();
                let shortest = angle_between(camera.rotation, shown[60]);
                assert!(
                    turned <= shortest * 1.05 + 0.02,
                    "turns {turned} for {shortest} from {angles:?}"
                );
                // The picture ends in the middle of the view.
                let ahead = (place - flight.to).normalize();
                assert!(ahead.dot(shown[60] * Vec3::NEG_Z) > 0.9999);
            }
        }
    }

    #[test]
    fn roll_and_level_keys_end_a_flight_in_the_free_modes() {
        use spatial_viewer_ui::{ControlBindings, ControlInputState, Input, TypingFocus};

        let bindings = ControlBindings::default();
        for (action, mode, ends) in [
            (Action::MoveForward, CameraMode::LevelHorizon, true),
            (Action::RollLeft, CameraMode::LevelHorizon, false),
            (Action::RollLeft, CameraMode::FreeLook, true),
            (Action::RollRight, CameraMode::SelfLevelling, true),
            (Action::LevelHorizon, CameraMode::FreeLook, true),
            (Action::LevelHorizon, CameraMode::LevelHorizon, false),
        ] {
            let Some(Input::Key(key)) = bindings.slots(action)[0].map(|chord| chord.input) else {
                panic!("{action:?} has a key");
            };
            let mut app = crate::test_fixtures::bare_app();
            app.insert_resource(mode)
                .init_resource::<Time<Real>>()
                .init_resource::<AnimationSettings>()
                .init_resource::<ControlBindings>()
                .init_resource::<ControlInputState>()
                .init_resource::<TypingFocus>()
                .init_resource::<ButtonInput<KeyCode>>()
                .init_resource::<ButtonInput<MouseButton>>()
                .init_resource::<CameraFlight>()
                .init_resource::<RightDragCursorState>()
                .add_systems(Update, fly_camera_to_fit);
            crate::test_fixtures::camera_at(Transform::IDENTITY).spawn(app.world_mut());
            fly_to_pose(
                &mut app.world_mut().resource_mut::<CameraFlight>(),
                &Transform::IDENTITY,
                Vec3::X,
                Quat::IDENTITY,
            );
            app.world_mut()
                .resource_mut::<ButtonInput<KeyCode>>()
                .press(key);
            app.update();
            assert_eq!(
                app.world().resource::<CameraFlight>().is_active(),
                !ends,
                "{action:?} in {mode:?}"
            );
        }
    }

    #[test]
    fn a_look_flick_within_one_frame_ends_a_flight_and_a_right_click_does_not() {
        use bevy::input::mouse::{MouseButtonInput, MouseMotion};
        use bevy::input::{ButtonState, InputPlugin};
        use bevy::window::WindowEvent;

        for (motion, ends) in [(30.0, true), (0.0, false)] {
            let mut app = crate::test_fixtures::scene_app();
            app.add_plugins((InputPlugin, crate::scene_pointer::ScenePointerPlugin))
                .add_systems(Update, fly_camera_to_fit);
            app.world_mut().resource_mut::<PauseMenuState>().resume();
            let window = crate::test_fixtures::spawn_primary_window(
                app.world_mut(),
                UVec2::new(800, 600),
                Some(Vec2::new(400.0, 300.0)),
            );
            crate::test_fixtures::camera_at(Transform::IDENTITY).spawn(app.world_mut());
            app.update();
            fly_to_pose(
                &mut app.world_mut().resource_mut::<CameraFlight>(),
                &Transform::IDENTITY,
                Vec3::X,
                fly_camera_rotation(1.0, 0.0),
            );
            let button = crate::test_fixtures::mouse_button(&app, Action::Look);
            let turned = |state| {
                WindowEvent::from(MouseButtonInput {
                    button,
                    state,
                    window,
                })
            };
            let moved = MouseMotion {
                delta: Vec2::new(motion, 0.0),
            };
            app.world_mut().write_message_batch([
                turned(ButtonState::Pressed),
                moved.into(),
                turned(ButtonState::Released),
            ]);
            crate::test_fixtures::run_input(&mut app);
            let flies = app.world().resource::<CameraFlight>().is_active();
            assert_eq!(flies, !ends, "after {motion} px");
        }
    }

    #[test]
    fn a_flight_to_a_tilted_view_ends_level_under_a_level_horizon() {
        let tilted = Quat::from_rotation_z(0.5);
        for mode in CameraMode::ALL {
            let mut flight = CameraFlight::default();
            fly_to_pose(&mut flight, &Transform::IDENTITY, Vec3::X, tilted);
            let mut flight = flight.flight.unwrap();
            flight.settle_in(mode);
            let (_, end) = flight.sample(1.0);
            assert_eq!(is_level(end.unwrap()), mode == CameraMode::LevelHorizon);
        }
    }

    #[test]
    fn a_turn_keeps_the_horizon_level_all_the_way() {
        use spatial_viewer_ui::{ControlBindings, ControlInputState, TypingFocus};

        let mut clock = Time::<Real>::default();
        clock.advance_by(std::time::Duration::from_millis(70));
        let mut app = crate::test_fixtures::bare_app();
        app.insert_resource(clock)
            .init_resource::<AnimationSettings>()
            .init_resource::<ControlBindings>()
            .init_resource::<ControlInputState>()
            .init_resource::<TypingFocus>()
            .init_resource::<ButtonInput<KeyCode>>()
            .init_resource::<ButtonInput<MouseButton>>()
            .init_resource::<CameraFlight>()
            .init_resource::<CameraMode>()
            .init_resource::<RightDragCursorState>()
            .add_systems(Update, fly_camera_to_fit);
        let camera = crate::test_fixtures::camera_at(Transform::IDENTITY).spawn(app.world_mut());
        fly_to_pose(
            &mut app.world_mut().resource_mut::<CameraFlight>(),
            &Transform::IDENTITY,
            Vec3::X,
            fly_camera_rotation(1.5, -0.25),
        );
        app.update();
        assert!(app.world().resource::<CameraFlight>().is_active());
        let shown = app.world().get::<Transform>(camera).unwrap();
        assert!(shown.rotation != Quat::IDENTITY);
        assert!(is_level(shown.rotation), "the horizon tilts mid-turn");
    }

    #[test]
    fn a_square_facing_the_camera_fills_the_narrower_side() {
        let tan_half_fov = (30f32).to_radians().tan();
        let corners = [(-1.0, -1.0), (1.0, -1.0), (1.0, 1.0), (-1.0, 1.0)]
            .map(|(x, y)| Vec3::new(x + 5.0, y, -20.0));
        let (center, distance) = fit_view(&corners, Quat::IDENTITY, tan_half_fov, 16.0 / 9.0)
            .expect("corners were given");
        assert!(center.distance(Vec3::new(5.0, 0.0, -20.0)) < 1e-4);
        assert!((distance - 1.0 / tan_half_fov).abs() < 1e-4);
    }

    #[test]
    fn a_deep_selection_backs_off_for_its_nearest_corner() {
        let tan_half_fov = 1.0;
        // Two unit squares, one 10 behind the other along the view.
        let corners: Vec<Vec3> = [0.0, -10.0]
            .into_iter()
            .flat_map(|z| [(-1.0, -1.0), (1.0, 1.0)].map(move |(x, y)| Vec3::new(x, y, z)))
            .collect();
        let (center, distance) =
            fit_view(&corners, Quat::IDENTITY, tan_half_fov, 1.0).expect("corners were given");
        assert!(center.distance(Vec3::new(0.0, 0.0, -5.0)) < 1e-4);
        // The near square sits 5 in front of the center.
        assert!((distance - 6.0).abs() < 1e-4);
        assert!(fit_view(&[], Quat::IDENTITY, 1.0, 1.0).is_none());
    }

    #[test]
    fn fit_shows_everything_when_nothing_is_selected_in_one_flight() {
        use bevy::ecs::system::RunSystemOnce;
        use spatial_viewer_ui::ControlBindings;

        let mut scene = crate::test_fixtures::empty_scene();
        let points = [(0, [0.0; 3]), (1, [2.0, 0.0, 0.0]), (2, [4.0, 0.0, 0.0])];
        scene.projection = crate::catalog_load::tests::test_snapshot(&points, true)
            .projection
            .into();
        let input = crate::folders::FolderViewState::default().layout_input(
            20.0,
            &scene.folders,
            &crate::folders::ManualArrangement::default(),
        );
        scene.image_points = crate::folders::lay_out_points(&scene.projection, &input).points;
        let mut app = crate::test_fixtures::scene_app_with(scene);
        app.insert_resource(CameraMode::FreeLook);
        app.world_mut().resource_mut::<PauseMenuState>().resume();
        let camera = crate::test_fixtures::camera_at(Transform::from_xyz(0.0, 0.0, 200.0))
            .with_projection(Projection::default())
            .spawn(app.world_mut());
        let fit = ControlBindings::default().slots(Action::FitSelection)[0];
        let Some(spatial_viewer_ui::Input::Key(fit)) = fit.map(|chord| chord.input) else {
            panic!("a key fits the selection");
        };
        let press = |app: &mut App| {
            let mut keys = app.world_mut().resource_mut::<ButtonInput<KeyCode>>();
            keys.reset_all();
            keys.press(fit);
            app.world_mut()
                .run_system_once(fit_selection_to_view)
                .unwrap();
        };

        press(&mut app);
        let flight = app.world().resource::<CameraFlight>();
        let everything = flight.destination().expect("F alone fits everything");
        assert!((everything.x - 40.0).abs() < 0.1, "{everything}");

        // The second tap, part way there, does not start the flight over.
        let mut flight = app.world_mut().resource_mut::<CameraFlight>();
        flight.flight.as_mut().unwrap().elapsed = 0.2;
        app.world_mut()
            .get_mut::<Transform>(camera)
            .unwrap()
            .translation = Vec3::splat(30.0);
        press(&mut app);
        let flight = app.world().resource::<CameraFlight>();
        assert_eq!(flight.flight.as_ref().unwrap().elapsed, 0.2);

        // With a selection, F fits that alone.
        app.world_mut()
            .resource_mut::<SelectionState>()
            .select_only_images([0]);
        press(&mut app);
        let flight = app.world().resource::<CameraFlight>();
        assert!(flight.destination().unwrap().x.abs() < 0.1);
        assert_eq!(flight.flight.as_ref().unwrap().elapsed, 0.0);

        // Upside down it stays so in free look alone.
        for mode in CameraMode::ALL {
            app.insert_resource(mode);
            app.world_mut()
                .get_mut::<Transform>(camera)
                .unwrap()
                .rotation = Quat::from_rotation_z(3.0);
            press(&mut app);
            let flight = app.world().resource::<CameraFlight>();
            let (_, turned) = flight.flight.as_ref().unwrap().sample(1.0);
            assert_eq!(turned.is_none(), mode == CameraMode::FreeLook, "{mode:?}");
        }
    }

    #[test]
    fn pictures_that_turn_about_an_axis_are_fitted_whole() {
        use bevy::ecs::system::RunSystemOnce;
        use spatial_viewer_ui::ControlBindings;

        let points: Vec<BillboardPoint> = [Vec3::ZERO, Vec3::new(9.0, 3.0, -4.0)]
            .into_iter()
            .enumerate()
            .map(|(id, at)| {
                crate::test_fixtures::point_with(id, at, |point| {
                    point.source_size = Some(UVec2::new(1600, 900));
                })
            })
            .collect();
        let scene = crate::test_fixtures::scene_with_points(points.clone());
        let half = content_half_extents(points[0].source_size, scene.billboard_world_size);
        let mut app = crate::test_fixtures::scene_app_with(scene);
        app.world_mut().resource_mut::<PauseMenuState>().resume();
        let perspective = PerspectiveProjection {
            fov: 45.0_f32.to_radians(),
            aspect_ratio: 16.0 / 9.0,
            ..default()
        };
        let camera = crate::test_fixtures::camera_at(Transform::default())
            .with_perspective(perspective.clone())
            .spawn(app.world_mut());
        let fit = ControlBindings::default().slots(Action::FitSelection)[0];
        let Some(spatial_viewer_ui::Input::Key(fit)) = fit.map(|chord| chord.input) else {
            panic!("a key fits the selection");
        };
        app.world_mut()
            .resource_mut::<ButtonInput<KeyCode>>()
            .press(fit);
        let tan = (perspective.fov * 0.5).tan() * Vec2::new(perspective.aspect_ratio, 1.0);
        for axis in [
            BillboardFacingAxis::All,
            BillboardFacingAxis::X,
            BillboardFacingAxis::Y,
            BillboardFacingAxis::Z,
        ] {
            app.world_mut()
                .resource_mut::<BillboardFacingSettings>()
                .axis = axis;
            for (yaw, pitch) in [(0.0, 0.0), (0.7, -0.4), (2.0, 0.5)] {
                let eye = Transform::from_xyz(20.0, 10.0, 60.0).with_rotation(Quat::from_euler(
                    EulerRot::YXZ,
                    yaw,
                    pitch,
                    0.0,
                ));
                *app.world_mut().get_mut::<Transform>(camera).unwrap() = eye;
                for fitted in [&points[..1], &points[..]] {
                    app.world_mut()
                        .resource_mut::<SelectionState>()
                        .select_only_images(fitted.iter().map(|point| point.image_id));
                    app.world_mut()
                        .run_system_once(fit_selection_to_view)
                        .unwrap();
                    let flight = app.world().resource::<CameraFlight>();
                    let at = flight.destination().unwrap();
                    let reach = fitted
                        .iter()
                        .flat_map(|point| {
                            let to_camera = (at - point.position).normalize();
                            let turned =
                                billboard_rotation(to_camera, *eye.back(), *eye.up(), axis);
                            billboard_view_corners(point.position, turned, half)
                        })
                        .map(|corner| {
                            let local = eye.rotation.inverse() * (corner - at);
                            assert!(local.z < 0.0);
                            (local.truncate().abs() / (-local.z * tan)).max_element()
                        })
                        .fold(0.0, f32::max);
                    let what = format!("{axis:?}, {} of them, {yaw} {pitch}", fitted.len());
                    assert!(reach <= 1.0 + 1e-3, "{what}: {reach}");
                    if fitted.len() == 1 {
                        assert!(reach > 0.999, "{what}: {reach}");
                    }
                }
            }
        }
    }

    #[test]
    fn a_double_click_flies_to_a_picture_as_fitting_it_does_and_to_nothing_else() {
        use crate::folders::{FolderKey, FolderScene};
        use crate::image_loading::make_test_resident;
        use crate::scene_pointer::{PointerSurface, Region, ScenePointerPlugin};
        use crate::test_fixtures;
        use spatial_viewer_ui::ControlBindings;

        const SIZE: UVec2 = UVec2::new(1280, 720);
        /// Ahead of the camera, which does not look along an axis.
        fn eye() -> Transform {
            Transform::from_xyz(3.0, 2.0, 30.0).with_rotation(Quat::from_euler(
                EulerRot::YXZ,
                0.4,
                -0.2,
                0.3,
            ))
        }
        let ahead = eye().transform_point(Vec3::new(0.0, 0.0, -20.0));
        let app_with = |is_video: bool| {
            let points = vec![
                test_fixtures::point_with(1, ahead, |point| {
                    point.source_size = Some(UVec2::new(1600, 900));
                    point.is_video = is_video;
                }),
                test_fixtures::point(2, ahead + Vec3::Y * 40.0),
            ];
            let mut app = test_fixtures::scene_app_with(test_fixtures::scene_with_points(points));
            app.add_plugins(ScenePointerPlugin)
                .insert_resource(bevy::time::TimeUpdateStrategy::ManualDuration(
                    std::time::Duration::from_millis(16),
                ))
                .add_systems(
                    Update,
                    (
                        crate::manual_spacing::handle_selection_and_drag,
                        fit_selection_to_view,
                    )
                        .chain(),
                );
            app.world_mut().resource_mut::<PauseMenuState>().resume();
            test_fixtures::camera_at(eye())
                .with_perspective(PerspectiveProjection {
                    aspect_ratio: 1280.0 / 720.0,
                    ..default()
                })
                .with_viewport(SIZE)
                .spawn(app.world_mut());
            let middle = SIZE.as_vec2() * 0.5;
            test_fixtures::spawn_primary_window(app.world_mut(), SIZE, Some(middle));
            app
        };
        let show_picture = |app: &mut App| {
            let point = app.world().resource::<ExplorerScene>().image_points[0].clone();
            let (entity, _) = make_test_resident(app.world_mut(), point);
            let pose = Transform::from_translation(ahead).with_rotation(eye().rotation);
            app.world_mut().entity_mut(entity).insert((
                pose,
                GlobalTransform::from(pose),
                Visibility::Visible,
            ));
        };
        let destination = |app: &App| app.world().resource::<CameraFlight>().destination();
        let double_click = |app: &mut App| {
            let button = test_fixtures::mouse_button(app, Action::Select);
            for click in 0..2 {
                assert_eq!(destination(app), None, "before click {click}");
                for down in [true, false] {
                    let mut buttons = app.world_mut().resource_mut::<ButtonInput<MouseButton>>();
                    buttons.clear();
                    if down {
                        buttons.press(button);
                    } else {
                        buttons.release(button);
                    }
                    app.update();
                }
            }
            destination(app)
        };

        // The same view as F has with only that picture selected, whatever
        // else is.
        let mut fitted = app_with(false);
        show_picture(&mut fitted);
        fitted
            .world_mut()
            .resource_mut::<SelectionState>()
            .select_only_images([1]);
        let fit = ControlBindings::default().slots(Action::FitSelection)[0];
        let Some(spatial_viewer_ui::Input::Key(fit)) = fit.map(|chord| chord.input) else {
            panic!("a key fits the selection");
        };
        fitted
            .world_mut()
            .resource_mut::<ButtonInput<KeyCode>>()
            .press(fit);
        fitted.update();
        let expected = destination(&fitted).expect("F fits the selection");

        for selected in [vec![], vec![1], vec![2], vec![1, 2]] {
            let mut app = app_with(false);
            show_picture(&mut app);
            app.world_mut()
                .resource_mut::<SelectionState>()
                .select_only_images(selected.iter().copied());
            assert_eq!(double_click(&mut app), Some(expected), "{selected:?}");
            let selection = app.world().resource::<SelectionState>();
            assert!(selection.selected().eq([1]), "{selected:?}");
        }

        // Its menu does so for a video too, which a double-click leaves be.
        let mut app = app_with(true);
        show_picture(&mut app);
        assert_eq!(double_click(&mut app), None);
        app.world_mut().write_message(FitPicture(1));
        app.update();
        assert_eq!(destination(&app), Some(expected));

        // A folder and what lies in front of the picture keep theirs.
        let mut app = app_with(false);
        app.world_mut().resource_mut::<ExplorerScene>().folders =
            FolderScene::closed_cube(FolderKey::group("cube"), ahead, 3.0);
        assert_eq!(double_click(&mut app), None);
        let mut app = app_with(false);
        show_picture(&mut app);
        let card = Transform::from_translation(eye().transform_point(Vec3::new(0.0, 0.0, -5.0)))
            .with_rotation(eye().rotation);
        app.world_mut().spawn((
            PointerSurface::quad(Region::Handle),
            card,
            GlobalTransform::from(card),
            InheritedVisibility::VISIBLE,
        ));
        assert_eq!(double_click(&mut app), None);
    }

    #[test]
    fn active_camera_flight_pauses_while_modal_owns_input() {
        use spatial_viewer_ui::{ControlBindings, ControlInputState, TypingFocus};

        let mut clock = Time::<Real>::default();
        clock.advance_by(std::time::Duration::from_millis(70));
        let mut app = crate::test_fixtures::bare_app();
        app.insert_resource(clock)
            .init_resource::<AnimationSettings>()
            .init_resource::<ControlBindings>()
            .init_resource::<ControlInputState>()
            .init_resource::<TypingFocus>()
            .init_resource::<ButtonInput<KeyCode>>()
            .init_resource::<ButtonInput<MouseButton>>()
            .init_resource::<PauseMenuState>()
            .insert_resource(UiInputCapture {
                menu_open: true,
                ..default()
            })
            .init_resource::<CameraFlight>()
            .init_resource::<CameraMode>()
            .init_resource::<RightDragCursorState>()
            .add_systems(Update, fly_camera_to_fit);
        let camera = crate::test_fixtures::camera_at(Transform::IDENTITY).spawn(app.world_mut());
        fly_to_pose(
            &mut app.world_mut().resource_mut::<CameraFlight>(),
            &Transform::IDENTITY,
            Vec3::new(10.0, 0.0, 0.0),
            fly_camera_rotation(1.0, 0.0),
        );
        app.update();
        assert_eq!(
            *app.world().get::<Transform>(camera).unwrap(),
            Transform::IDENTITY,
            "an active camera flight must not advance behind a fullscreen modal like 2D Discover"
        );
    }

    #[test]
    fn focused_billboard_pose_matches_fit_view_distance_in_front_of_rotated_camera() {
        let camera = Transform::from_xyz(3.0, -2.0, 7.0).with_rotation(Quat::from_euler(
            EulerRot::YXZ,
            0.85,
            -0.35,
            0.0,
        ));
        let perspective = PerspectiveProjection {
            fov: 45.0_f32.to_radians(),
            aspect_ratio: 16.0 / 9.0,
            ..default()
        };
        let cube_size = 4.68;
        for half in [
            Vec2::splat(cube_size * 0.5),
            Vec2::new(cube_size * 0.5, cube_size * 0.5 * 9.0 / 16.0),
            Vec2::new(cube_size * 0.5 * 9.0 / 16.0, cube_size * 0.5),
        ] {
            let pose = focused_billboard_pose(
                &camera,
                &perspective,
                half,
                BillboardFacingAxis::All,
                cube_size,
            );
            assert_eq!(pose.scale, Vec3::ONE);
            let offset = pose.translation - camera.translation;
            let expected_dir = *camera.forward();
            assert!(
                offset.normalize().dot(expected_dir) > 0.9999,
                "billboard must lie directly along camera forward"
            );
            // Fitting the spawned billboard's corners from the camera must leave
            // the camera right where it already is (exact inverse of FitSelection).
            let corners = billboard_view_corners(pose.translation, camera.rotation, half);
            let mut flight = CameraFlight::default();
            fly_to_fit(
                &mut flight,
                &camera,
                &perspective,
                &corners,
                cube_size,
                CameraMode::default(),
            );
            let dest = flight.destination().expect("flight destination");
            assert!(
                dest.distance(camera.translation) < 1e-3,
                "focused pose {pose:?} did not match fly_to_fit destination {dest:?}"
            );
        }
    }

    #[test]
    fn focused_billboard_pose_fits_rendered_corners_for_axis_locked_facing() {
        let camera = Transform::from_xyz(0.0, 0.0, 10.0);
        let perspective = PerspectiveProjection {
            fov: 45.0_f32.to_radians(),
            aspect_ratio: 16.0 / 9.0,
            ..default()
        };
        let cube_size = 4.68;
        // 4:1 panoramic image: with X-axis facing, local +Y becomes +X so the
        // rendered card stands tall relative to a level camera; every projected
        // corner must still stay within [-1, 1] NDC.
        let half_extents = Vec2::new(cube_size * 0.5, cube_size * 0.125);
        let pose = focused_billboard_pose(
            &camera,
            &perspective,
            half_extents,
            BillboardFacingAxis::X,
            cube_size,
        );
        let tan_y = (perspective.fov * 0.5).tan();
        let tan_x = tan_y * perspective.aspect_ratio;
        for corner in billboard_view_corners(pose.translation, pose.rotation, half_extents) {
            let local = camera.rotation.inverse() * (corner - camera.translation);
            let depth = -local.z;
            assert!(depth > 0.0);
            let ndc_x = local.x / (depth * tan_x);
            let ndc_y = local.y / (depth * tan_y);
            assert!(
                ndc_x.abs() <= 1.0 + 1e-3 && ndc_y.abs() <= 1.0 + 1e-3,
                "rendered corner {corner:?} projected outside viewport: ({ndc_x}, {ndc_y})"
            );
        }
    }
}
