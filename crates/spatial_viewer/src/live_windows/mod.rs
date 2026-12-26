//! Other applications' windows, live in the world: captured continuously,
//! shown at their own pixel size and used directly with the mouse and
//! keyboard. See `docs/live_windows.md` for the interaction rules.
//!
//! Each window is a root entity at the center of its bar, the part the
//! viewer owns: it is a [`Placeable`], so the selection tools select, move
//! and frame the window by it. Hanging from it are the content quad (the
//! captured frames) above the bar, the bar's own quad and the outline that
//! marks keyboard focus. Windows are never parented to a screen; a screen
//! lays its windows out by writing their transforms, so docking and
//! undocking only edit the row's order.

mod arrangement;
mod input;
mod keyboard;
mod menu;
mod placement;
mod scan_codes;

use bevy::asset::RenderAssetUsages;
use bevy::camera::CameraUpdateSystems;
use bevy::prelude::*;
use bevy::render::render_resource::{Extent3d, TextureDimension, TextureFormat};
use bevy::transform::TransformSystems;
use desktop_windows::{FramePacing, WindowCapture, WindowId};
use spatial_viewer_ui::{
    update_typing_focus, ContextMenuPlugin, ContextMenuSystems, InputFrameSystems,
    WindowKeyboardFocus, WindowPicker,
};

use crate::manual_spacing::{handle_selection_and_drag, Placeable};
use crate::scene_pointer::ScenePointerSystems;
use crate::window_frame::{
    FrameContent, FramePart, FramedSurfaceGeometry, WindowFrame, OUTLINE_DEPTH,
};
use crate::BILLBOARD_WORLD_SIZE;
use arrangement::{ArrangeWindows, Asked, LiveRow, Stand};
pub(crate) use arrangement::{Client, WindowEdit};
pub(crate) use input::LivePassthrough;
use menu::LiveWindowMenuCommand;

/// World size of one window pixel, the same for every window so they keep
/// their relative sizes from the desktop: a 1080-pixel-tall window stands
/// two cubes tall.
const WINDOW_PIXEL_WORLD_SIZE: f32 = BILLBOARD_WORLD_SIZE * 2.0 / 1080.0;
/// Frames a window keeps while it is in view but unfocused; a window with
/// viewer keyboard focus or niri compositor focus keeps every frame.
const IN_VIEW_FRAMES_PER_SECOND: u32 = 30;

pub(crate) struct LiveWindowsPlugin;

impl Plugin for LiveWindowsPlugin {
    fn build(&self, app: &mut App) {
        arrangement::arrange_windows(app);
        app.init_resource::<WindowPicker>()
            .init_resource::<WindowKeyboardFocus>()
            .init_resource::<placement::ListedWindows>()
            .init_resource::<placement::PendingSessionLaunches>()
            .init_resource::<input::LivePassthrough>()
            .init_resource::<keyboard::LiveWindowKeyboard>()
            .init_resource::<LiveWindowFrameBytes>()
            .init_resource::<menu::LiveWindowMenuTarget>()
            .init_resource::<crate::arrangement_history::ArrangementHistory>()
            .add_plugins(ContextMenuPlugin::<LiveWindowMenuCommand>::default())
            .add_systems(Startup, create_live_window_assets)
            .add_systems(
                PreUpdate,
                (
                    input::start_passthrough.before(ScenePointerSystems::Aim),
                    input::claim_held_pointer.in_set(ScenePointerSystems::Offer),
                    (
                        input::follow_scene_pointer,
                        // Who has the keyboard is settled before anyone reads
                        // this frame's keys: the windows next, and the viewer
                        // in `Update`.
                        input::hold_input_while_looking,
                        keyboard::follow_keyboard_focus,
                        publish_keyboard_focus,
                        input::forward_host_input_to_session,
                    )
                        .chain()
                        .in_set(ScenePointerSystems::Deliver),
                ),
            )
            .add_systems(
                PreUpdate,
                input::deliver_passthrough_input.before(InputFrameSystems),
            )
            .add_systems(
                Update,
                placement::list_and_place_picked_windows
                    .after(handle_selection_and_drag)
                    .before(ArrangeWindows),
            )
            .add_systems(
                Update,
                (
                    input::route_live_window_right_clicks,
                    pace_live_windows,
                    style_live_window_chrome,
                )
                    .chain()
                    // Reads the keyboard as actions, so after this frame's
                    // typing state is settled; follows what the selection
                    // moved this frame.
                    .after(update_typing_focus)
                    .after(ArrangeWindows),
            )
            .add_systems(
                Update,
                menu::live_window_menu_systems()
                    .before(crate::folders::record_arrangement_history)
                    .after(input::route_live_window_right_clicks)
                    .after(ContextMenuSystems::Input)
                    .before(ContextMenuSystems::Render),
            )
            // With every pose of the frame about to be drawn final, so the
            // window is lined up with what the user sees.
            .add_systems(
                PostUpdate,
                input::aim_live_window_pointer
                    .after(TransformSystems::Propagate)
                    .after(CameraUpdateSystems),
            );
    }
}

