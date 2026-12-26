//! What the user did, at most one press or release a frame.
//!
//! Bevy hands a frame everything the window reported since the last one, and
//! [`ButtonInput`] keeps of it only which buttons went down or up: not in
//! what order, nor where the pointer was then. So a slow frame lost clicks and
//! put others where the pointer went afterwards.
//!
//! Here a frame's input ends with a press or release, and what came after it
//! waits for the next frame. Whatever reads input, Bevy's own systems
//! included, then sees one of them at a time, with the pointer, the wheel and
//! the modifiers as they were.
//!
//! The source is the window's one stream of [`WindowEvent`]s, which has them
//! in order. Whoever makes input up writes it there, before
//! [`InputFrameSystems`]: the messages of each kind are made from it.

use std::collections::VecDeque;

use bevy::ecs::system::SystemParam;
use bevy::input::keyboard::{KeyboardFocusLost, KeyboardInput};
use bevy::input::mouse::{MouseButtonInput, MouseMotion, MouseWheel};
use bevy::input::{ButtonState, InputSystems};
use bevy::prelude::*;
use bevy::window::{CursorMoved, PrimaryWindow, RequestRedraw, WindowEvent};

use super::{Action, ControlBindings, Input};

pub struct InputFramesPlugin;

/// Picks this frame's input, before Bevy reads it.
#[derive(SystemSet, Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct InputFrameSystems;

impl Plugin for InputFramesPlugin {
    fn build(&self, app: &mut App) {
        app.init_resource::<InputFrames>()
            .init_resource::<ControlBindings>()
            .add_message::<WindowEvent>()
            .add_message::<CursorMoved>()
            .add_message::<MouseButtonInput>()
            .add_message::<MouseMotion>()
            .add_message::<MouseWheel>()
            .add_message::<KeyboardInput>()
            .add_message::<KeyboardFocusLost>()
            .add_message::<RequestRedraw>()
            .add_systems(
                PreUpdate,
                begin_input_frame
                    .in_set(InputFrameSystems)
                    .before(InputSystems),
            )
            .add_systems(PostUpdate, end_input_frame);
    }
}

/// This frame's input, and what waits for the next ones.
#[derive(Resource, Default)]
pub struct InputFrames {
    /// What no frame has had yet, with when it came.
    waiting: VecDeque<(f64, WindowEvent)>,
    events: Vec<WindowEvent>,
    came_at: f64,
    /// Where the pointer is for this frame, in logical pixels.
    cursor: Option<Vec2>,
    /// Where the window has it by now, in physical pixels, if elsewhere.
    real_cursor: Option<Option<Vec2>>,
}

impl InputFrames {
    /// This frame's input, in the order it came.
    pub fn events(&self) -> &[WindowEvent] {
        &self.events
    }

    /// Whether anything waits for a later frame.
    pub fn is_waiting(&self) -> bool {
        !self.waiting.is_empty()
    }

    /// How much of what waits is the next frame's.
    ///
    /// A press comes with the pointer's way there and the keys held for it.
    /// The wheel turned before it was not for what it presses, and what is
    /// held follows the pointer and the wheel up to its release, so those have
    /// a frame of their own first.
    fn next_len(&self, bindings: &ControlBindings) -> usize {
        let mut has_scrolled = false;
        for (index, (_, event)) in self.waiting.iter().enumerate() {
            match pressed_or_released(event, bindings) {
                Some(ButtonState::Pressed) if !has_scrolled => return index + 1,
                Some(_) => return index.max(1),
                None => {}
            }
            match event {
                // Bevy lets go of every key at the end of such a frame.
                WindowEvent::KeyboardFocusLost(_) => return index + 1,
                WindowEvent::MouseWheel(_) => has_scrolled = true,
                _ => {}
            }
        }
        self.waiting.len()
    }
}

/// A button of the mouse, or a key that does what one does by default, going
/// down or up.
fn pressed_or_released(event: &WindowEvent, bindings: &ControlBindings) -> Option<ButtonState> {
    match event {
        WindowEvent::MouseButtonInput(button) => Some(button.state),
        WindowEvent::KeyboardInput(key) if !key.repeat => [Action::Select, Action::Look]
            .into_iter()
            .flat_map(|action| bindings.chords(action))
            .any(|chord| chord.input.overlaps(Input::Key(key.key_code)))
            .then_some(key.state),
        _ => None,
    }
}

