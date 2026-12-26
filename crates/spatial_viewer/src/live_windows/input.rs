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

use std::collections::HashMap;

use bevy::ecs::message::MessageCursor;
use bevy::input::keyboard::{Key, KeyboardInput, NativeKey};
use bevy::input::mouse::{MouseButtonInput, MouseMotion, MouseScrollUnit};
use bevy::input::ButtonState;
use bevy::prelude::*;
use bevy::window::{CursorOptions, PrimaryWindow, RawHandleWrapper, WindowEvent};
use desktop_windows::{
    Foreground, FrameProjection, Passthrough, PassthroughAim, PassthroughEvent, PointerButton,
    ScanCode, WindowId,
};
use spatial_viewer_ui::{
    ContextMenu, InputFrames, InterfaceScale, PauseMenuState, TextEntry, UiInputCapture,
    ViewerNotices,
};

use super::menu::{window_menu_model, LiveWindowMenuCommand, LiveWindowMenuTarget};
use super::scan_codes::{key_code, scan_code};
use super::{LiveRow, LiveWindow, LiveWindowContent};
use crate::manual_spacing::SelectionState;
use crate::scene_pointer::{
    PointerHit, PointerOffers, PointerOwner, PointerTarget, Region, RightDragCursorState,
    ScenePointer,
};
use crate::FlyCamera;

/// The buttons that stay the viewer's over a window's content.
const VIEWER_BUTTONS: [PointerButton; 1] = [PointerButton::Secondary];

/// The window whose content has the pointer, and whether it takes input.
/// View-only content takes none but still hides the world behind it.
fn window_content(pointer: &ScenePointer, windows: &Query<&LiveWindow>) -> Option<(Entity, bool)> {
    let hit = pointer
        .target()
        .filter(|hit| hit.region == Region::Content)?;
    let PointerTarget::Surface(entity) = hit.target else {
        return None;
    };
    let window = windows.get(entity).ok()?;
    Some((entity, Passthrough::check_target(window.id).is_ok()))
}

/// The window whose content has the pointer and takes input.
fn interactive_content(pointer: &ScenePointer, windows: &Query<&LiveWindow>) -> Option<Entity> {
    window_content(pointer, windows).and_then(|(window, takes_input)| takes_input.then_some(window))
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
    pub(crate) fn session(&self) -> Option<&Passthrough> {
        self.session.as_ref()
    }

    pub(super) fn host_holds_input(&self) -> bool {
        self.host_holds_input
    }
}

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

/// Gives the pointer to the window that holds it by a press on its content,
/// which the view may not have seen.
pub(super) fn claim_held_pointer(
    passthrough: Res<LivePassthrough>,
    mut offers: ResMut<PointerOffers>,
) {
    let (Some(session), Some(window)) = (passthrough.session(), passthrough.aimed) else {
        return;
    };
    if session.window_holds_pointer() {
        offers.claim(PointerHit {
            target: PointerTarget::Surface(window),
            region: Region::Content,
            distance: 0.0,
            point: Vec3::ZERO,
            local: Vec2::ZERO,
        });
    }
}

/// Tells passthrough where the pointer is, and the interface whether a
/// window has it.
pub(super) fn follow_scene_pointer(
    passthrough: Res<LivePassthrough>,
    right_drag: Res<RightDragCursorState>,
    host: Query<(&Window, &CursorOptions), With<PrimaryWindow>>,
    interface_scale: Res<InterfaceScale>,
    pointer: Res<ScenePointer>,
    windows: Query<&LiveWindow>,
    mut capture: ResMut<UiInputCapture>,
) {
    let mut window_holds_pointer = false;
    if let (Some(session), Ok((window, cursor_options))) = (passthrough.session(), host.single()) {
        window_holds_pointer = session.window_holds_pointer();
        if !window_holds_pointer && interactive_content(&pointer, &windows).is_none() {
            // An embedded aim from the last frame must not receive this
            // frame's pointer events once the pointer leaves interactive
            // content (onto Discover, a bar, a gizmo arrow, or a view-only window).
            let _ = session.aim(None);
        }
        let size = window.resolution.physical_size();
        let physical_pos = if right_drag.look_dragging() {
            Some([f64::from(size.x) * 0.5, f64::from(size.y) * 0.5])
        } else {
            cursor_options
                .hit_test
                .then(|| window.physical_cursor_position())
                .flatten()
                .map(|p| [f64::from(p.x), f64::from(p.y)])
        };
        session.set_host_hit_test(cursor_options.hit_test);
        session.notify_host_pointer(
            physical_pos,
            [size.x, size.y],
            f64::from(interface_scale.desktop()),
        );
    }
    let over_window = window_holds_pointer || window_content(&pointer, &windows).is_some();
    if capture.pointer_over_live_window != over_window {
        capture.pointer_over_live_window = over_window;
    }
}