/// A captured window in the world.
#[derive(Component)]
pub(crate) struct LiveWindow {
    id: WindowId,
    /// The program the window belongs to, which tells a window apart from a
    /// later one the system gave the same id.
    process_id: u32,
    title: String,
    capture: WindowCapture,
    pacing: FramePacing,
    /// Size of the frames shown, in pixels; the content's world size
    /// follows it.
    frame_size: UVec2,
    /// Where it stands while it is not docked.
    stand: Stand,
    asked: Option<Asked>,
    material: Handle<StandardMaterial>,
    content: Entity,
}

impl LiveWindow {
    pub(crate) fn title(&self) -> &str {
        &self.title
    }
}

/// The quad showing a window's frames.
#[derive(Component)]
struct LiveWindowContent;

/// The screen: a flat panel holding the windows of the [`LiveRow`].
#[derive(Component)]
pub(crate) struct LiveScreen {
    panel: Entity,
}

/// The screen's backdrop, sized by its layout.
#[derive(Component)]
pub(crate) struct LiveScreenPanel;

/// Bytes of the frames live windows may upload in one frame, reserved in the
/// GPU upload budget so a window frame is never deferred behind image
/// tiles (a deferred replacement shows blank for a frame).
#[derive(Resource, Default)]
pub(crate) struct LiveWindowFrameBytes(pub(crate) usize);

#[derive(Resource)]
struct LiveWindowAssets {
    quad: Handle<Mesh>,
    panel: Handle<StandardMaterial>,
}

fn flat_material(color: Color) -> StandardMaterial {
    StandardMaterial {
        base_color: color,
        unlit: true,
        cull_mode: None,
        ..default()
    }
}

fn create_live_window_assets(
    mut commands: Commands,
    mut meshes: ResMut<Assets<Mesh>>,
    mut materials: ResMut<Assets<StandardMaterial>>,
) {
    #[allow(clippy::disallowed_methods)]
    let assets = LiveWindowAssets {
        quad: meshes.add(Rectangle::new(1.0, 1.0)),
        panel: materials.add(flat_material(Color::srgb(0.045, 0.05, 0.062))),
    };
    commands.insert_resource(assets);
}

fn window_geometry(frame_size: UVec2) -> FramedSurfaceGeometry {
    FramedSurfaceGeometry::from_pixel_size(frame_size, WINDOW_PIXEL_WORLD_SIZE)
}