/// Where an event leaves the pointer on `window`: `Some(None)` off it.
fn cursor_after(event: &WindowEvent, window: Entity) -> Option<Option<Vec2>> {
    match event {
        WindowEvent::CursorMoved(moved) if moved.window == window => Some(Some(moved.position)),
        WindowEvent::CursorLeft(left) if left.window == window => Some(None),
        _ => None,
    }
}

/// The messages of each kind, which everything reads.
#[derive(SystemParam)]
struct InputMessages<'w> {
    cursor: ResMut<'w, Messages<CursorMoved>>,
    buttons: ResMut<'w, Messages<MouseButtonInput>>,
    motion: ResMut<'w, Messages<MouseMotion>>,
    wheel: ResMut<'w, Messages<MouseWheel>>,
    keys: ResMut<'w, Messages<KeyboardInput>>,
    focus_lost: ResMut<'w, Messages<KeyboardFocusLost>>,
}

impl InputMessages<'_> {
    /// Takes back what the window handed on all at once.
    fn clear(&mut self) {
        self.cursor.clear();
        self.buttons.clear();
        self.motion.clear();
        self.wheel.clear();
        self.keys.clear();
        self.focus_lost.clear();
    }

    /// Hands on `event`, if it is input.
    fn write(&mut self, event: &WindowEvent) {
        match event {
            WindowEvent::CursorMoved(event) => {
                self.cursor.write(event.clone());
            }
            WindowEvent::MouseButtonInput(event) => {
                self.buttons.write(*event);
            }
            WindowEvent::MouseMotion(event) => {
                self.motion.write(*event);
            }
            WindowEvent::MouseWheel(event) => {
                self.wheel.write(*event);
            }
            WindowEvent::KeyboardInput(event) => {
                self.keys.write(event.clone());
            }
            WindowEvent::KeyboardFocusLost(event) => {
                self.focus_lost.write(event.clone());
            }
            _ => {}
        }
    }
}

fn is_input(event: &WindowEvent) -> bool {
    matches!(
        event,
        WindowEvent::CursorMoved(_)
            | WindowEvent::CursorLeft(_)
            | WindowEvent::MouseButtonInput(_)
            | WindowEvent::MouseMotion(_)
            | WindowEvent::MouseWheel(_)
            | WindowEvent::KeyboardInput(_)
            | WindowEvent::KeyboardFocusLost(_)
    )
}

fn begin_input_frame(
    bindings: Res<ControlBindings>,
    time: Option<Res<Time<Real>>>,
    mut stream: MessageReader<WindowEvent>,
    mut frames: ResMut<InputFrames>,
    mut messages: InputMessages,
    mut redraw: MessageWriter<RequestRedraw>,
    mut windows: Query<(Entity, &mut Window), With<PrimaryWindow>>,
) {
    let frames = &mut *frames;
    let now = time.as_deref().map_or(0.0, Time::elapsed_secs_f64);
    let came = stream.read().filter(|event| is_input(event));
    frames
        .waiting
        .extend(came.map(|event| (now, event.clone())));

    let len = frames.next_len(&bindings);
    frames.came_at = now;
    frames.events.clear();
    messages.clear();
    for (came_at, event) in frames.waiting.drain(..len) {
        messages.write(&event);
        frames.came_at = came_at;
        frames.events.push(event);
    }
    if !frames.waiting.is_empty() {
        // Also where the viewer only draws when something happens.
        redraw.write(RequestRedraw);
    }

    let Ok((entity, mut window)) = windows.single_mut() else {
        return;
    };
    let after = |event: &WindowEvent| cursor_after(event, entity);
    let real = window.cursor_position();
    let place = match frames.events.iter().rev().find_map(after) {
        Some(place) => place,
        None if frames
            .waiting
            .iter()
            .any(|(_, event)| after(event).is_some()) =>
        {
            frames.cursor
        }
        None => real,
    };
    frames.real_cursor = None;
    if place != real {
        frames.real_cursor = Some(window.physical_cursor_position());
        // Seen as a change, it would move the system's own pointer.
        window.bypass_change_detection().set_cursor_position(place);
    }
    frames.cursor = window.cursor_position();
}

/// Gives the window's pointer its real place back. Where the viewer itself
/// put it meanwhile, it stays, and where it went before that no longer counts.
fn end_input_frame(
    mut frames: ResMut<InputFrames>,
    mut windows: Query<(Entity, &mut Window), With<PrimaryWindow>>,
) {
    let Ok((entity, mut window)) = windows.single_mut() else {
        return;
    };
    let place = window.cursor_position();
    if place != frames.cursor {
        frames.cursor = place;
        frames
            .waiting
            .retain(|(_, event)| cursor_after(event, entity).is_none());
    } else if let Some(real) = frames.real_cursor.take() {
        window
            .bypass_change_detection()
            .set_physical_cursor_position(real.map(|real| real.as_dvec2()));
    }
}

