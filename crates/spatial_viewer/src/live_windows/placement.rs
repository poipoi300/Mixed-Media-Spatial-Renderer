//! Where windows go: listing them for the picker, starting a picked one in
//! front of the view or on the screen, laying the screen out, and taking
//! windows off and onto the screen as the selection moves them.

use bevy::ecs::system::SystemParam;
use bevy::prelude::*;
use bevy::window::PrimaryWindow;
use desktop_windows::{
    list_windows, CaptureIndicator, CaptureOptions, Error, FramePacing, WindowCapture, WindowId,
    WindowInfo,
};
use spatial_viewer_ui::{WindowPicker, WindowPickerEntry, WindowPlacement};

use super::input::PointerRay;
use super::{
    spawn_live_window, window_geometry, LiveScreen, LiveScreenPanel, LiveWindow, LiveWindowAssets,
    WindowGeometry, IN_VIEW_FRAMES_PER_SECOND, OUTLINE_DEPTH, WINDOW_PIXEL_WORLD_SIZE,
};
use crate::manual_spacing::{PlaceableMoved, SelectionState};
use crate::video_controls::ray_rect_hit;
use crate::FlyCamera;

/// The screen's panel is a unit square scaled to size.
const UNIT_HALF_EXTENTS: Vec2 = Vec2::splat(0.5);

/// A new window keeps the in-view rate until pacing first looks at it.
pub(super) const STARTING_PACING: FramePacing =
    FramePacing::frames_per_second(IN_VIEW_FRAMES_PER_SECOND);
/// Most of the view a newly placed window or screen may take; past it, it is
/// placed further away and shows smaller than 1:1.
const PLACED_VIEW_SHARE: f32 = 0.85;
const SCREEN_GAP_PIXELS: f32 = 32.0;
const SCREEN_MARGIN_PIXELS: f32 = 32.0;
/// The size of a screen left empty while a window is dragged off it, so it
/// stays a place to drop the window back on.
const EMPTY_SCREEN_PIXELS: Vec2 = Vec2::new(960.0, 540.0);
/// The screen's panel sits this far behind its windows' outlines.
const PANEL_DEPTH: f32 = OUTLINE_DEPTH * 2.0;

/// The windows the picker shows, in its order.
#[derive(Resource, Default)]
pub(super) struct ListedWindows(Vec<WindowInfo>);

/// A window whose capture is running, not yet in the world.
pub(super) struct StartedWindow {
    pub(super) id: WindowId,
    pub(super) process_id: u32,
    pub(super) title: String,
    pub(super) capture: WindowCapture,
    pub(super) frame_size: UVec2,
}

pub(super) fn start_window(info: &WindowInfo) -> Result<StartedWindow, Error> {
    let options = |indicator| CaptureOptions {
        include_pointer: false,
        indicator,
        pacing: STARTING_PACING,
    };
    // The recording border the OS draws around the real window is only noise
    // here. Hiding it is cosmetic, so wherever the OS will not (too old, or
    // it refuses this process), the window is captured with it.
    let capture = match WindowCapture::start(info.id, &options(CaptureIndicator::Hidden)) {
        Ok(capture) => capture,
        Err(error) => {
            info!("capturing {:?} with its border: {error}", info.title);
            WindowCapture::start(info.id, &options(CaptureIndicator::SystemDefault))?
        }
    };
    Ok(StartedWindow {
        id: info.id,
        process_id: info.process_id,
        title: info.title.clone(),
        capture,
        frame_size: UVec2::new(info.width, info.height).max(UVec2::ONE),
    })
}

/// How the view sees the world, for placing things at a pixel scale.
pub(super) struct ViewGeometry {
    pub(super) transform: Transform,
    tan_half_fov: f32,
    aspect: f32,
    /// Height of the window the view is shown in, in physical pixels.
    height_pixels: f32,
}

impl ViewGeometry {
    /// How far from the view a window shows one pixel per screen pixel.
    pub(super) fn one_to_one_distance(&self) -> f32 {
        WINDOW_PIXEL_WORLD_SIZE * self.height_pixels / (2.0 * self.tan_half_fov)
    }

    /// In front of the view, facing it, at 1:1 or as near as `size` (world
    /// units) fits in the view.
    pub(super) fn ahead(&self, size: Vec2) -> Transform {
        let fits_height = size.y / (2.0 * self.tan_half_fov * PLACED_VIEW_SHARE);
        let fits_width = size.x / (2.0 * self.tan_half_fov * self.aspect * PLACED_VIEW_SHARE);
        let distance = self.one_to_one_distance().max(fits_height).max(fits_width);
        Transform {
            translation: self.transform.translation + self.transform.forward() * distance,
            rotation: self.transform.rotation,
            scale: Vec3::ONE,
        }
    }
}

