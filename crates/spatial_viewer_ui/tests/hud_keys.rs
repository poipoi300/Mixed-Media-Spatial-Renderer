//! Keyboard handling of focused HUD widgets, driven through real
//! `KeyboardInput` messages. These live outside `src/` because they name
//! physical keys, which the viewer's sources read only through its key
//! bindings.

use bevy::input::keyboard::{Key, KeyboardInput};
use bevy::input::{ButtonState, InputPlugin};
use bevy::prelude::*;
use spatial_viewer_ui::hud_style::{
    DotMatrix, HudActivated, HudFocus, HudInteraction, HudKey, HudSegment, HudSegmented, HudSlider,
    HudStylePlugin, HudToggle, MatrixFill, MatrixHead,
};

fn headless_app() -> App {
    let mut app = App::new();
    app.add_plugins((MinimalPlugins, AssetPlugin::default(), InputPlugin))
        .init_asset::<Shader>()
        .add_plugins(HudStylePlugin {
            user_theme_path: None,
        });
    app
}

/// Send a press of the physical `key_code` meaning `logical_key`.
fn press(app: &mut App, key_code: KeyCode, logical_key: Key) {
    app.world_mut().write_message(KeyboardInput {
        key_code,
        logical_key,
        state: ButtonState::Pressed,
        text: None,
        repeat: false,
        window: Entity::PLACEHOLDER,
    });
}

#[test]
fn focused_sliders_take_the_arrow_keys() {
    let mut app = headless_app();
    let slider = app
        .world_mut()
        .spawn((HudSlider::new(0.0, 10.0, 1.0, 5.0), DotMatrix::slider(0.0)))
        .id();
    app.update();
    // The display follows the starting value in the first frame.
    let display = app.world().get::<DotMatrix>(slider).expect("display");
    assert_eq!(display.marker, Some(0.5));
    app.world_mut().resource_mut::<HudFocus>().set(Some(slider));
    press(&mut app, KeyCode::ArrowRight, Key::ArrowRight);
    app.update();
    let value = app.world().get::<HudSlider>(slider).expect("slider").value;
    assert_eq!(value, 6.0);
    let display = app.world().get::<DotMatrix>(slider).expect("display");
    assert_eq!(display.marker, Some(0.6));
    assert_eq!(
        display.fill,
        MatrixFill::Fraction {
            fraction: 0.6,
            head: MatrixHead::Cursor
        }
    );
    // The arrow never reaches the viewer's bindings.
    let keys = app.world().resource::<ButtonInput<KeyCode>>();
    assert!(!keys.pressed(KeyCode::ArrowRight));
    assert!(
        app.world()
            .get::<HudInteraction>(slider)
            .expect("state")
            .focused
    );

    press(&mut app, KeyCode::End, Key::End);
    app.update();
    assert_eq!(
        app.world().get::<HudSlider>(slider).expect("slider").value,
        10.0
    );
}

#[test]
fn unfocused_keys_reach_the_viewer() {
    let mut app = headless_app();
    app.world_mut()
        .spawn((HudSlider::new(0.0, 10.0, 1.0, 5.0), DotMatrix::slider(0.0)));
    app.update();
    press(&mut app, KeyCode::ArrowRight, Key::ArrowRight);
    app.update();
    let keys = app.world().resource::<ButtonInput<KeyCode>>();
    assert!(keys.just_pressed(KeyCode::ArrowRight));
}

#[test]
fn focused_toggles_flip_on_space_and_report_it() {
    let mut app = headless_app();
    let toggle = app.world_mut().spawn(HudToggle::default()).id();
    app.update();
    app.world_mut().resource_mut::<HudFocus>().set(Some(toggle));
    press(&mut app, KeyCode::Space, Key::Space);
    app.update();
    assert!(app.world().get::<HudToggle>(toggle).expect("toggle").on);
    let messages = app.world().resource::<Messages<HudActivated>>();
    let mut reader = messages.get_cursor();
    let activated: Vec<_> = reader.read(messages).copied().collect();
    assert_eq!(activated, [HudActivated { entity: toggle }]);
    assert!(!app
        .world()
        .resource::<ButtonInput<KeyCode>>()
        .pressed(KeyCode::Space));
}

#[test]
fn activating_a_segment_selects_it() {
    let mut app = headless_app();
    let first = app.world_mut().spawn(HudSegment(0)).id();
    let second = app.world_mut().spawn(HudSegment(1)).id();
    let group = app
        .world_mut()
        .spawn(HudSegmented::default())
        .add_children(&[first, second])
        .id();
    app.update();
    assert!(app.world().get::<HudKey>(first).expect("key").selected);
    app.world_mut().resource_mut::<HudFocus>().set(Some(second));
    press(&mut app, KeyCode::Enter, Key::Enter);
    app.update();
    assert_eq!(
        app.world()
            .get::<HudSegmented>(group)
            .expect("group")
            .selected,
        1
    );
    assert!(!app.world().get::<HudKey>(first).expect("key").selected);
    assert!(app.world().get::<HudKey>(second).expect("key").selected);
}

#[test]
fn escape_clears_focus_and_still_reaches_the_viewer() {
    let mut app = headless_app();
    let key = app.world_mut().spawn(HudKey::flat()).id();
    app.update();
    app.world_mut().resource_mut::<HudFocus>().set(Some(key));
    press(&mut app, KeyCode::Escape, Key::Escape);
    app.update();
    assert_eq!(app.world().resource::<HudFocus>().get(), None);
    let keys = app.world().resource::<ButtonInput<KeyCode>>();
    assert!(keys.just_pressed(KeyCode::Escape));
}
