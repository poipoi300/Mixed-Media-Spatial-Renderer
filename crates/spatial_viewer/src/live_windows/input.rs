//! The pointer over windows. On a window's content it is the application's,
//! for real: the viewer lets the pointer through to the application's own
//! window, which passthrough keeps lined up behind the view, so hover, the
//! wheel, drags and clicks are the system's own. On a window's bar the
//! pointer is the viewer's: the bar is the window's handle for the selection
//! tools, and a right-click on it opens the window's menu.
//!
//! The right button stays the viewer's over content too: passthrough keeps
//! it from the application and reports it, and it reaches the viewer's own
//! input as if pressed on the view. Dragged, it looks around; a plain
//! right-click is passed on to the application as a real click.
//!
//! While the user looks around, the viewer holds the input even when an
//! application has the keyboard: passthrough keeps the pointer still and
//! reports the keys, which reach the viewer's input the same way, and a
//! click on the window under the crosshair still reaches that window.

use bevy::ecs::system::SystemParam;
use std::collections::HashMap;

use bevy::input::keyboard::{Key, KeyboardFocusLost, KeyboardInput, NativeKey};
use bevy::input::mouse::MouseButtonInput;
use bevy::input::ButtonState;
use bevy::prelude::*;
use bevy::window::{CursorOptions, PrimaryWindow, RawHandleWrapper};
use desktop_windows::{
    FrameProjection, Passthrough, PassthroughAim, PassthroughEvent, PointerButton, ScanCode,
    WindowId,
};
use spatial_viewer_ui::{
    Action, ContextMenu, ControlInput, PauseMenuState, RenderResolutionSettings, UiInputCapture,
    ViewerNotices,
};

use super::menu::{window_menu_model, LiveWindowMenuCommand, LiveWindowMenuTarget};
use super::scan_codes::key_code;
use super::{LiveScreen, LiveWindow, LiveWindowBar, LiveWindowContent};
use crate::billboard_menu::WorldRightClick;
use crate::image_loading::MediaBillboard;
use crate::manual_spacing::{nearest_billboard_hit, SelectionState};
use crate::video_controls::ray_rect_hit;
use crate::{cursor_to_render_target_position, ExplorerScene, FlyCamera};

/// Every part quad is a unit square scaled to size.
const UNIT_HALF_EXTENTS: Vec2 = Vec2::splat(0.5);
/// The buttons that stay the viewer's over a window's content.
const VIEWER_BUTTONS: [PointerButton; 1] = [PointerButton::Secondary];

#[derive(Clone, Copy, Debug, PartialEq)]
enum WindowPart {
    Content,
    Bar,
}

#[derive(Clone, Copy, Debug)]
struct WindowHit {
    window: Entity,
    part: WindowPart,
    distance: f32,
}

#[derive(Resource, Default)]
pub(crate) struct LiveWindowPointer {
    /// The window part under the pointer this frame, unless the interface
    /// or a nearer picture has it.
    hovered: Option<WindowHit>,
}

impl LiveWindowPointer {
    pub(super) fn forget(&mut self, window: Entity) {
        if self.hovered.is_some_and(|hit| hit.window == window) {
            self.hovered = None;
        }
    }

    /// The window's bar is under the pointer.
    pub(super) fn bar_hovered(&self, window: Entity) -> bool {
        self.hovered
            .is_some_and(|hit| hit.window == window && hit.part == WindowPart::Bar)
    }

    fn content_hovered(&self) -> Option<Entity> {
        self.hovered
            .filter(|hit| hit.part == WindowPart::Content)
            .map(|hit| hit.window)
    }
}

/// Passthrough for the view's window, once it could start.
#[derive(Resource, Default)]
pub(crate) struct LivePassthrough {
    session: Option<Passthrough>,
    start_failed: bool,
    /// The window the pointer is passed through to.
    aimed: Option<Entity>,
    /// The guest windows passthrough was last told about.
    guests: Vec<WindowId>,
    /// The viewer holds the input: the user looks around.
    host_holds_input: bool,
}