#[derive(SystemParam)]
pub(super) struct ViewPose<'w, 's> {
    camera: Query<'w, 's, (&'static Transform, &'static Projection), With<FlyCamera>>,
    window: Query<'w, 's, &'static Window, With<PrimaryWindow>>,
}

impl ViewPose<'_, '_> {
    pub(super) fn geometry(&self) -> Option<ViewGeometry> {
        let (transform, Projection::Perspective(perspective)) = self.camera.get_single().ok()?
        else {
            return None;
        };
        let window = self.window.get_single().ok()?;
        Some(ViewGeometry {
            transform: *transform,
            tan_half_fov: (perspective.fov * 0.5).tan(),
            aspect: perspective.aspect_ratio,
            height_pixels: window.resolution.physical_height() as f32,
        })
    }
}

/// Lists the windows when the picker asks, and places the one picked.
#[allow(clippy::too_many_arguments)]
pub(super) fn list_and_place_picked_windows(
    mut commands: Commands,
    mut picker: ResMut<WindowPicker>,
    mut listed: ResMut<ListedWindows>,
    live: Query<&LiveWindow>,
    assets: Res<LiveWindowAssets>,
    mut materials: ResMut<Assets<StandardMaterial>>,
    view: ViewPose,
    mut screens: Query<&mut LiveScreen>,
) {
    if picker.take_list_request() {
        match list_windows() {
            Ok(windows) => {
                let own_process = std::process::id();
                listed.0 = windows
                    .into_iter()
                    .filter(|info| info.process_id != own_process)
                    .filter(|info| live.iter().all(|window| window.id != info.id))
                    .collect();
                let entries = listed
                    .0
                    .iter()
                    .map(|info| WindowPickerEntry {
                        title: info.title.clone(),
                        executable: info.executable_name.clone(),
                    })
                    .collect();
                let status = match listed.0.len() {
                    0 => "No other windows are open.".to_owned(),
                    1 => "1 window".to_owned(),
                    count => format!("{count} windows"),
                };
                picker.show(entries, status);
            }
            Err(error) => {
                listed.0.clear();
                picker.show(Vec::new(), error.to_string());
            }
        }
    }
    let Some((index, placement)) = picker.take_placement_request() else {
        return;
    };
    let (Some(info), Some(view)) = (listed.0.get(index), view.geometry()) else {
        return;
    };
    let started = match start_window(info) {
        Ok(started) => started,
        Err(error) => {
            warn!("cannot capture {:?}: {error}", info.title);
            picker.set_status(format!("Could not capture {}: {error}", info.title));
            return;
        }
    };
    let geometry = window_geometry(started.frame_size);
    // A docked window moves into its slot when the screen is next laid out.
    let ahead = geometry.pose_with_middle_at(view.ahead(geometry.footprint));
    let window = spawn_live_window(&mut commands, &assets, &mut materials, started, ahead);
    if placement == WindowPlacement::AddToScreen {
        dock(
            window,
            None,
            &geometry,
            &view,
            &mut screens,
            &mut commands,
            &assets,
        );
    }
}

/// Puts `window` on the screen at `slot` (at the end when `None`), making
/// the screen in front of the view if there is none yet. There is one
/// screen for now.
pub(super) fn dock(
    window: Entity,
    slot: Option<usize>,
    geometry: &WindowGeometry,
    view: &ViewGeometry,
    screens: &mut Query<&mut LiveScreen>,
    commands: &mut Commands,
    assets: &LiveWindowAssets,
) {
    if let Some(mut screen) = screens.iter_mut().next() {
        screen.members.retain(|member| *member != window);
        let slot = slot
            .unwrap_or(screen.members.len())
            .min(screen.members.len());
        screen.members.insert(slot, window);
        return;
    }
    let margin = Vec2::splat(2.0 * SCREEN_MARGIN_PIXELS * WINDOW_PIXEL_WORLD_SIZE);
    spawn_screen(
        commands,
        assets,
        view.ahead(geometry.footprint + margin),
        vec![window],
    );
}

/// Makes a screen at `pose` holding `members`, laid out from the next frame.
pub(super) fn spawn_screen(
    commands: &mut Commands,
    assets: &LiveWindowAssets,
    pose: Transform,
    members: Vec<Entity>,
) -> Entity {
    let screen = commands.spawn_empty().id();
    let panel = commands
        .spawn((
            Mesh3d(assets.quad.clone()),
            MeshMaterial3d(assets.panel.clone()),
            Transform::from_xyz(0.0, 0.0, -PANEL_DEPTH),
            LiveScreenPanel { screen },
        ))
        .id();
    commands
        .entity(screen)
        .insert((
            pose,
            Visibility::default(),
            Name::new("live window screen"),
            LiveScreen { members, panel },
        ))
        .add_child(panel);
    screen
}