/// When this frame's input came.
#[derive(SystemParam)]
pub struct InputTime<'w> {
    frames: Option<Res<'w, InputFrames>>,
    time: Option<Res<'w, Time<Real>>>,
}

impl InputTime<'_> {
    /// In seconds of real time: that of the frame it came in, as the window
    /// gives its events none.
    pub fn seconds(&self) -> f64 {
        match (&self.frames, &self.time) {
            (Some(frames), _) => frames.came_at,
            (None, Some(time)) => time.elapsed_secs_f64(),
            (None, None) => 0.0,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bevy::input::mouse::MouseScrollUnit;
    use bevy::input::InputPlugin;

    /// What one frame's readers see.
    #[derive(Clone, Debug, PartialEq)]
    struct Seen {
        cursor: Option<Vec2>,
        down: bool,
        pressed: bool,
        released: bool,
        moved: f32,
        scrolled: f32,
        shift: bool,
    }

    #[derive(Resource, Default)]
    struct Log(Vec<Seen>);

    fn log(
        buttons: Res<ButtonInput<MouseButton>>,
        keys: Res<ButtonInput<KeyCode>>,
        windows: Query<&Window>,
        mut motion: MessageReader<MouseMotion>,
        mut wheel: MessageReader<MouseWheel>,
        mut log: ResMut<Log>,
    ) {
        log.0.push(Seen {
            cursor: windows.single().unwrap().cursor_position(),
            down: buttons.pressed(MouseButton::Left),
            pressed: buttons.just_pressed(MouseButton::Left),
            released: buttons.just_released(MouseButton::Left),
            moved: motion.read().map(|motion| motion.delta.x).sum(),
            scrolled: wheel.read().map(|wheel| wheel.y).sum(),
            shift: keys.pressed(KeyCode::ShiftLeft),
        });
    }

    fn app() -> (App, Entity) {
        let mut app = App::new();
        app.add_plugins((InputPlugin, InputFramesPlugin))
            .init_resource::<Log>()
            .add_systems(Update, log);
        let window = app.world_mut().spawn((Window::default(), PrimaryWindow));
        let window = window.id();
        (app, window)
    }

    fn button(window: Entity, state: ButtonState) -> WindowEvent {
        let button = MouseButton::Left;
        WindowEvent::from(MouseButtonInput {
            button,
            state,
            window,
        })
    }

    fn key(window: Entity, key_code: KeyCode, state: ButtonState) -> WindowEvent {
        WindowEvent::from(KeyboardInput {
            key_code,
            logical_key: bevy::input::keyboard::Key::Shift,
            state,
            text: None,
            repeat: false,
            window,
        })
    }

    fn wheel(window: Entity, y: f32) -> WindowEvent {
        WindowEvent::from(MouseWheel {
            unit: MouseScrollUnit::Line,
            x: 0.0,
            y,
            window,
        })
    }

    /// The pointer moving to `x`, as the window reports it: its place at once,
    /// and the events of the way there.
    fn move_to(app: &mut App, window: Entity, x: f32) {
        let position = Vec2::new(x, 10.0);
        let mut it = app.world_mut().get_mut::<Window>(window).unwrap();
        let from = it.cursor_position().map_or(0.0, |place| place.x);
        it.set_cursor_position(Some(position));
        let world = app.world_mut();
        world.write_message(WindowEvent::from(CursorMoved {
            window,
            position,
            delta: None,
        }));
        world.write_message(WindowEvent::from(MouseMotion {
            delta: Vec2::new(x - from, 0.0),
        }));
    }

    fn frames(app: &mut App) -> Vec<Seen> {
        app.world_mut().resource_mut::<Log>().0.clear();
        app.update();
        while app.world().resource::<InputFrames>().is_waiting() {
            app.update();
        }
        std::mem::take(&mut app.world_mut().resource_mut::<Log>().0)
    }

    #[test]
    fn one_slow_frame_keeps_every_press_with_its_place_wheel_and_keys() {
        use ButtonState::{Pressed, Released};
        let (mut app, window) = app();
        move_to(&mut app, window, 100.0);
        app.world_mut().write_message(wheel(window, 1.0));
        let shift = key(window, KeyCode::ShiftLeft, Pressed);
        app.world_mut().write_message(shift);
        app.world_mut().write_message(button(window, Pressed));
        let shift = key(window, KeyCode::ShiftLeft, Released);
        app.world_mut().write_message(shift);
        move_to(&mut app, window, 130.0);
        app.world_mut().write_message(wheel(window, 2.0));
        app.world_mut().write_message(button(window, Released));
        move_to(&mut app, window, 400.0);

        let seen = |x: f32| Seen {
            cursor: Some(Vec2::new(x, 10.0)),
            down: false,
            pressed: false,
            released: false,
            moved: 0.0,
            scrolled: 0.0,
            shift: false,
        };
        assert_eq!(
            frames(&mut app),
            [
                // The wheel before the press, which Shift is held for.
                Seen {
                    moved: 100.0,
                    scrolled: 1.0,
                    shift: true,
                    ..seen(100.0)
                },
                Seen {
                    down: true,
                    pressed: true,
                    shift: true,
                    ..seen(100.0)
                },
                Seen {
                    down: true,
                    moved: 30.0,
                    scrolled: 2.0,
                    ..seen(130.0)
                },
                Seen {
                    released: true,
                    ..seen(130.0)
                },
                Seen {
                    moved: 270.0,
                    ..seen(400.0)
                },
            ]
        );
    }

    #[test]
    fn every_click_of_a_slow_frame_is_told_and_nothing_stays_behind() {
        let (mut app, window) = app();
        for _ in 0..20 {
            app.world_mut()
                .write_message(button(window, ButtonState::Pressed));
            app.world_mut()
                .write_message(button(window, ButtonState::Released));
        }
        let seen = frames(&mut app);
        assert_eq!(seen.iter().filter(|seen| seen.pressed).count(), 20);
        assert_eq!(seen.iter().filter(|seen| seen.released).count(), 20);
        assert_eq!(seen.len(), 40, "a frame for each");
        // From then on, input is a frame's own again.
        for x in [10.0, 20.0, 30.0] {
            move_to(&mut app, window, x);
            assert_eq!(frames(&mut app).len(), 1);
        }
    }

    #[test]
    fn the_window_has_its_real_pointer_back_after_each_frame() {
        let (mut app, window) = app();
        let place = |app: &App| {
            let window = app.world().get::<Window>(window).unwrap();
            window.cursor_position().map(|place| place.x)
        };
        app.world_mut()
            .write_message(button(window, ButtonState::Pressed));
        move_to(&mut app, window, 300.0);
        app.update();
        assert_eq!(app.world().resource::<Log>().0[0].cursor, None);
        assert_eq!(place(&app), Some(300.0));

        // Moved by the viewer, it stays there.
        app.world_mut()
            .write_message(button(window, ButtonState::Released));
        move_to(&mut app, window, 500.0);
        app.add_systems(Update, |mut windows: Query<&mut Window>| {
            let mut window = windows.single_mut().unwrap();
            window.set_cursor_position(Some(Vec2::new(7.0, 7.0)));
        });
        app.update();
        assert_eq!(place(&app), Some(7.0));
        app.update();
        assert_eq!(place(&app), Some(7.0), "where it went before is over");
    }

    #[test]
    fn a_key_that_selects_is_a_press_and_other_keys_are_not() {
        use ButtonState::{Pressed, Released};
        let (mut app, window) = app();
        let mut bindings = ControlBindings::default();
        let space = super::super::Chord::plain(Input::Key(KeyCode::Space));
        bindings.set_slot(Action::Select, 1, Some(space)).unwrap();
        app.insert_resource(bindings);
        for state in [Pressed, Released] {
            let space = key(window, KeyCode::Space, state);
            app.world_mut().write_message(space);
        }
        assert_eq!(frames(&mut app).len(), 2);
        for state in [Pressed, Released] {
            app.world_mut()
                .write_message(key(window, KeyCode::KeyW, state));
        }
        assert_eq!(frames(&mut app).len(), 1);
    }

    #[test]
    fn keys_pressed_after_the_window_lost_the_keyboard_stay_down() {
        let (mut app, window) = app();
        let press = |key_code| key(window, key_code, ButtonState::Pressed);
        app.world_mut().write_message(press(KeyCode::KeyW));
        app.update();
        let lost = WindowEvent::from(KeyboardFocusLost);
        app.world_mut().write_message(lost);
        app.world_mut().write_message(press(KeyCode::KeyD));
        frames(&mut app);
        let keys = app.world().resource::<ButtonInput<KeyCode>>();
        assert!(!keys.pressed(KeyCode::KeyW));
        assert!(keys.pressed(KeyCode::KeyD));
    }
}