impl LivePassthrough {
    pub(super) fn session(&self) -> Option<&Passthrough> {
        self.session.as_ref()
    }

    pub(super) fn host_holds_input(&self) -> bool {
        self.host_holds_input
    }
}

/// The pointer over the view this frame, in logical window coordinates,
/// also while the view lets it through and its window has none.
#[derive(Resource, Default)]
pub(crate) struct ViewPointer(pub(crate) Option<Vec2>);

/// Starts passthrough once the view's window exists. Without it, windows are
/// still shown, but take no input.
pub(super) fn start_passthrough(
    mut passthrough: ResMut<LivePassthrough>,
    host: Query<&RawHandleWrapper, With<PrimaryWindow>>,
    mut notices: ResMut<ViewerNotices>,
) {
    if passthrough.session.is_some() || passthrough.start_failed {
        return;
    }
    let Ok(host) = host.single() else {
        return;
    };
    match Passthrough::start(host.get_window_handle()) {
        Ok(session) => {
            session.set_reserved_buttons(&VIEWER_BUTTONS);
            passthrough.session = Some(session);
        }
        Err(error) => {
            warn!("windows in the world take no input: {error}");
            notices.post(format!("Windows in the world can't take input: {error}"));
            passthrough.start_failed = true;
        }
    }
}

#[derive(SystemParam)]
pub(super) struct PointerRay<'w, 's> {
    render_resolution: Res<'w, RenderResolutionSettings>,
    passthrough: Res<'w, LivePassthrough>,
    window: Query<'w, 's, (&'static Window, &'static CursorOptions), With<PrimaryWindow>>,
    camera: Query<
        'w,
        's,
        (
            &'static Camera,
            &'static GlobalTransform,
            &'static Transform,
        ),
        With<FlyCamera>,
    >,
}

impl PointerRay<'_, '_> {
    /// The pointer over the view, in logical window coordinates. While the
    /// view lets the pointer through, its window gets no pointer events, so
    /// the system's pointer is read instead.
    fn cursor(&self) -> Option<Vec2> {
        let (window, cursor_options) = self.window.single().ok()?;
        if cursor_options.hit_test {
            return window.cursor_position();
        }
        let [x, y] = self.passthrough.session()?.pointer_on_host()?;
        let cursor = Vec2::new(x as f32, y as f32) / window.scale_factor();
        Rect::from_corners(Vec2::ZERO, window.size())
            .contains(cursor)
            .then_some(cursor)
    }

    /// While the view lets the pointer through: the pointer in physical
    /// pixels of the view's window, as the interface lays itself out.
    fn passed_through_physical_cursor(&self) -> Option<Vec2> {
        let (window, cursor_options) = self.window.single().ok()?;
        if cursor_options.hit_test {
            return None;
        }
        Some(self.cursor()? * window.scale_factor())
    }

    fn ray_through(&self, camera_pose: &GlobalTransform) -> Option<(Vec3, Vec3)> {
        let (window, _) = self.window.single().ok()?;
        let (camera, _, _) = self.camera.single().ok()?;
        let render_position = cursor_to_render_target_position(
            window,
            self.cursor()?,
            self.render_resolution
                .target_size(window.resolution.physical_size()),
        )?;
        let ray = camera
            .viewport_to_world(camera_pose, render_position)
            .ok()?;
        Some((ray.origin, *ray.direction))
    }

    /// The cursor ray through the camera pose the world was last drawn
    /// from, the space hit tests share with every part's global transform.
    fn drawn(&self) -> Option<(Vec3, Vec3)> {
        let (_, pose, _) = self.camera.single().ok()?;
        self.ray_through(pose)
    }