/// Takes `window` off any screen; it stays where it is.
pub(super) fn undock(window: Entity, screens: &mut Query<&mut LiveScreen>) {
    for mut screen in screens.iter_mut() {
        screen.members.retain(|member| *member != window);
    }
}

/// Follows what the selection does to windows: one that starts moving
/// leaves its screen, and one a drag drops with the pointer over a screen's
/// panel docks there, in the slot under the pointer.
#[allow(clippy::too_many_arguments)]
pub(super) fn follow_placeable_moves(
    mut commands: Commands,
    mut moves: EventReader<PlaceableMoved>,
    assets: Res<LiveWindowAssets>,
    ray: PointerRay,
    view: ViewPose,
    windows: Query<(&LiveWindow, &Transform)>,
    panels: Query<(&LiveScreenPanel, &GlobalTransform)>,
    screen_poses: Query<&GlobalTransform, With<LiveScreen>>,
    mut screens: Query<&mut LiveScreen>,
) {
    for event in moves.read() {
        match *event {
            PlaceableMoved::Lifted(window) => {
                if windows.contains(window) {
                    undock(window, &mut screens);
                }
            }
            PlaceableMoved::Settled {
                entity: window,
                followed_pointer: true,
            } => {
                let (Ok((live, _)), Some((origin, direction)), Some(view)) =
                    (windows.get(window), ray.current(), view.geometry())
                else {
                    continue;
                };
                let Some(slot) = drop_slot(
                    origin,
                    direction,
                    &panels,
                    &screen_poses,
                    &screens,
                    &windows,
                ) else {
                    continue;
                };
                dock(
                    window,
                    Some(slot),
                    &window_geometry(live.frame_size),
                    &view,
                    &mut screens,
                    &mut commands,
                    &assets,
                );
            }
            PlaceableMoved::Settled { .. } => {}
        }
    }
}

/// The slot on the screen whose panel the pointer ray is on: the number of
/// its windows left of the pointer. `None` off every panel. (There is one
/// screen, which [`dock`] docks to.)
fn drop_slot(
    origin: Vec3,
    direction: Vec3,
    panels: &Query<(&LiveScreenPanel, &GlobalTransform)>,
    screen_poses: &Query<&GlobalTransform, With<LiveScreen>>,
    screens: &Query<&mut LiveScreen>,
    windows: &Query<(&LiveWindow, &Transform)>,
) -> Option<usize> {
    let (screen_entity, drop_point) = panels
        .iter()
        .filter_map(|(panel, panel_pose)| {
            let (distance, _) = ray_rect_hit(origin, direction, panel_pose, UNIT_HALF_EXTENTS)?;
            Some((panel.screen, origin + direction * distance, distance))
        })
        .min_by(|left, right| left.2.total_cmp(&right.2))
        .map(|(screen, point, _)| (screen, point))?;
    let to_screen = screen_poses.get(screen_entity).ok()?.affine().inverse();
    let drop_x = to_screen.transform_point3(drop_point).x;
    let slot = screens
        .get(screen_entity)
        .ok()?
        .members
        .iter()
        .filter_map(|member| windows.get(*member).ok())
        .filter(|(_, member_pose)| to_screen.transform_point3(member_pose.translation).x < drop_x)
        .count();
    Some(slot)
}

/// Where a screen puts its windows and how large its panel is, in the
/// screen's own plane: the windows side by side, tops aligned, the row
/// centered.
#[derive(Debug, PartialEq)]
pub(super) struct ScreenLayout {
    /// Each window's own origin (its bar's center), in `members` order.
    pub(super) origins: Vec<Vec2>,
    pub(super) panel_size: Vec2,
}

pub(super) fn screen_layout(windows: &[WindowGeometry]) -> ScreenLayout {
    let gap = SCREEN_GAP_PIXELS * WINDOW_PIXEL_WORLD_SIZE;
    let margin = SCREEN_MARGIN_PIXELS * WINDOW_PIXEL_WORLD_SIZE;
    if windows.is_empty() {
        return ScreenLayout {
            origins: Vec::new(),
            panel_size: EMPTY_SCREEN_PIXELS * WINDOW_PIXEL_WORLD_SIZE,
        };
    }
    let row_width = windows.iter().map(|window| window.footprint.x).sum::<f32>()
        + gap * (windows.len() - 1) as f32;
    let row_height = windows
        .iter()
        .map(|window| window.footprint.y)
        .fold(0.0, f32::max);
    let top = row_height * 0.5;
    let mut left = -row_width * 0.5;
    let origins = windows
        .iter()
        .map(|window| {
            let content_center = Vec2::new(
                left + window.footprint.x * 0.5,
                top - window.content.y * 0.5,
            );
            left += window.footprint.x + gap;
            content_center - window.content_center()
        })
        .collect();
    ScreenLayout {
        origins,
        panel_size: Vec2::new(row_width, row_height) + Vec2::splat(2.0 * margin),
    }
}