/// Passes a plain right-click on content on to the application, and opens a
/// bar's menu on a right-click there.
pub(super) fn route_live_window_right_clicks(
    passthrough: Res<LivePassthrough>,
    pointer: Res<ScenePointer>,
    windows: Query<&LiveWindow>,
    row: Res<LiveRow>,
    mut menu: ResMut<ContextMenu<LiveWindowMenuCommand>>,
    mut menu_target: ResMut<LiveWindowMenuTarget>,
) {
    let Some(hit) = pointer.right_clicked().and_then(PointerOwner::target) else {
        return;
    };
    let PointerTarget::Surface(window) = hit.target else {
        return;
    };
    let Ok(live) = windows.get(window) else {
        return;
    };
    match hit.region {
        Region::Content => {
            let session = passthrough.session();
            if let Some(session) = session.filter(|_| Passthrough::check_target(live.id).is_ok()) {
                session.click(PointerButton::Secondary);
            }
        }
        _ => {
            let Some(cursor) = pointer.cursor() else {
                return;
            };
            let docked = row.order.contains(&live.client());
            menu_target.0 = Some(window);
            menu.open(cursor, window_menu_model(&live.title, docked));
        }
    }
}

/// Delivers what passthrough reported, before the viewer reads its input:
/// the viewer's own buttons pressed over a window, and keys while it holds
/// the input, become input of the view's window. A press into a window
/// leaves arranging, as a click on empty world does: it clears the
/// selection. A release key gives the keyboard back.
///
/// Bevy releases every key it holds when the view loses the keyboard (which
/// happens as a click mid-look reaches a window), so those reported and still
/// held are pressed again after that.
pub(super) fn deliver_passthrough_input(
    passthrough: Res<LivePassthrough>,
    host: Query<Entity, With<PrimaryWindow>>,
    mut selection: ResMut<SelectionState>,
    mut stream: ResMut<Messages<WindowEvent>>,
    mut seen: Local<MessageCursor<WindowEvent>>,
    mut notices: ResMut<ViewerNotices>,
    mut held: Local<HashMap<KeyCode, ScanCode>>,
) {
    let lost_keyboard = seen
        .read(&stream)
        .any(|event| matches!(event, WindowEvent::KeyboardFocusLost(_)));
    let Some(session) = passthrough.session() else {
        return;
    };
    if let Some(notice) = session.take_outer_input_notice() {
        notices.post(notice);
    }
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
    let key_event = |key_code: KeyCode, key: ScanCode, pressed: bool| {
        #[cfg(target_os = "linux")]
        let logical_key = Key::Unidentified(NativeKey::Xkb(key.0 + 8));
        #[cfg(not(target_os = "linux"))]
        let logical_key = Key::Unidentified(NativeKey::Windows(key.0 as u16));
        WindowEvent::from(KeyboardInput {
            key_code,
            // The character a key types depends on the application's keyboard
            // layout, which the viewer cannot read; its controls go by key code.
            logical_key,
            state: state(pressed),
            text: None,
            repeat: false,
            window,
        })
    };
    if lost_keyboard {
        stream.write_batch(held.iter().map(|(&code, &key)| key_event(code, key, true)));
    }
    for event in session.take_events() {
        match event {
            PassthroughEvent::WindowPressed(_) => {
                selection.clear();
            }
            PassthroughEvent::ReleaseKeyPressed => session.take_foreground(),
            PassthroughEvent::HostButton { button, pressed } => {
                stream.write(WindowEvent::from(MouseButtonInput {
                    button: mouse_button(button),
                    state: state(pressed),
                    window,
                }));
            }
            PassthroughEvent::Key { key, pressed } => {
                let Some(key_code) = key_code(key) else {
                    continue;
                };
                if pressed {
                    held.insert(key_code, key);
                } else {
                    held.remove(&key_code);
                }
                stream.write(key_event(key_code, key, pressed));
            }
            PassthroughEvent::PointerMotion { dx, dy } => {
                stream.write(WindowEvent::from(MouseMotion {
                    delta: Vec2::new(dx, dy),
                }));
            }
        }
    }
}