    /// The cursor ray through the camera's pose this frame, for moving
    /// things with the pointer without trailing a moving view.
    pub(super) fn current(&self) -> Option<(Vec3, Vec3)> {
        let (_, _, transform) = self.camera.single().ok()?;
        self.ray_through(&GlobalTransform::from(*transform))
    }
}

type PartQuery<'w, 's> = Query<
    'w,
    's,
    (
        &'static GlobalTransform,
        &'static InheritedVisibility,
        Option<&'static LiveWindowContent>,
        Option<&'static LiveWindowBar>,
    ),
    Or<(With<LiveWindowContent>, With<LiveWindowBar>)>,
>;

type InterfaceNodes<'w, 's> = Query<
    'w,
    's,
    (
        &'static ComputedNode,
        &'static GlobalTransform,
        &'static InheritedVisibility,
    ),
    With<Interaction>,
>;

/// Finds the window part under the pointer, before anything in the world
/// reads this frame's clicks. Content claims the pointer for its
/// application; a bar leaves presses to the selection and only keeps its
/// right-clicks from the picture menu.
#[allow(clippy::too_many_arguments)]
pub(super) fn track_live_window_pointer(
    pause_menu: Res<PauseMenuState>,
    scene: Res<ExplorerScene>,
    ray: PointerRay,
    parts: PartQuery,
    billboards: Query<(&MediaBillboard, &GlobalTransform, &Visibility)>,
    interface: InterfaceNodes,
    mut pointer: ResMut<LiveWindowPointer>,
    mut view_pointer: ResMut<ViewPointer>,
    mut capture: ResMut<UiInputCapture>,
) {
    view_pointer.0 = ray.cursor();
    // The interface finds what is under the pointer from the window's
    // pointer events, which stop while the view lets the pointer through.
    if !capture.pointer_over_ui {
        if let Some(cursor) = ray.passed_through_physical_cursor() {
            capture.pointer_over_ui = interface.iter().any(|(node, transform, visible)| {
                visible.get()
                    && Rect::from_center_size(transform.translation().truncate(), node.size())
                        .contains(cursor)
            });
        }
    }
    pointer.hovered = None;
    if !pause_menu.paused && !capture.pointer_over_ui {
        if let Some((origin, direction)) = ray.drawn() {
            let nearest_window = parts
                .iter()
                .filter(|(_, visibility, _, _)| visibility.get())
                .filter_map(|(transform, _, content, bar)| {
                    let (distance, _) =
                        ray_rect_hit(origin, direction, transform, UNIT_HALF_EXTENTS)?;
                    let (window, part) = match (content, bar) {
                        (Some(content), _) => (content.window, WindowPart::Content),
                        (None, Some(bar)) => (bar.window, WindowPart::Bar),
                        (None, None) => return None,
                    };
                    Some(WindowHit {
                        window,
                        part,
                        distance,
                    })
                })
                .min_by(|left, right| left.distance.total_cmp(&right.distance));
            // A picture in front of the window keeps the pointer.
            let nearest_picture =
                nearest_billboard_hit(origin, direction, scene.billboard_world_size, &billboards);
            pointer.hovered = nearest_window.filter(|hit| {
                nearest_picture.is_none_or(|picture| hit.distance < picture.distance)
            });
        }
    }
    let window_holds_pointer = ray
        .passthrough
        .session()
        .is_some_and(Passthrough::window_holds_pointer);
    capture.pointer_over_live_window = window_holds_pointer || pointer.content_hovered().is_some();
    capture.pointer_over_live_window_bar = pointer
        .hovered
        .is_some_and(|hit| hit.part == WindowPart::Bar);
}