/// Spawns a window whose capture has started, and asks it for `size`.
fn spawn_live_window(
    commands: &mut Commands,
    assets: &LiveWindowAssets,
    materials: &mut Assets<StandardMaterial>,
    started: placement::StartedWindow,
    stand: Stand,
    size: Option<UVec2>,
) {
    // Dark until the first frame arrives.
    #[allow(clippy::disallowed_methods)]
    let placeholder = Color::srgb(0.08, 0.085, 0.1);
    let material = materials.add(flat_material(placeholder));
    let geometry = window_geometry(started.frame_size);
    let root = commands.spawn_empty().id();
    let content = commands
        .spawn((
            Mesh3d(assets.quad.clone()),
            MeshMaterial3d(material.clone()),
            FramePart::Content,
            LiveWindowContent,
        ))
        .id();
    WindowFrame::attach(
        commands,
        root,
        &assets.quad,
        geometry,
        started.capture.resize_limits(),
        FrameContent::Client,
    );
    let mut window = LiveWindow {
        id: started.id,
        process_id: started.process_id,
        title: started.title,
        capture: started.capture,
        pacing: placement::STARTING_PACING,
        frame_size: started.frame_size,
        stand,
        asked: None,
        material,
        content,
    };
    if let Some(size) = size.filter(|&size| size != window.frame_size) {
        if let Err(error) = window.ask(size, false) {
            warn!("cannot resize {:?}: {error}", window.title);
        }
    }
    commands
        .entity(root)
        .insert((
            stand.pose(window.frame_size),
            Visibility::default(),
            Name::new(format!("live window {}", window.title)),
            window,
        ))
        .add_child(content);
}

/// Takes a window out of the world: forgets every reference to it and
/// despawns it, which ends its capture. Passthrough then puts the
/// application's window back where it was.
fn remove_window(
    window: Entity,
    client: Client,
    commands: &mut Commands,
    row: &mut LiveRow,
    keyboard: &mut keyboard::LiveWindowKeyboard,
) {
    row.remove(client);
    if keyboard.focused == Some(window) {
        keyboard.focused = None;
    }
    commands.entity(window).despawn();
}

/// Shows each window's newest frame and removes windows whose capture ended
/// (the window closed). A window closing is the application's doing, not an
/// arrangement step to undo.
fn show_live_window_frames(
    mut commands: Commands,
    mut images: ResMut<Assets<Image>>,
    mut materials: ResMut<Assets<StandardMaterial>>,
    proxy: Option<Res<bevy::winit::EventLoopProxyWrapper>>,
    mut windows: Query<(Entity, &mut LiveWindow, &mut WindowFrame, &mut Placeable)>,
    mut row: ResMut<LiveRow>,
    mut keyboard: ResMut<keyboard::LiveWindowKeyboard>,
    mut history: ResMut<crate::arrangement_history::ArrangementHistory>,
) {
    for (entity, mut window, mut chrome, mut placeable) in &mut windows {
        if window.is_added() {
            if let Some(proxy) = proxy.as_deref() {
                let proxy = Some((**proxy).clone());
                window
                    .capture
                    .on_frame(move || crate::frame_pacing::wake(&proxy));
            }
        }
        if let Some(end) = window.capture.ended() {
            commands.trigger(crate::frame_pacing::Draw);
            info!("live window {:?} ended: {end:?}", window.title);
            let client = window.client();
            remove_window(entity, client, &mut commands, &mut row, &mut keyboard);
            history.forget(client);
            continue;
        }
        let limits = window.capture.resize_limits();
        if limits != chrome.limits {
            chrome.limits = limits;
        }
        let Some(frame) = window.capture.take_frame() else {
            continue;
        };
        commands.trigger(crate::frame_pacing::Draw);
        let size = UVec2::new(frame.width, frame.height);
        if size != window.frame_size {
            chrome.geometry = window_geometry(size);
            *placeable = chrome.geometry.placeable();
        }
        window.take_size(size, frame.answers);
        // A fresh image per frame, as video frames do: the GPU copy of the
        // last one is dropped when this one is extracted.
        let image = images.add(Image::new(
            Extent3d {
                width: frame.width,
                height: frame.height,
                depth_or_array_layers: 1,
            },
            TextureDimension::D2,
            frame.pixels,
            TextureFormat::Rgba8UnormSrgb,
            RenderAssetUsages::RENDER_WORLD,
        ));
        if let Some(material) = materials.get_mut(&window.material) {
            material.base_color = Color::WHITE;
            material.base_color_texture = Some(image);
        }
    }
}