/// Gives the input to the viewer from the press of the button that looks
/// around to its release, before anyone reads this frame's keys.
pub(super) fn hold_input_while_looking(
    mut passthrough: ResMut<LivePassthrough>,
    right_drag: Res<RightDragCursorState>,
) {
    let looking = right_drag.is_held();
    if looking == passthrough.host_holds_input {
        return;
    }
    if let Some(session) = passthrough.session() {
        session.set_host_holds_input(looking);
        passthrough.host_holds_input = looking;
    }
}

/// Forwards host pointer buttons, wheel, and keyboard input directly to
/// built-in Wayland session windows when the host keeps pointer hit-testing.
/// On Windows (and for outer click-through windows) the backend ignores these
/// calls.
#[allow(clippy::too_many_arguments)]
pub(super) fn forward_host_input_to_session(
    mut passthrough: ResMut<LivePassthrough>,
    pointer: Res<ScenePointer>,
    pause_menu: Res<PauseMenuState>,
    capture: Res<UiInputCapture>,
    text_entry: Res<TextEntry>,
    windows: Query<&LiveWindow>,
    contents: Query<&GlobalTransform, With<LiveWindowContent>>,
    camera: Query<(&Camera, &GlobalTransform), With<FlyCamera>>,
    host: Query<&Window, With<PrimaryWindow>>,
    input: Res<InputFrames>,
) {
    let passthrough = &mut *passthrough;
    let Some(session) = passthrough.session.as_ref() else {
        return;
    };
    // A button or the wheel on the interface, or on something of the viewer's
    // own that takes the pointer, is not for a window.
    let viewer_has_pointer = match pointer.owner() {
        PointerOwner::Nobody | PointerOwner::Interface => true,
        PointerOwner::Space => false,
        PointerOwner::Target(hit) => match hit.target {
            PointerTarget::Surface(surface) => !windows.contains(surface),
            _ => false,
        },
    };

    // Ensure embedded aim is up to date on the very first frame the pointer
    // enters a session window so fast clicks land immediately.
    let hovered =
        interactive_content(&pointer, &windows).filter(|_| !session.window_holds_pointer());
    if let Some(hovered) = hovered.filter(|hovered| passthrough.aimed != Some(*hovered)) {
        if let (Ok(live), Ok((camera, camera_pose)), Ok(host_window)) =
            (windows.get(hovered), camera.single(), host.single())
        {
            if let Some(content) = contents
                .get(live.content)
                .ok()
                .filter(|_| live.id.is_embedded())
            {
                let _ = session.aim(Some(PassthroughAim {
                    window: live.id,
                    projection: frame_projection(
                        camera.clip_from_view(),
                        camera_pose,
                        content,
                        host_window.resolution.physical_size(),
                    ),
                }));
                passthrough.aimed = Some(hovered);
            }
        }
    }

    let suppress_presses =
        spatial_viewer_ui::pause_menu_captures_input(Some(&pause_menu), Some(&capture))
            || text_entry.is_active();
    for event in input.events() {
        match event {
            WindowEvent::KeyboardFocusLost(_) => session.release_host_input(),
            WindowEvent::MouseButtonInput(event) => {
                let Some(button) = pointer_button(event.button) else {
                    continue;
                };
                let pressed = event.state.is_pressed();
                if pressed && viewer_has_pointer {
                    let window_has_keyboard =
                        matches!(session.foreground(), Foreground::Window(id) if id.is_embedded());
                    if window_has_keyboard && takes_keyboard_back(button) {
                        session.take_foreground();
                    }
                    continue;
                }
                session.forward_host_button(button, pressed);
            }
            WindowEvent::MouseWheel(wheel) if !viewer_has_pointer => {
                let discrete = matches!(wheel.unit, MouseScrollUnit::Line);
                // Bevy/winit positive Y scrolls up; Wayland positive vertical
                // axis scrolls down.
                session.forward_host_wheel(-f64::from(wheel.x), -f64::from(wheel.y), discrete);
            }
            // Wayland clients handle key repeat themselves; forwarding Bevy's
            // host repeat events would double-repeat held keys.
            WindowEvent::KeyboardInput(key) if !key.repeat => {
                let pressed = key.state.is_pressed();
                // Always let releases through so keys never stick if a menu or
                // text field opened while a key was held.
                if pressed && suppress_presses {
                    continue;
                }
                if let Some(code) = scan_code(key.key_code) {
                    session.forward_host_key(code, pressed);
                }
            }
            _ => {}
        }
    }
}