/// Passes a plain right-click on content on to the application, and opens a
/// bar's menu on a right-click there.
#[allow(clippy::too_many_arguments)]
pub(super) fn route_live_window_right_clicks(
    pause_menu: Res<PauseMenuState>,
    capture: Res<UiInputCapture>,
    ray: PointerRay,
    mut right_clicks: MessageReader<WorldRightClick>,
    pointer: Res<LiveWindowPointer>,
    windows: Query<&LiveWindow>,
    screens: Query<&LiveScreen>,
    mut menu: ResMut<ContextMenu<LiveWindowMenuCommand>>,
    mut menu_target: ResMut<LiveWindowMenuTarget>,
) {
    if pause_menu.paused || capture.menu_open || capture.context_menu_open {
        // Those presses belong to the menu.
        right_clicks.clear();
        return;
    }
    for _ in right_clicks.read() {
        let Some(hit) = pointer.hovered else {
            continue;
        };
        match hit.part {
            WindowPart::Content => {
                if let Some(session) = ray.passthrough.session() {
                    session.click(PointerButton::Secondary);
                }
            }
            WindowPart::Bar => {
                let (Ok(live), Some(cursor)) = (windows.get(hit.window), ray.cursor()) else {
                    continue;
                };
                let docked = screens
                    .iter()
                    .any(|screen| screen.members.contains(&hit.window));
                menu_target.0 = Some(hit.window);
                menu.open(cursor, window_menu_model(&live.title, docked));
            }
        }
    }
}

/// Delivers what passthrough reported, before the viewer reads its input:
/// the viewer's own buttons pressed over a window, and keys while it holds
/// the input, become input of the view's window. A press into a window
/// leaves arranging, as a click on empty world does: it clears the
/// selection. A release key gives the keyboard back.
///
/// Bevy releases every key it holds on a frame the view loses the keyboard
/// (which happens as a click mid-look reaches a window), after reading that
/// frame's key events. So on such a frame the reported keys wait, and the
/// next frame presses again every reported key still held.
pub(super) fn deliver_passthrough_input(
    passthrough: Res<LivePassthrough>,
    host: Query<Entity, With<PrimaryWindow>>,
    mut selection: ResMut<SelectionState>,
    mut buttons: MessageWriter<MouseButtonInput>,
    mut keys: MessageWriter<KeyboardInput>,
    mut focus_lost: MessageReader<KeyboardFocusLost>,
    mut reported: Local<ReportedKeys>,
) {
    let Some(session) = passthrough.session() else {
        return;
    };
    let Ok(window) = host.single() else {
        return;
    };
    let state = |pressed: bool| {
        if pressed {
            ButtonState::Pressed
        } else {
            ButtonState::Released
        }
    };
    let key_event = |key_code: KeyCode, key: ScanCode, pressed: bool| KeyboardInput {
        key_code,
        // The character a key types depends on the application's keyboard
        // layout, which the viewer cannot read; its controls go by key code.
        logical_key: Key::Unidentified(NativeKey::Windows(key.0 as u16)),
        state: state(pressed),
        text: None,
        repeat: false,
        window,
    };
    let reported = &mut *reported;
    let mut key_events = Vec::new();
    if std::mem::take(&mut reported.press_held_again) {
        key_events.extend(
            reported
                .held
                .iter()
                .map(|(&key_code, &key)| key_event(key_code, key, true)),
        );
    }
    key_events.append(&mut reported.waiting);
    for event in session.take_events() {
        match event {
            PassthroughEvent::WindowPressed(_) => {
                selection.clear();
            }
            PassthroughEvent::ReleaseKeyPressed => session.take_foreground(),
            PassthroughEvent::HostButton { button, pressed } => {
                buttons.write(MouseButtonInput {
                    button: mouse_button(button),
                    state: state(pressed),
                    window,
                });
            }
            PassthroughEvent::Key { key, pressed } => {
                let Some(key_code) = key_code(key) else {
                    continue;
                };
                if pressed {
                    reported.held.insert(key_code, key);
                } else {
                    reported.held.remove(&key_code);
                }
                key_events.push(key_event(key_code, key, pressed));
            }
        }
    }
    if focus_lost.read().count() > 0 {
        reported.waiting = key_events;
        reported.press_held_again = true;
    } else {
        keys.write_batch(key_events);
    }
}