type ScreenPanelTransforms<'w, 's> = Query<
    'w,
    's,
    &'static mut Transform,
    (
        With<LiveScreenPanel>,
        Without<LiveWindow>,
        Without<LiveScreen>,
    ),
>;

/// Places each screen's windows in their slots and sizes its panel. A
/// screen left empty goes once no press is moving things (a window dragged
/// off it may be dropped back); docking makes a new one.
pub(super) fn layout_live_screens(
    mut commands: Commands,
    selection: Res<SelectionState>,
    screens: Query<(Entity, &LiveScreen, &Transform), Without<LiveWindow>>,
    mut windows: Query<(&LiveWindow, &mut Transform), Without<LiveScreen>>,
    mut panels: ScreenPanelTransforms,
) {
    for (screen_entity, screen, screen_transform) in &screens {
        if screen.members.is_empty() && !selection.pressing() {
            commands.entity(screen_entity).despawn_recursive();
            continue;
        }
        let (members, geometries): (Vec<Entity>, Vec<WindowGeometry>) = screen
            .members
            .iter()
            .filter_map(|member| {
                let (window, _) = windows.get(*member).ok()?;
                Some((*member, window_geometry(window.frame_size)))
            })
            .unzip();
        let layout = screen_layout(&geometries);
        for (member, origin) in members.into_iter().zip(&layout.origins) {
            if let Ok((_, mut transform)) = windows.get_mut(member) {
                let placed = Transform {
                    translation: screen_transform.transform_point(origin.extend(0.0)),
                    rotation: screen_transform.rotation,
                    scale: Vec3::ONE,
                };
                transform.set_if_neq(placed);
            }
        }
        if let Ok(mut panel) = panels.get_mut(screen.panel) {
            let sized = Transform::from_xyz(0.0, 0.0, -PANEL_DEPTH)
                .with_scale(layout.panel_size.extend(1.0));
            panel.set_if_neq(sized);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_screen_centers_its_row_with_tops_aligned() {
        let tall = window_geometry(UVec2::new(800, 1000));
        let short = window_geometry(UVec2::new(400, 300));
        let layout = screen_layout(&[tall, short]);
        let gap = SCREEN_GAP_PIXELS * WINDOW_PIXEL_WORLD_SIZE;
        let [first, second] = layout.origins[..] else {
            panic!("two windows were laid out");
        };
        // Tops level.
        let top = |origin: Vec2, geometry: WindowGeometry| {
            origin.y + geometry.content_center().y + geometry.content.y * 0.5
        };
        assert!((top(first, tall) - top(second, short)).abs() < 1e-5);
        // Side by side with one gap between, the row centered on the screen.
        let first_right = first.x + tall.footprint.x * 0.5;
        let second_left = second.x - short.footprint.x * 0.5;
        assert!((second_left - first_right - gap).abs() < 1e-5);
        let row_left = first.x - tall.footprint.x * 0.5;
        let row_right = second.x + short.footprint.x * 0.5;
        assert!((row_left + row_right).abs() < 1e-5);
        assert!(layout.panel_size.x > row_right - row_left);
    }

    #[test]
    fn an_empty_screen_keeps_a_size_to_dock_to() {
        let layout = screen_layout(&[]);
        assert!(layout.origins.is_empty());
        assert!(layout.panel_size.min_element() > 0.0);
    }

    #[test]
    fn a_window_ahead_shows_one_to_one_when_it_fits() {
        let view = ViewGeometry {
            transform: Transform::IDENTITY,
            tan_half_fov: (std::f32::consts::FRAC_PI_4 * 0.5).tan(),
            aspect: 16.0 / 9.0,
            height_pixels: 1080.0,
        };
        let small = window_geometry(UVec2::new(800, 600));
        let placed = view.ahead(small.footprint);
        assert!((-placed.translation.z - view.one_to_one_distance()).abs() < 1e-4);
        // At 1:1 distance, the view's height in world units is its height in
        // pixels times the window pixel size.
        let visible_height = 2.0 * view.one_to_one_distance() * view.tan_half_fov;
        assert!((visible_height - 1080.0 * WINDOW_PIXEL_WORLD_SIZE).abs() < 1e-4);

        let huge = window_geometry(UVec2::new(3840, 2160));
        assert!(-view.ahead(huge.footprint).translation.z > view.one_to_one_distance());
    }
}