/// Every frame for a focused window (viewer keyboard or niri focus), 30 a
/// second for others in view, none for those out of view.
fn pace_live_windows(
    keyboard: Res<keyboard::LiveWindowKeyboard>,
    mut windows: Query<(Entity, &mut LiveWindow)>,
    visibility: Query<&ViewVisibility>,
    mut frame_bytes: ResMut<LiveWindowFrameBytes>,
) {
    let mut bytes = 0;
    for (entity, mut window) in &mut windows {
        let in_view = visibility
            .get(window.content)
            .is_ok_and(|visibility| visibility.get());
        let focused = keyboard.focused == Some(entity);
        #[cfg(target_os = "linux")]
        let focused = focused || window.capture.is_focused();
        let pacing = if focused {
            FramePacing::Native
        } else if in_view {
            FramePacing::frames_per_second(IN_VIEW_FRAMES_PER_SECOND)
        } else {
            FramePacing::Paused
        };
        if pacing != window.pacing {
            window.capture.set_pacing(pacing);
            window.pacing = pacing;
        }
        if pacing != FramePacing::Paused {
            bytes += window.frame_size.x as usize * window.frame_size.y as usize * 4;
        }
    }
    frame_bytes.0 = bytes;
}

/// Mark the window with the keyboard for a focus outline.
fn style_live_window_chrome(
    keyboard: Res<keyboard::LiveWindowKeyboard>,
    mut windows: Query<(Entity, &mut WindowFrame), With<LiveWindow>>,
) {
    for (entity, mut frame) in &mut windows {
        let focused = keyboard.focused == Some(entity);
        if frame.focused != focused {
            frame.focused = focused;
        }
    }
}

/// Tells the interface which window has the keyboard: keys stand down and a
/// hint names it.
fn publish_keyboard_focus(
    keyboard: Res<keyboard::LiveWindowKeyboard>,
    windows: Query<&LiveWindow>,
    mut focus: ResMut<WindowKeyboardFocus>,
) {
    let holder = keyboard
        .focused
        .and_then(|entity| windows.get(entity).ok())
        .map(|window| window.title.clone());
    if focus.holder != holder {
        match &holder {
            Some(title) => info!("keyboard to the window {title:?}"),
            None => info!("keyboard back to the viewer"),
        }
        focus.holder = holder;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scene_pointer::Region;

    #[test]
    fn the_bar_hangs_below_the_content_and_stays_within_its_bounds() {
        let geometry = window_geometry(UVec2::new(1920, 1080));
        assert!((geometry.content.y - BILLBOARD_WORLD_SIZE * 2.0).abs() < 1e-4);
        assert!(geometry.bar_drop > geometry.content.y * 0.5 + geometry.bar.y * 0.5);
        assert!(geometry.footprint.y > geometry.content.y);
    }

    #[test]
    fn a_window_is_grabbed_by_its_bar_and_bounded_by_bar_and_content() {
        let geometry = window_geometry(UVec2::new(1600, 900));
        let placeable = geometry.placeable();
        let surface = geometry.pointer_surface();
        let bar = surface.rect_of(Region::Handle).unwrap();
        assert_eq!(bar.size(), geometry.bar);
        assert_eq!(surface.region_at(Vec2::ZERO), Some(Region::Handle));
        assert_eq!(
            surface.region_at(geometry.content_center()),
            Some(Region::Content),
            "the content is the application's, not a handle"
        );
        assert!((placeable.bounds.height() - geometry.footprint.y).abs() < 1e-5);
        assert!((placeable.bounds.width() - geometry.content.x).abs() < 1e-5);
        assert!(placeable.bounds.contains(geometry.content_center()));
    }

    #[test]
    fn a_pose_by_the_middle_puts_the_whole_window_there() {
        let geometry = window_geometry(UVec2::new(1600, 900));
        let middle = Transform::from_xyz(1.0, 2.0, -30.0).with_rotation(Quat::from_rotation_y(0.4));
        let pose = geometry.pose_with_middle_at(middle);
        let center = geometry
            .placeable()
            .world_center(&GlobalTransform::from(pose));
        assert!(center.distance(middle.translation) < 1e-4);
        assert_eq!(pose.rotation, middle.rotation);
    }
}