/// The keys passthrough reported, for [`deliver_passthrough_input`].
#[derive(Default)]
pub(super) struct ReportedKeys {
    /// Reported pressed and not yet released, by key code.
    held: HashMap<KeyCode, ScanCode>,
    /// Key events kept back from a frame on which the view lost the
    /// keyboard.
    waiting: Vec<KeyboardInput>,
    /// Bevy released every key last frame: press the held ones again.
    press_held_again: bool,
}

fn mouse_button(button: PointerButton) -> MouseButton {
    match button {
        PointerButton::Primary => MouseButton::Left,
        PointerButton::Secondary => MouseButton::Right,
        PointerButton::Middle => MouseButton::Middle,
        PointerButton::Back => MouseButton::Back,
        PointerButton::Forward => MouseButton::Forward,
    }
}

type AimWindows<'w, 's> = Query<'w, 's, (Entity, &'static LiveWindow)>;

/// Decides where the pointer goes for the frame about to be drawn: through
/// to the window whose content it is over, or to the view. Runs once
/// everything has moved, so the window is lined up with what is drawn.
///
/// The pointer goes through only while passthrough keeps the view in front
/// of every other window (the viewer or one of its windows has the
/// keyboard), and no press of the viewer's own is under way. It stays with a window while buttons pressed on it are
/// held, wherever the pointer goes. While the user looks around, the window
/// under the crosshair is aimed at without letting the pointer through, so a
/// click on it is held for it, and goes through once the view lets it.
#[allow(clippy::too_many_arguments)]
pub(super) fn aim_live_window_pointer(
    mut passthrough: ResMut<LivePassthrough>,
    input: ControlInput,
    pointer: Res<LiveWindowPointer>,
    pause_menu: Res<PauseMenuState>,
    capture: Res<UiInputCapture>,
    selection: Res<SelectionState>,
    buttons: Res<ButtonInput<MouseButton>>,
    windows: AimWindows,
    contents: Query<&GlobalTransform, With<LiveWindowContent>>,
    camera: Query<(&Camera, &GlobalTransform), With<FlyCamera>>,
    mut host: Query<(&Window, &mut CursorOptions), With<PrimaryWindow>>,
) {
    let Ok((host, mut cursor_options)) = host.single_mut() else {
        return;
    };
    let passthrough = &mut *passthrough;
    let Some(session) = passthrough.session.as_ref() else {
        return;
    };
    let guests: Vec<WindowId> = windows.iter().map(|(_, window)| window.id).collect();
    if guests != passthrough.guests {
        session.set_guest_windows(&guests);
        passthrough.guests = guests;
    }
    // Passthrough keeps the view in front, with the window last aimed at
    // right below it, while the viewer or one of its windows has the
    // keyboard.
    let in_front = session.in_front();
    let menus_open = pause_menu.paused || capture.menu_open || capture.context_menu_open;
    let looking = input.pressed(Action::Look) && !menus_open;
    if looking != passthrough.host_holds_input {
        session.set_host_holds_input(looking);
        passthrough.host_holds_input = looking;
    }
    let kept = passthrough.aimed.filter(|_| session.window_holds_pointer());
    let free = in_front
        && !session.holding_back()
        && buttons.get_pressed().next().is_none()
        && !menus_open
        && !selection.pressing();
    let pointed_at = (free || (looking && in_front))
        .then(|| pointer.content_hovered())
        .flatten();
    let target = kept.or(pointed_at);
    let through = kept.is_some() || (free && pointed_at.is_some());
    let aim = target.and_then(|entity| {
        let (_, window) = windows.get(entity).ok()?;
        let content = contents.get(window.content).ok()?;
        let (camera, camera_pose) = camera.single().ok()?;
        Some(PassthroughAim {
            window: window.id,
            projection: frame_projection(
                camera.clip_from_view(),
                camera_pose,
                content,
                host.resolution.physical_size(),
            ),
        })
    });
    passthrough.aimed = aim.as_ref().and(target);
    let hit_test = !(through && aim.is_some());
    session.aim(aim);
    if cursor_options.hit_test != hit_test {
        cursor_options.hit_test = hit_test;
    }
}

/// How a window's content quad is drawn on the view's window: from a frame
/// point (`0..1` from the top left) to physical pixels of the view.
fn frame_projection(
    clip_from_view: Mat4,
    camera_pose: &GlobalTransform,
    content: &GlobalTransform,
    view_size: UVec2,
) -> FrameProjection {
    let clip_from_local = clip_from_view * camera_pose.to_matrix().inverse() * content.to_matrix();
    // The quad is a unit square on its origin, y up; the frame runs from its
    // top left corner, y down.
    let across = clip_from_local * Vec4::new(1.0, 0.0, 0.0, 0.0);
    let down = clip_from_local * Vec4::new(0.0, -1.0, 0.0, 0.0);
    let top_left = clip_from_local * Vec4::new(-0.5, 0.5, 0.0, 1.0);
    let half_width = f64::from(view_size.x) * 0.5;
    let half_height = f64::from(view_size.y) * 0.5;
    // Clip space to pixels, homogeneously: x right and y down from the top
    // left, with the depth `w` kept as the third coordinate.
    let pixels = |clip: Vec4| {
        let (x, y, w) = (f64::from(clip.x), f64::from(clip.y), f64::from(clip.w));
        [half_width * (x + w), half_height * (w - y), w]
    };
    let columns = [pixels(across), pixels(down), pixels(top_left)];
    FrameProjection {
        host_from_frame: std::array::from_fn(|row| {
            std::array::from_fn(|column| columns[column][row])
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn project(projection: &FrameProjection, frame: [f64; 2]) -> [f64; 2] {
        let m = projection.host_from_frame;
        let [x, y, w] = m.map(|row| row[0] * frame[0] + row[1] * frame[1] + row[2]);
        [x / w, y / w]
    }

    #[test]
    fn a_window_straight_ahead_is_drawn_around_the_view_center() {
        let clip_from_view = Mat4::perspective_infinite_reverse_rh(1.0, 1.6, 0.1);
        let camera_pose = GlobalTransform::IDENTITY;
        // 4 by 3 world units, 10 ahead.
        let content = GlobalTransform::from(
            Transform::from_xyz(0.0, 0.0, -10.0).with_scale(Vec3::new(4.0, 3.0, 1.0)),
        );
        let projection = frame_projection(
            clip_from_view,
            &camera_pose,
            &content,
            UVec2::new(1600, 1000),
        );
        let center = project(&projection, [0.5, 0.5]);
        assert!((center[0] - 800.0).abs() < 1e-3 && (center[1] - 500.0).abs() < 1e-3);
        let top_left = project(&projection, [0.0, 0.0]);
        assert!(top_left[0] < 800.0 && top_left[1] < 500.0, "{top_left:?}");
        // And back: the pixel under a frame point maps to that point.
        let point = projection
            .frame_point_at(project(&projection, [0.2, 0.7]))
            .unwrap();
        assert!((point[0] - 0.2).abs() < 1e-6 && (point[1] - 0.7).abs() < 1e-6);
    }

    #[test]
    fn a_window_behind_the_camera_is_not_under_the_pointer() {
        let clip_from_view = Mat4::perspective_infinite_reverse_rh(1.0, 1.6, 0.1);
        let content = GlobalTransform::from(Transform::from_xyz(0.0, 0.0, 10.0));
        let projection = frame_projection(
            clip_from_view,
            &GlobalTransform::IDENTITY,
            &content,
            UVec2::new(1600, 1000),
        );
        assert_eq!(projection.frame_point_at([800.0, 500.0]), None);
    }
}
