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
//! undocking only edit its member list.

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
pub(crate) use arrangement::{
    track_window_arrangement, WindowArrangement, WindowArrangementSnapshot,
};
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
        app.init_resource::<WindowPicker>()
            .init_resource::<WindowKeyboardFocus>()
            .init_resource::<placement::ListedWindows>()
            .init_resource::<placement::PendingSessionLaunches>()
            .init_resource::<input::LivePassthrough>()
            .init_resource::<keyboard::LiveWindowKeyboard>()
            .init_resource::<LiveWindowFrameBytes>()
            .init_resource::<menu::LiveWindowMenuTarget>()
            .init_resource::<WindowArrangement>()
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
                (
                    placement::list_and_place_picked_windows,
                    arrangement::restore_window_arrangement,
                    show_live_window_frames,
                    resize_live_windows,
                    input::route_live_window_right_clicks,
                    placement::follow_placeable_moves,
                    placement::layout_live_screens,
                    pace_live_windows,
                    style_live_window_chrome,
                    // Last, to see every change this frame made.
                    track_window_arrangement.before(crate::folders::record_arrangement_history),
                )
                    .chain()
                    // Reads the keyboard as actions, so after this frame's
                    // typing state is settled; follows what the selection
                    // moved this frame.
                    .after(update_typing_focus)
                    .after(handle_selection_and_drag),
            )
            .add_systems(
                Update,
                menu::live_window_menu_systems()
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
    /// Last request, in case the client answers after button-up. A rounded
    /// reply still anchors to the edge that initiated it.
    pending: Option<PendingResize>,
    material: Handle<StandardMaterial>,
    content: Entity,
}

#[derive(Clone, Copy)]
struct PendingResize {
    // None once history accepts the displayed size. A paused capture can
    // still deliver the requested frame much later.
    waiting_since: Option<std::time::Duration>,
    size: UVec2,
    // Undo supplies the final pose itself. Only a drag needs anchoring.
    edge: Option<IVec2>,
}

impl PendingResize {
    fn pose(self, current: UVec2, pose: Transform) -> Transform {
        self.edge.map_or(pose, |edge| {
            window_geometry(current).resized_pose(&window_geometry(self.size), edge, pose)
        })
    }
}

impl LiveWindow {
    pub(crate) fn title(&self) -> &str {
        &self.title
    }
}

/// The quad showing a window's frames.
#[derive(Component)]
struct LiveWindowContent;

/// A screen: a flat panel holding windows side by side, in `members` order.
#[derive(Component)]
pub(crate) struct LiveScreen {
    members: Vec<Entity>,
    panel: Entity,
    /// Hold this member in place during the next row layout.
    resize_anchor: Option<(Entity, FramedSurfaceGeometry, IVec2)>,
}

/// The screen's backdrop, sized by its layout.
#[derive(Component)]
pub(crate) struct LiveScreenPanel {
    screen: Entity,
}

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

/// Spawns a window whose capture has started, at `transform`
/// (the center of its bar).
fn spawn_live_window(
    commands: &mut Commands,
    assets: &LiveWindowAssets,
    materials: &mut Assets<StandardMaterial>,
    started: placement::StartedWindow,
    transform: Transform,
) -> Entity {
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
    commands
        .entity(root)
        .insert((
            transform,
            Visibility::default(),
            Name::new(format!("live window {}", started.title)),
            LiveWindow {
                id: started.id,
                process_id: started.process_id,
                title: started.title,
                capture: started.capture,
                pacing: placement::STARTING_PACING,
                frame_size: started.frame_size,
                pending: None,
                material,
                content,
            },
        ))
        .add_child(content);
    root
}

/// Takes a window out of the world: forgets every reference to it and
/// despawns it, which ends its capture. Passthrough then puts the
/// application's window back where it was.
fn remove_window(
    window: Entity,
    commands: &mut Commands,
    screens: &mut Query<&mut LiveScreen>,
    keyboard: &mut keyboard::LiveWindowKeyboard,
) {
    for mut screen in screens.iter_mut() {
        screen.members.retain(|member| *member != window);
    }
    if keyboard.focused == Some(window) {
        keyboard.focused = None;
    }
    commands.entity(window).despawn();
}