/// Whether pressing `button` on something of the viewer's own takes the
/// keyboard back from a window. The buttons that are the viewer's over the
/// window as well do not: looking around starts anywhere, and typing goes on.
fn takes_keyboard_back(button: PointerButton) -> bool {
    !VIEWER_BUTTONS.contains(&button)
}

fn pointer_button(button: MouseButton) -> Option<PointerButton> {
    match button {
        MouseButton::Left => Some(PointerButton::Primary),
        MouseButton::Right => Some(PointerButton::Secondary),
        MouseButton::Middle => Some(PointerButton::Middle),
        MouseButton::Back => Some(PointerButton::Back),
        MouseButton::Forward => Some(PointerButton::Forward),
        MouseButton::Other(_) => None,
    }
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
pub(super) fn aim_live_window_pointer(
    mut passthrough: ResMut<LivePassthrough>,
    pointer: Res<ScenePointer>,
    pause_menu: Res<PauseMenuState>,
    capture: Res<UiInputCapture>,
    buttons: Res<ButtonInput<MouseButton>>,
    windows: Query<&LiveWindow>,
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
    let guests: Vec<WindowId> = windows
        .iter()
        .map(|window| window.id)
        .filter(|id| Passthrough::check_target(*id).is_ok())
        .collect();
    if guests != passthrough.guests {
        session.set_guest_windows(&guests);
        passthrough.guests = guests;
    }
    // Passthrough keeps the view in front, with the window last aimed at
    // right below it, while the viewer or one of its windows has the
    // keyboard.
    let in_front = session.in_front();
    let modal_open =
        spatial_viewer_ui::pause_menu_captures_input(Some(&pause_menu), Some(&capture));
    let menus_open = modal_open || capture.context_menu_open;
    let looking = passthrough.host_holds_input && !modal_open;
    let kept = passthrough.aimed.filter(|_| session.window_holds_pointer());
    let free = in_front
        && !session.holding_back()
        && buttons.get_pressed().next().is_none()
        && !menus_open
        && !pointer.holds();
    let pointed_at = (free || (looking && in_front))
        .then(|| interactive_content(&pointer, &windows))
        .flatten();
    let target = kept.or(pointed_at);
    let through = kept.is_some() || (free && pointed_at.is_some());
    let aim = target.and_then(|entity| {
        let window = windows.get(entity).ok()?;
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
    let has_aim = aim.is_some();
    let has_aim = session.aim(aim).is_ok() && has_aim;
    let hit_test = !(through && has_aim && session.wants_host_click_through());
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
    fn looking_around_leaves_the_keyboard_with_the_window() {
        assert!(!takes_keyboard_back(PointerButton::Secondary));
        assert!(takes_keyboard_back(PointerButton::Primary));
        assert!(takes_keyboard_back(PointerButton::Middle));
    }

    /// Whoever has the keyboard, in every frame: a key pressed while looking
    /// around flies the camera, and after that types into the window.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_key_goes_to_the_window_or_to_the_viewer_and_never_to_both() {
        use bevy::ecs::system::RunSystemOnce;
        use spatial_viewer_ui::{update_typing_focus, Action, ControlInput};

        let mut app = crate::test_fixtures::scene_app();
        app.add_plugins((
            bevy::input::InputPlugin,
            crate::scene_pointer::ScenePointerPlugin,
            crate::live_windows::LiveWindowsPlugin,
        ))
        .init_resource::<spatial_viewer_ui::WindowKeyboardFocus>()
        .init_resource::<spatial_viewer_ui::WindowPicker>()
        .init_resource::<spatial_viewer_ui::BindingEditor>()
        .init_resource::<spatial_viewer_ui::DiscoverInWorld>()
        .add_message::<crate::window_frame::FrameResize>()
        .add_systems(Update, update_typing_focus);
        let host =
            crate::test_fixtures::spawn_primary_window(app.world_mut(), UVec2::new(800, 600), None);
        let (session, id) = Passthrough::for_tests();
        app.insert_resource(LivePassthrough {
            session: Some(session),
            ..default()
        });
        app.world_mut().spawn(LiveWindow {
            id,
            process_id: 1,
            title: "an editor".to_owned(),
            capture: desktop_windows::WindowCapture::for_tests(),
            pacing: desktop_windows::FramePacing::Native,
            frame_size: UVec2::splat(100),
            stand: super::super::Stand::here(Transform::default()),
            asked: default(),
            material: default(),
            content: Entity::PLACEHOLDER,
        });
        app.update();

        let send = |app: &mut App, event: WindowEvent| {
            app.world_mut().write_message(event);
        };
        let key = |pressed| {
            WindowEvent::from(KeyboardInput {
                key_code: KeyCode::KeyW,
                logical_key: Key::Unidentified(NativeKey::Unidentified),
                state: if pressed {
                    ButtonState::Pressed
                } else {
                    ButtonState::Released
                },
                text: None,
                repeat: false,
                window: host,
            })
        };
        let look = |state| {
            WindowEvent::from(MouseButtonInput {
                button: MouseButton::Right,
                state,
                window: host,
            })
        };
        // Who has the key in each frame until all is told.
        let who = |app: &mut App| {
            let mut frames = Vec::new();
            loop {
                app.update();
                let flies = |input: ControlInput| input.pressed(Action::MoveForward);
                let flies = app.world_mut().run_system_once(flies).unwrap();
                let passthrough = app.world().resource::<LivePassthrough>();
                let session = passthrough.session().unwrap();
                let types = !session.keys_in_window_for_tests().is_empty();
                frames.push(match (types, flies) {
                    (true, true) => "both",
                    (true, false) => "window",
                    (false, true) => "viewer",
                    (false, false) => "",
                });
                if !app.world().resource::<InputFrames>().is_waiting() {
                    return frames;
                }
            }
        };
        send(&mut app, key(true));
        assert_eq!(who(&mut app), ["window"]);
        send(&mut app, key(false));
        send(&mut app, look(ButtonState::Pressed));
        send(&mut app, key(true));
        assert_eq!(who(&mut app), ["", "viewer"]);
        send(&mut app, key(false));
        send(&mut app, look(ButtonState::Released));
        send(&mut app, key(true));
        assert_eq!(who(&mut app), ["", "", "window"]);
        // One held as the user starts looking around flies the camera, and
        // one held as they stop is nobody's until it is pressed again.
        send(&mut app, look(ButtonState::Pressed));
        assert_eq!(who(&mut app), ["viewer"]);
        send(&mut app, look(ButtonState::Released));
        assert_eq!(who(&mut app), [""]);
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