fn resize_live_windows(
    clock: Res<Time<Real>>,
    mut requests: MessageReader<crate::window_frame::FrameResize>,
    mut windows: Query<(&mut LiveWindow, &mut WindowFrame)>,
) {
    for request in requests.read() {
        let Ok((mut window, mut frame)) = windows.get_mut(request.root) else {
            continue;
        };
        frame.resizing = request.dragging;
        match window
            .capture
            .request_resize(request.size.to_array(), request.dragging)
        {
            Ok(size) => {
                window.pending = Some(PendingResize {
                    waiting_since: Some(clock.elapsed()),
                    size: UVec2::from_array(size),
                    edge: Some(request.edge),
                })
            }
            Err(error) => {
                frame.resizing = false;
                frame.limits = None;
                warn!("cannot resize {:?}: {error}", window.title);
            }
        }
    }
}

/// Shows each window's newest frame and removes windows whose capture ended
/// (the window closed). A window closing is the application's doing, not an
/// arrangement step to undo.
fn show_live_window_frames(
    mut moves: MessageReader<crate::manual_spacing::PlaceableMoved>,
    clock: Res<Time<Real>>,
    mut commands: Commands,
    mut images: ResMut<Assets<Image>>,
    mut materials: ResMut<Assets<StandardMaterial>>,
    proxy: Option<Res<bevy::winit::EventLoopProxyWrapper>>,
    mut windows: Query<(
        Entity,
        &mut LiveWindow,
        &mut WindowFrame,
        &mut Placeable,
        &mut Transform,
    )>,
    mut screens: Query<&mut LiveScreen>,
    mut keyboard: ResMut<keyboard::LiveWindowKeyboard>,
    mut arrangement: ResMut<WindowArrangement>,
) {
    for event in moves.read() {
        if let crate::manual_spacing::PlaceableMoved::Lifted(entity) = *event {
            if let Ok((_, mut window, ..)) = windows.get_mut(entity) {
                window.pending = None;
            }
        }
    }
    for (entity, mut window, mut chrome, mut placeable, mut pose) in &mut windows {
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
            remove_window(entity, &mut commands, &mut screens, &mut keyboard);
            arrangement.adopt_window(window.id);
            continue;
        }
        let limits = window.capture.resize_limits();
        if limits != chrome.limits {
            chrome.limits = limits;
        }
        let frame = window.capture.take_frame();
        let size = frame
            .as_ref()
            .map_or(window.frame_size, |f| UVec2::new(f.width, f.height));
        let changed = size != window.frame_size;
        // A client may snap to cells or ignore a request completely. Settle
        // on the last image even when the client has stopped painting.
        let edge = window.pending.and_then(|pending| pending.edge);
        if let Some(pending) = &mut window.pending {
            let answered = frame.as_ref().is_some_and(|f| {
                size == pending.size || f.configured_size == Some(pending.size.to_array())
            });
            if !chrome.resizing && answered {
                window.pending = None;
                arrangement.adopt_window(window.id);
            } else if let Some(since) = pending.waiting_since {
                if changed {
                    pending.waiting_since = Some(clock.elapsed());
                } else if !chrome.resizing
                    && clock.elapsed() - since >= std::time::Duration::from_millis(500)
                {
                    pending.waiting_since = None;
                    arrangement.adopt_window(window.id);
                }
            }
        }
        let Some(frame) = frame else {
            continue;
        };
        commands.trigger(crate::frame_pacing::Draw);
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
        if changed {
            let next = window_geometry(size);
            if let Some(edge) = edge {
                *pose = chrome.geometry.resized_pose(&next, edge, *pose);
                for mut screen in &mut screens {
                    if screen.members.contains(&entity) {
                        screen.resize_anchor = Some((entity, chrome.geometry, edge));
                    }
                }
            }
            if !chrome.resizing {
                arrangement.adopt_window(window.id);
            }
            window.frame_size = size;
            chrome.geometry = next;
            *placeable = chrome.geometry.placeable();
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
    fn a_late_restore_reply_keeps_the_pose_supplied_by_undo() {
        let before = UVec2::new(700, 540);
        let after = UVec2::new(900, 620);
        let pose = Transform::from_xyz(1.0, 2.0, 3.0);
        let restore = PendingResize {
            size: before,
            waiting_since: Some(default()),
            edge: None,
        };
        assert_eq!(restore.pose(after, pose), pose);
        let drag = PendingResize {
            size: before,
            waiting_since: Some(default()),
            edge: Some(IVec2::X),
        };
        assert_ne!(drag.pose(after, pose), pose);
    }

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
