//! The menus used from the keyboard, both with regions made up here and
//! through the menu as it is. Every key arrives as a real keyboard event.

mod plugins_page_tests;

use bevy::input::keyboard::{Key, KeyboardInput, NativeKey};
use bevy::input::ButtonState;
use bevy::prelude::*;
use spatial_api::ControlOption;

use crate::choice_control::{ComboChoices, ComboOwner, MenuCombobox};
use crate::hud_style::HudKey;
use crate::input_bindings::{
    capture_binding, read_controls, update_typing_focus, Chord, Input, Modifier, Modifiers,
};
use crate::menu_layout_tests::{
    inherit_visibility, inside, layout_app, layout_camera, layout_fixture, rect, same, same_panel,
    show, SCREENS,
};
use crate::menu_style::{
    menu_chassis, spawn_menu_body, spawn_slider, ActiveMenuSlider, MenuScrollBody, MenuSlider,
};
use crate::pause_window::PageListKey;
use crate::{
    dragged_sliders, handle_pause_menu_buttons, handle_text_entry_keyboard, update_pause_panels,
    Action, BindingEditor, ButtonInteractionQuery, ComboboxPlugin, ControlBindings, ControlInput,
    ControlInputState, ControlPanelState, FocusRegion, MenuFocus, MenuSliderQuery, OwnKeys,
    PauseMenuState, PauseScreen, PluginKeyboardFocus, SafeAnswer, TextEntry, TextEntryBox,
    TextEntryTarget, TypingFocus, ViewerUiButton, ViewerUiPanel, ViewerUiText, WindowKeyboardFocus,
};

const SIZE: UVec2 = UVec2::new(1280, 720);

/// What each frame's presses reached, in order.
#[derive(Resource, Default)]
struct Presses(Vec<Entity>);

type ChangedButtons<'w, 's> =
    Query<'w, 's, (Entity, &'static Interaction), (With<Button>, Changed<Interaction>)>;

fn note_presses(mut presses: ResMut<Presses>, buttons: ChangedButtons) {
    let pressed = buttons
        .iter()
        .filter(|(_, interaction)| **interaction == Interaction::Pressed);
    presses.0.extend(pressed.map(|(entity, _)| entity));
}

/// What reading the keyboard needs, around either menu.
fn with_keyboard(app: &mut App) {
    app.init_resource::<ControlBindings>()
        .init_resource::<ControlInputState>()
        .init_resource::<TypingFocus>()
        .init_resource::<ControlPanelState>()
        .init_resource::<TextEntry>()
        .init_resource::<BindingEditor>()
        .init_resource::<WindowKeyboardFocus>()
        .init_resource::<PluginKeyboardFocus>()
        .init_resource::<crate::UiInputCapture>()
        .init_resource::<MenuCombobox>()
        .init_resource::<Presses>()
        .init_resource::<Click>()
        .add_systems(
            PreUpdate,
            click_control
                .after(bevy::ui::UiSystems::Focus)
                .before(crate::focus::drive_menu_focus),
        )
        .add_systems(
            PreUpdate,
            (
                crate::update_ui_input_capture.after(bevy::ui::UiSystems::Focus),
                read_controls(),
            ),
        )
        .add_systems(Update, note_presses)
        .add_systems(PostUpdate, inherit_visibility)
        .add_systems(
            Update,
            (
                handle_text_entry_keyboard,
                capture_binding,
                update_typing_focus,
            )
                .chain()
                .after(note_presses),
        );
    app.world_mut().resource_mut::<PauseMenuState>().paused = true;
}

/// A menu of its own: its regions are what a test spawns.
fn bare_menu() -> App {
    let mut app = layout_fixture();
    app.world_mut().spawn((Camera2d, layout_camera(SIZE)));
    with_keyboard(&mut app);
    app
}

fn key_node() -> Node {
    Node {
        width: Val::Px(80.0),
        height: Val::Px(24.0),
        flex_shrink: 0.0,
        ..default()
    }
}

/// A column of `count` keys carrying `region`, at `left`.
fn column(app: &mut App, region: FocusRegion, left: f32, count: usize) -> (Entity, Vec<Entity>) {
    let mut keys = Vec::new();
    let root = app
        .world_mut()
        .spawn((
            Node {
                position_type: PositionType::Absolute,
                left: Val::Px(left),
                flex_direction: FlexDirection::Column,
                row_gap: Val::Px(4.0),
                ..default()
            },
            region,
        ))
        .with_children(|column| {
            for _ in 0..count {
                keys.push(column.spawn((key_node(), HudKey::raised())).id());
            }
        })
        .id();
    (root, keys)
}

fn send(app: &mut App, key_code: KeyCode, state: ButtonState, repeat: bool) {
    let logical_key = match key_code {
        KeyCode::Enter | KeyCode::NumpadEnter => Key::Enter,
        KeyCode::Tab => Key::Tab,
        KeyCode::Space => Key::Space,
        _ => match format!("{key_code:?}").strip_prefix("Key") {
            Some(letter) => Key::Character(letter.to_lowercase().into()),
            None => Key::Unidentified(NativeKey::Unidentified),
        },
    };
    app.world_mut().write_message(KeyboardInput {
        key_code,
        logical_key,
        state,
        text: None,
        repeat,
        window: Entity::PLACEHOLDER,
    });
}

/// Presses and lets go of `key`, until what it pressed has been handled.
fn tap(app: &mut App, key: KeyCode) {
    send(app, key, ButtonState::Pressed, false);
    app.update();
    send(app, key, ButtonState::Released, false);
    for _ in 0..3 {
        app.update();
    }
}

fn tap_with_shift(app: &mut App, key: KeyCode) {
    send(app, KeyCode::ShiftLeft, ButtonState::Pressed, false);
    app.update();
    tap(app, key);
    send(app, KeyCode::ShiftLeft, ButtonState::Released, false);
    app.update();
}

/// The control drawn with the ring.
fn ringed(app: &mut App) -> Option<Entity> {
    let world = app.world_mut();
    let ringed: Vec<Entity> = world
        .query::<(Entity, &Outline)>()
        .iter(world)
        .filter(|(_, outline)| outline.width != Val::Px(0.0) && outline.width != Val::Auto)
        .map(|(entity, _)| entity)
        .collect();
    assert!(ringed.len() < 2, "one ring at a time");
    ringed.first().copied()
}

/// Taps `key` until `control` has the ring.
fn go_to(app: &mut App, key: KeyCode, control: Entity) {
    for _ in 0..200 {
        tap(app, key);
        if ringed(app) == Some(control) {
            return;
        }
    }
    panic!("{key:?} never reaches {control}");
}

/// A control to click in the next frame.
#[derive(Resource, Default)]
struct Click(Option<Entity>);

/// Keeps the left button down, on nothing.
#[derive(Resource)]
struct HoldsButton;

/// Stands in for the pointer, which needs a real window.
fn click_control(
    mut click: ResMut<Click>,
    held: Option<Res<HoldsButton>>,
    mut mouse: ResMut<ButtonInput<MouseButton>>,
    mut interactions: Query<&mut Interaction>,
) {
    if held.is_some() {
        mouse.press(MouseButton::Left);
    } else if let Some(control) = click.0.take() {
        mouse.press(MouseButton::Left);
        *interactions.get_mut(control).unwrap() = Interaction::Pressed;
    } else if mouse.pressed(MouseButton::Left) {
        mouse.release(MouseButton::Left);
    }
}

fn click(app: &mut App, control: Entity) {
    app.world_mut().resource_mut::<Click>().0 = Some(control);
    for _ in 0..3 {
        app.update();
    }
}

fn button(app: &mut App, wanted: ViewerUiButton) -> Entity {
    let world = app.world_mut();
    world
        .query::<(Entity, &ViewerUiButton)>()
        .iter(world)
        .find_map(|(entity, button)| same(button, &wanted).then_some(entity))
        .expect("the key is spawned")
}

#[test]
fn tab_goes_through_the_regions_in_their_order_and_a_click_hides_the_ring() {
    let mut app = bare_menu();
    // Spawned after and before what they come before and after.
    let (_, page) = column(&mut app, FocusRegion::page(), 200.0, 2);
    let (_, list) = column(&mut app, FocusRegion::list(), 0.0, 3);
    app.world_mut()
        .entity_mut(list[1])
        .insert(HudKey::raised().with_disabled(true));
    app.update();
    app.update();
    assert_eq!(ringed(&mut app), None, "no ring before a key is used");

    let mut order = Vec::new();
    for _ in 0..5 {
        tap(&mut app, KeyCode::Tab);
        order.extend(ringed(&mut app));
    }
    assert_eq!(order, [list[0], list[2], page[0], page[1], list[0]]);
    tap_with_shift(&mut app, KeyCode::Tab);
    assert_eq!(ringed(&mut app), Some(page[1]));

    click(&mut app, page[0]);
    assert_eq!(ringed(&mut app), None);
    app.world_mut().resource_mut::<Presses>().0.clear();
    tap(&mut app, KeyCode::Enter);
    assert!(
        app.world().resource::<Presses>().0.is_empty(),
        "Enter presses nothing the user is not shown"
    );
    tap(&mut app, KeyCode::Tab);
    assert_eq!(
        ringed(&mut app),
        Some(page[1]),
        "Tab goes on from what was clicked"
    );
}

#[test]
fn arrows_go_to_the_nearest_control_and_across_to_the_next_region() {
    let mut app = bare_menu();
    let (_, list) = column(&mut app, FocusRegion::list(), 0.0, 3);
    let (_, page) = column(&mut app, FocusRegion::page(), 200.0, 3);
    app.update();
    app.update();
    for (key, expected) in [
        (KeyCode::ArrowDown, list[0]),
        (KeyCode::ArrowDown, list[1]),
        (KeyCode::ArrowRight, page[1]),
        (KeyCode::ArrowDown, page[2]),
        (KeyCode::ArrowDown, page[2]),
        (KeyCode::ArrowLeft, list[2]),
        (KeyCode::ArrowLeft, list[2]),
        (KeyCode::Home, list[0]),
        (KeyCode::ArrowUp, list[0]),
        (KeyCode::End, list[2]),
    ] {
        tap(&mut app, key);
        assert_eq!(ringed(&mut app), Some(expected), "{key:?}");
    }
}

#[test]
fn enter_and_space_press_the_focused_control_once() {
    let mut app = bare_menu();
    let (_, keys) = column(&mut app, FocusRegion::page(), 0.0, 2);
    app.update();
    app.update();
    tap(&mut app, KeyCode::Tab);
    for key in [KeyCode::Enter, KeyCode::NumpadEnter, KeyCode::Space] {
        app.world_mut().resource_mut::<Presses>().0.clear();
        send(&mut app, key, ButtonState::Pressed, false);
        app.update();
        // A held key repeats, and must not press again.
        for _ in 0..4 {
            send(&mut app, key, ButtonState::Pressed, true);
            app.update();
        }
        send(&mut app, key, ButtonState::Released, false);
        app.update();
        assert_eq!(app.world().resource::<Presses>().0, [keys[0]], "{key:?}");
        assert_eq!(
            app.world().get::<Interaction>(keys[0]),
            Some(&Interaction::None),
            "{key:?} is let go again"
        );
    }
}

#[test]
fn a_dialog_keeps_the_focus_and_returns_it_to_what_opened_it() {
    let mut app = bare_menu();
    let (_, page) = column(&mut app, FocusRegion::page(), 0.0, 3);
    let (dialog, answers) = column(&mut app, FocusRegion::dialog(), 200.0, 2);
    app.world_mut().entity_mut(answers[1]).insert(SafeAnswer);
    let set_open = |app: &mut App, open: bool| {
        app.world_mut().get_mut::<Node>(dialog).unwrap().display = crate::display_if(open);
        app.update();
        app.update();
    };
    set_open(&mut app, false);
    tap(&mut app, KeyCode::Tab);
    tap(&mut app, KeyCode::Tab);
    assert_eq!(ringed(&mut app), Some(page[1]));

    set_open(&mut app, true);
    assert_eq!(ringed(&mut app), Some(answers[1]), "not the one that acts");
    for expected in [answers[0], answers[1]] {
        tap(&mut app, KeyCode::Tab);
        assert_eq!(ringed(&mut app), Some(expected), "Tab stays in the dialog");
    }
    tap(&mut app, KeyCode::ArrowLeft);
    assert_eq!(ringed(&mut app), Some(answers[1]), "so do the arrows");

    set_open(&mut app, false);
    assert_eq!(ringed(&mut app), Some(page[1]));

    // What opened it is gone: the closest control has the focus.
    set_open(&mut app, true);
    app.world_mut().entity_mut(page[1]).despawn();
    set_open(&mut app, false);
    assert!(ringed(&mut app).is_some_and(|control| page.contains(&control)));
}

#[test]
fn a_control_that_goes_away_leaves_the_focus_beside_it() {
    let mut app = bare_menu();
    let (_, keys) = column(&mut app, FocusRegion::page(), 0.0, 3);
    app.update();
    app.update();
    tap(&mut app, KeyCode::End);
    tap(&mut app, KeyCode::End);
    assert_eq!(ringed(&mut app), Some(keys[2]));
    app.world_mut().get_mut::<Node>(keys[2]).unwrap().display = Display::None;
    app.update();
    app.update();
    assert_eq!(ringed(&mut app), Some(keys[1]));
}

#[test]
fn a_control_with_keys_of_its_own_is_one_stop_and_keeps_the_arrows() {
    let mut app = bare_menu();
    let (root, keys) = column(&mut app, FocusRegion::page(), 0.0, 2);
    let world = app.world_mut();
    let grid = world
        .spawn((
            Node {
                width: Val::Px(80.0),
                height: Val::Px(60.0),
                ..default()
            },
            OwnKeys,
        ))
        .with_child((key_node(), HudKey::raised()))
        .id();
    world.entity_mut(root).insert_children(1, &[grid]);
    app.update();
    app.update();
    let mut order = Vec::new();
    for _ in 0..3 {
        tap(&mut app, KeyCode::Tab);
        order.extend(ringed(&mut app));
    }
    assert_eq!(order, [keys[0], grid, keys[1]]);
    tap_with_shift(&mut app, KeyCode::Tab);
    tap(&mut app, KeyCode::ArrowUp);
    assert_eq!(ringed(&mut app), Some(grid));
}

/// A page whose slider only takes a few values.
#[derive(Resource)]
struct Coarse(f32);

#[test]
fn arrows_move_a_slider_to_every_value_its_page_takes() {
    let mut app = bare_menu();
    app.insert_resource(Coarse(0.0)).add_systems(
        Update,
        |mut value: ResMut<Coarse>,
         mouse: Res<ButtonInput<MouseButton>>,
         active: Res<ActiveMenuSlider>,
         sliders: MenuSliderQuery,
         mut fills: Query<(&mut Node, &ViewerUiPanel)>| {
            for (_, fraction) in
                dragged_sliders(&sliders, mouse.pressed(MouseButton::Left), Some(&active))
            {
                value.0 = (fraction * 3.0).round() / 3.0;
            }
            for (mut node, _) in &mut fills {
                node.width = Val::Percent(value.0 * 100.0);
            }
        },
    );
    app.world_mut()
        .commands()
        .spawn((
            Node {
                width: Val::Px(300.0),
                flex_direction: FlexDirection::Column,
                ..default()
            },
            FocusRegion::page(),
        ))
        .with_children(|page| {
            spawn_slider(
                page,
                ViewerUiText::AudioVolumeSummary,
                ViewerUiButton::SetAudioVolumeFromSlider,
                ViewerUiPanel::AudioVolumeFill,
            );
        });
    app.update();
    app.update();
    tap(&mut app, KeyCode::Tab);
    let slider = ringed(&mut app).expect("the slider is focused");
    assert!(app.world().get::<MenuSlider>(slider).is_some());

    let mut values = vec![0.0];
    for _ in 0..30 {
        tap(&mut app, KeyCode::ArrowRight);
        let value = app.world().resource::<Coarse>().0;
        if values.last() != Some(&value) {
            values.push(value);
        }
    }
    assert_eq!(values, [0.0, 1.0 / 3.0, 2.0 / 3.0, 1.0]);
    tap(&mut app, KeyCode::ArrowLeft);
    tap(&mut app, KeyCode::Home);
    assert_eq!(app.world().resource::<Coarse>().0, 0.0);
    tap(&mut app, KeyCode::End);
    assert_eq!(app.world().resource::<Coarse>().0, 1.0);
}

#[test]
fn the_focused_control_is_scrolled_into_view() {
    let mut app = bare_menu();
    let mut keys = Vec::new();
    let mut panel = menu_chassis(ViewerUiPanel::PauseWindow, 300.0);
    panel.0.display = Display::Flex;
    panel.0.height = Val::Px(200.0);
    app.world_mut()
        .commands()
        .spawn(panel)
        .with_children(|panel| {
            spawn_menu_body(panel, MenuScrollBody::Page(PauseScreen::Settings), |body| {
                for _ in 0..30 {
                    keys.push(body.spawn((key_node(), HudKey::raised())).id());
                }
            });
        });
    app.world_mut().resource_mut::<PauseMenuState>().screen = PauseScreen::Settings;
    app.update();
    app.update();
    let view = {
        let world = app.world_mut();
        let body = world
            .query_filtered::<Entity, With<ScrollPosition>>()
            .iter(world)
            .find(|area| inside(world, keys[0], *area))
            .expect("a scrolling body");
        rect(world, body)
    };
    tap(&mut app, KeyCode::Tab);
    for key in
        std::iter::repeat_n(KeyCode::ArrowDown, 29).chain(std::iter::repeat_n(KeyCode::ArrowUp, 29))
    {
        tap(&mut app, key);
        let focused = ringed(&mut app).expect("a ring");
        let shown = rect(app.world(), focused);
        assert!(
            shown.min.y >= view.min.y - 0.5 && shown.max.y <= view.max.y + 0.5,
            "{shown:?} is out of {view:?} after {key:?}"
        );
    }
    assert_eq!(ringed(&mut app), Some(keys[0]));
}

/// As when a narrower window puts a page's columns below each other.
#[test]
fn what_is_used_stays_in_view_when_its_area_changes() {
    for is_typed_in in [false, true] {
        let mut app = bare_menu();
        let mut keys = Vec::new();
        let mut panel = menu_chassis(ViewerUiPanel::PauseWindow, 300.0);
        panel.0.display = Display::Flex;
        panel.0.height = Val::Px(700.0);
        let panel = app.world_mut().spawn(panel).id();
        app.world_mut()
            .commands()
            .entity(panel)
            .with_children(|panel| {
                spawn_menu_body(panel, MenuScrollBody::Page(PauseScreen::Settings), |body| {
                    for _ in 0..20 {
                        keys.push(body.spawn((key_node(), HudKey::raised())).id());
                    }
                });
            });
        app.world_mut().resource_mut::<PauseMenuState>().screen = PauseScreen::Settings;
        app.update();
        app.update();
        let used = keys[18];
        if is_typed_in {
            click(&mut app, used);
            app.world_mut()
                .resource_mut::<TextEntry>()
                .begin(TextEntryTarget::PluginField, "ab");
        } else {
            go_to(&mut app, KeyCode::Tab, keys[0]);
            go_to(&mut app, KeyCode::ArrowDown, used);
        }
        for height in [200.0, 120.0, 400.0] {
            app.world_mut().get_mut::<Node>(panel).unwrap().height = Val::Px(height);
            for _ in 0..3 {
                app.update();
            }
            let world = app.world_mut();
            let body = world
                .query_filtered::<Entity, With<ScrollPosition>>()
                .iter(world)
                .find(|area| inside(world, used, *area))
                .expect("a scrolling body");
            let (shown, view) = (rect(world, used), rect(world, body));
            assert!(
                shown.min.y >= view.min.y - 0.5 && shown.max.y <= view.max.y + 0.5,
                "{shown:?} is out of {view:?} at {height}, typed in: {is_typed_in}"
            );
        }
    }
}

#[test]
fn flying_and_whatever_reads_the_keyboard_itself_keep_their_keys() {
    let mut app = bare_menu();
    let (_, keys) = column(&mut app, FocusRegion::page(), 0.0, 2);
    app.update();
    app.update();
    let all = [
        KeyCode::Tab,
        KeyCode::ArrowDown,
        KeyCode::Enter,
        KeyCode::Space,
        KeyCode::End,
    ];
    app.world_mut().resource_mut::<PauseMenuState>().paused = false;
    for key in all {
        tap(&mut app, key);
        assert_eq!(ringed(&mut app), None, "{key:?} while flying");
    }
    app.world_mut().resource_mut::<PauseMenuState>().paused = true;
    tap(&mut app, KeyCode::Tab);
    assert_eq!(ringed(&mut app), Some(keys[0]));

    app.world_mut().resource_mut::<Presses>().0.clear();
    app.world_mut().resource_mut::<WindowKeyboardFocus>().holder = Some("a window".into());
    app.update();
    for key in all {
        tap(&mut app, key);
        assert_eq!(ringed(&mut app), Some(keys[0]), "{key:?} into a window");
    }
    app.world_mut().resource_mut::<WindowKeyboardFocus>().holder = None;
    let slot = crate::BindingSlot {
        action: Action::ToggleHud,
        slot: 0,
    };
    for key in all {
        app.world_mut().resource_mut::<BindingEditor>().begin(slot);
        app.update();
        tap(&mut app, key);
        assert_eq!(ringed(&mut app), Some(keys[0]), "{key:?} being bound");
    }
    assert!(app.world().resource::<Presses>().0.is_empty());
}

#[test]
fn enter_opens_a_text_box_without_typing_and_tab_leaves_it() {
    let mut app = bare_menu();
    let (_, keys) = column(&mut app, FocusRegion::page(), 0.0, 2);
    app.world_mut()
        .entity_mut(keys[0])
        .insert(TextEntryBox(TextEntryTarget::PluginField));
    let well = keys[0];
    app.add_systems(
        Update,
        (move |buttons: Query<&Interaction, Changed<Interaction>>,
               mut entry: ResMut<TextEntry>| {
            if buttons.get(well) == Ok(&Interaction::Pressed) {
                entry.begin(TextEntryTarget::PluginField, "ab");
            }
        })
        .before(handle_text_entry_keyboard),
    );
    app.update();
    app.update();
    tap(&mut app, KeyCode::Tab);
    for key in [KeyCode::Enter, KeyCode::Space] {
        tap(&mut app, key);
        assert_eq!(
            app.world()
                .resource::<TextEntry>()
                .text(TextEntryTarget::PluginField),
            Some("ab"),
            "{key:?}"
        );
        for typed in [KeyCode::ArrowDown, KeyCode::End] {
            tap(&mut app, typed);
            assert_eq!(ringed(&mut app), Some(well), "{typed:?} is the text's");
        }
        tap(&mut app, KeyCode::Tab);
        assert_eq!(ringed(&mut app), Some(keys[1]));
        assert_eq!(
            app.world_mut()
                .resource_mut::<TextEntry>()
                .take_submitted(TextEntryTarget::PluginField)
                .as_deref(),
            Some("ab"),
            "Tab hands a form's text over"
        );
        assert!(!app.world().resource::<TextEntry>().is_active());
        tap_with_shift(&mut app, KeyCode::Tab);
    }
}

/// Enter on a page's key opens the page and leaves the focus on the list, so
/// the arrows go on to the next page. Right crosses to the page and Tab comes
/// back around.
#[test]
fn the_page_list_keeps_the_focus_while_it_opens_pages() {
    let mut app = layout_app(SIZE);
    with_keyboard(&mut app);
    app.init_resource::<crate::RenderResolutionSettings>()
        .init_resource::<crate::AudioSettings>()
        .init_resource::<crate::PlaybackSettings>()
        .init_resource::<crate::ViewSettings>()
        .init_resource::<crate::DownloadSettings>()
        .add_systems(
            Update,
            (handle_pause_menu_buttons, update_pause_panels)
                .chain()
                .after(note_presses),
        );
    app.update();
    app.update();
    for page in [PauseScreen::Settings, PauseScreen::Animations] {
        let key = page_key(&mut app, page);
        go_to(&mut app, KeyCode::ArrowDown, key);
        tap(&mut app, KeyCode::Enter);
        assert!(app.world().resource::<PauseMenuState>().shows(page));
        assert_eq!(ringed(&mut app), Some(key));

        tap(&mut app, KeyCode::ArrowRight);
        let control = ringed(&mut app).expect("the page has the focus");
        let node = {
            let world = app.world_mut();
            world
                .query::<(Entity, &ViewerUiPanel)>()
                .iter(world)
                .find_map(|(entity, panel)| {
                    same_panel(panel, &ViewerUiPanel::PausePage(page)).then_some(entity)
                })
                .unwrap()
        };
        assert!(inside(app.world(), control, node), "{page:?}");
        // Not with Left, which moves the slider General starts with.
        let general = page_key(&mut app, PauseScreen::Settings);
        go_to(&mut app, KeyCode::Tab, general);
    }

    app.world_mut().resource_mut::<PauseMenuState>().resume();
    app.update();
    app.update();
    assert_eq!(ringed(&mut app), None);
}

/// The key of `page` in the page list.
fn page_key(app: &mut App, page: PauseScreen) -> Entity {
    let world = app.world_mut();
    world
        .query_filtered::<(Entity, &ViewerUiButton), With<PageListKey>>()
        .iter(world)
        .find_map(|(entity, button)| {
            matches!(button, ViewerUiButton::PausePage(to) if *to == page).then_some(entity)
        })
        .unwrap()
}

/// The texts in `control`, to name it in a failure.
fn label(world: &World, control: Entity) -> String {
    let mut label = format!("{control}");
    let mut pending = vec![control];
    while let Some(node) = pending.pop() {
        if let Some(text) = world.get::<Text>(node) {
            label.push(' ');
            label.push_str(&text.0);
        }
        pending.extend(world.get::<Children>(node).into_iter().flatten());
    }
    label
}

/// Everything a page lets the mouse press can be reached by Tab, and shows
/// when it is.
#[test]
fn tab_reaches_every_control_of_every_page_and_shows_it() {
    for screen in SCREENS {
        let mut app = layout_app(UVec2::new(960, 600));
        with_keyboard(&mut app);
        {
            let mut menu = app.world_mut().resource_mut::<PauseMenuState>();
            menu.screen = match screen.panel {
                ViewerUiPanel::PausePage(page) => page,
                _ => PauseScreen::default(),
            };
            if same(&screen.panel, &ViewerUiPanel::Discover) {
                menu.paused = false;
                menu.discover_open = true;
            }
        }
        show(&mut app, screen.panel);
        // A question keeps the focus, so the page is gone through without one.
        let world = app.world_mut();
        let mut panels = world.query::<(&mut Node, &FocusRegion)>();
        for (mut node, region) in panels.iter_mut(world) {
            if *region == FocusRegion::dialog() {
                node.display = Display::None;
            }
        }
        app.update();
        app.update();

        let world = app.world_mut();
        let is_nested = |world: &World, entity: Entity| {
            let mut current = entity;
            while let Some(parent) = world.get::<ChildOf>(current) {
                current = parent.parent();
                if world.get::<OwnKeys>(current).is_some() {
                    return true;
                }
            }
            false
        };
        let mut expected: Vec<Entity> = world
            .query_filtered::<(
                Entity,
                &ComputedNode,
                &InheritedVisibility,
                Option<&HudKey>,
                Option<&MenuSlider>,
            ), With<Button>>()
            .iter(world)
            .filter(|(entity, node, visibility, key, slider)| {
                node.size().min_element() > 0.0
                    && visibility.get()
                    && !key.is_some_and(|key| key.disabled)
                    && !slider.is_some_and(|slider| slider.disabled)
                    && !is_nested(world, *entity)
            })
            .map(|(entity, ..)| entity)
            .collect();
        assert!(!expected.is_empty(), "{}", screen.name);
        let mut reached = Vec::new();
        loop {
            // One frame is enough to move, and pages have hundreds of keys.
            send(&mut app, KeyCode::Tab, ButtonState::Pressed, false);
            app.update();
            send(&mut app, KeyCode::Tab, ButtonState::Released, false);
            let focused = ringed(&mut app).unwrap_or_else(|| panic!("{}: no ring", screen.name));
            if reached.first() == Some(&focused) {
                break;
            }
            assert!(!reached.contains(&focused), "{}: Tab loops", screen.name);
            reached.push(focused);

            let world = app.world();
            let shown = rect(world, focused);
            let mut current = focused;
            while let Some(parent) = world.get::<ChildOf>(current) {
                current = parent.parent();
                let clips = world
                    .get::<Node>(current)
                    .is_some_and(|node| node.overflow.y == OverflowAxis::Scroll);
                if clips {
                    let view = rect(world, current);
                    assert!(
                        shown.height() > view.height()
                            || shown.min.y >= view.min.y - 1.0 && shown.max.y <= view.max.y + 1.0,
                        "{}: {shown:?} is focused out of {view:?}: {:?}",
                        screen.name,
                        label(world, focused),
                    );
                }
            }
        }
        reached.sort();
        expected.sort();
        let missed: Vec<_> = expected
            .iter()
            .filter(|entity| !reached.contains(entity))
            .map(|entity| label(app.world(), *entity))
            .collect();
        assert!(
            missed.is_empty(),
            "{}: never reached {missed:?}",
            screen.name
        );
    }
}

/// What was picked from the option list.
#[derive(Resource, Default)]
struct Picked(Option<String>);

#[test]
fn an_option_list_is_picked_from_with_the_arrows_and_typing() {
    let mut app = layout_app(SIZE);
    with_keyboard(&mut app);
    app.add_plugins(ComboboxPlugin)
        .init_resource::<Picked>()
        .add_systems(
            Update,
            (|buttons: ButtonInteractionQuery,
              mut combo: ResMut<MenuCombobox>,
              mut picked: ResMut<Picked>| {
                for (interaction, button) in &buttons {
                    match (interaction, *button) {
                        (Interaction::Pressed, ViewerUiButton::SourceTypeOpen) => {
                            let options: Vec<_> = (0..30)
                                .map(|index| ControlOption {
                                    label: format!("Option {index}"),
                                    value: format!("v{index}"),
                                    detail: None,
                                })
                                .collect();
                            combo.toggle(
                                ComboOwner::SourceType,
                                ComboChoices {
                                    selected: "v3".into(),
                                    options,
                                    ..default()
                                },
                            );
                        }
                        (Interaction::Pressed, ViewerUiButton::MenuComboOption(row)) => {
                            picked.0 = combo.pick(row).map(|(_, value)| value);
                        }
                        _ => {}
                    }
                }
            })
            .before(crate::handle_start_menu_buttons)
            .before(crate::choice_control::handle_menu_combobox_input)
            .before(update_typing_focus),
        );
    app.world_mut().spawn((
        Window {
            resolution: bevy::window::WindowResolution::new(SIZE.x, SIZE.y),
            ..default()
        },
        bevy::window::PrimaryWindow,
    ));
    app.world_mut()
        .commands()
        .spawn(Node::default())
        .with_children(crate::choice_control::spawn_menu_combobox);
    app.world_mut().resource_mut::<PauseMenuState>().screen = PauseScreen::CatalogOptions;
    show(
        &mut app,
        ViewerUiPanel::PausePage(PauseScreen::CatalogOptions),
    );

    let trigger = button(&mut app, ViewerUiButton::SourceTypeOpen);
    // The form shows its list key only once it knows what to offer.
    let world = app.world_mut();
    let mut part = Some(trigger);
    while let Some(node) = part {
        if let Some(mut node) = world.get_mut::<Node>(node) {
            node.display = Display::Flex;
        }
        part = world.get::<ChildOf>(node).map(ChildOf::parent);
    }
    app.update();
    go_to(&mut app, KeyCode::Tab, trigger);
    let row_text = |app: &mut App| {
        let row = ringed(app).expect("a row has the ring");
        let world = app.world_mut();
        let Some(&ViewerUiButton::MenuComboOption(index)) = world.get(row) else {
            panic!("the ring is on a row");
        };
        world
            .query::<(&ViewerUiText, &Text)>()
            .iter(world)
            .find_map(|(kind, text)| {
                matches!(kind, ViewerUiText::MenuComboOption(at) if *at == index)
                    .then(|| text.0.clone())
            })
            .unwrap()
    };

    tap(&mut app, KeyCode::Enter);
    assert!(app.world().resource::<MenuCombobox>().is_open());
    assert_eq!(row_text(&mut app), "Option 3", "it opens at the selection");
    for index in 4..25 {
        tap(&mut app, KeyCode::ArrowDown);
        assert_eq!(row_text(&mut app), format!("Option {index}"));
    }
    tap(&mut app, KeyCode::ArrowUp);
    tap(&mut app, KeyCode::Enter);
    assert_eq!(
        app.world_mut().resource_mut::<Picked>().0.take().as_deref(),
        Some("v23")
    );
    assert!(!app.world().resource::<MenuCombobox>().is_open());
    assert_eq!(ringed(&mut app), Some(trigger));

    // Typing narrows the list, and Enter takes the first match.
    tap(&mut app, KeyCode::Space);
    app.world_mut().write_message(KeyboardInput {
        key_code: KeyCode::Digit2,
        logical_key: Key::Character("29".into()),
        state: ButtonState::Pressed,
        text: Some("29".into()),
        repeat: false,
        window: Entity::PLACEHOLDER,
    });
    app.update();
    app.update();
    assert_eq!(row_text(&mut app), "Option 29");
    tap(&mut app, KeyCode::Enter);
    assert_eq!(
        app.world_mut().resource_mut::<Picked>().0.take().as_deref(),
        Some("v29")
    );

    // Tab closes it, picks nothing and goes on.
    tap(&mut app, KeyCode::Enter);
    tap(&mut app, KeyCode::Tab);
    assert!(!app.world().resource::<MenuCombobox>().is_open());
    assert_eq!(app.world().resource::<Picked>().0, None);
    assert!(ringed(&mut app).is_some_and(|control| control != trigger));
}

#[test]
fn discover_keeps_its_arrows_until_tab_and_gets_them_back() {
    #[derive(Resource, Default)]
    struct Turned(usize);
    let mut app = bare_menu();
    {
        let mut menu = app.world_mut().resource_mut::<PauseMenuState>();
        menu.paused = false;
        menu.discover_open = true;
    }
    app.init_resource::<Turned>().add_systems(
        Update,
        |input: ControlInput, mut turned: ResMut<Turned>| {
            if input.just_pressed(Action::DiscoverRotateDown)
                || input.just_pressed(Action::DiscoverToggleSelect)
            {
                turned.0 += 1;
            }
        },
    );
    let (_, keys) = column(&mut app, FocusRegion::page().keeping_arrows(), 0.0, 2);
    app.update();
    app.update();
    tap(&mut app, KeyCode::ArrowDown);
    tap(&mut app, KeyCode::Space);
    assert_eq!(ringed(&mut app), None);
    assert_eq!(app.world().resource::<Turned>().0, 2);

    tap(&mut app, KeyCode::Tab);
    tap(&mut app, KeyCode::ArrowDown);
    tap(&mut app, KeyCode::Space);
    assert_eq!(ringed(&mut app), Some(keys[1]));
    assert_eq!(app.world().resource::<Turned>().0, 2);
    assert_eq!(app.world().resource::<Presses>().0, [keys[1]]);

    assert!(app.world_mut().resource_mut::<MenuFocus>().leave());
    app.update();
    tap(&mut app, KeyCode::ArrowDown);
    assert_eq!(app.world().resource::<Turned>().0, 3);
}

/// Discover opened with Enter from the page list has its own keys at once.
#[test]
fn discover_opened_from_the_page_list_has_its_arrows() {
    use crate::discovery_panel::{Action as Discover, DiscoveryWorkspace, Panel};

    #[derive(Resource, Default)]
    struct Turned(usize);
    let mut app = layout_app(SIZE);
    with_keyboard(&mut app);
    let mut panel = Panel {
        pending: 1,
        ..default()
    };
    panel.offer.crawlers.push(spatial_api::CrawlerOffer {
        generation: (1, 1),
        plugin_id: "gallery".into(),
        label: "Gallery".into(),
    });
    app.insert_resource(panel)
        .init_resource::<Turned>()
        .init_resource::<crate::DiscoverInWorld>()
        .add_systems(
            Update,
            (
                crate::discovery_panel::input,
                update_pause_panels,
                |input: ControlInput, mut turned: ResMut<Turned>| {
                    if input.just_pressed(Action::DiscoverFocusRight) {
                        turned.0 += 1;
                    }
                },
            )
                .chain(),
        );
    app.update();
    app.update();
    let world = app.world_mut();
    let discover = world
        .query_filtered::<(Entity, &ViewerUiButton), With<PageListKey>>()
        .iter(world)
        .find_map(|(entity, button)| {
            matches!(button, ViewerUiButton::Discover(Discover::Open)).then_some(entity)
        })
        .unwrap();
    go_to(&mut app, KeyCode::ArrowDown, discover);
    tap(&mut app, KeyCode::Enter);
    assert!(app.world().resource::<PauseMenuState>().discovering());
    let workspace = app.world().resource::<Panel>().workspace;
    assert_eq!(workspace, DiscoveryWorkspace::Review);

    tap(&mut app, KeyCode::ArrowRight);
    assert_eq!(app.world().resource::<Turned>().0, 1);
}

/// A page whose first control is a box for `target`, holding "ab", with the
/// ring on it.
fn page_with_box(target: TextEntryTarget) -> (App, Vec<Entity>) {
    let mut app = bare_menu();
    let (_, keys) = column(&mut app, FocusRegion::page(), 0.0, 2);
    let well = keys[0];
    app.world_mut()
        .entity_mut(well)
        .insert(TextEntryBox(target));
    app.add_systems(
        Update,
        (move |buttons: Query<&Interaction, Changed<Interaction>>,
               mut entry: ResMut<TextEntry>| {
            if buttons.get(well) == Ok(&Interaction::Pressed) && !entry.is_active() {
                entry.begin(target, "ab");
            }
        })
        .before(handle_text_entry_keyboard),
    );
    app.update();
    app.update();
    tap(&mut app, KeyCode::Tab);
    assert_eq!(ringed(&mut app), Some(well));
    (app, keys)
}

fn is_editing(app: &App) -> bool {
    app.world().resource::<TextEntry>().is_active()
}

fn submitted(app: &mut App, target: TextEntryTarget) -> Option<String> {
    app.world_mut()
        .resource_mut::<TextEntry>()
        .take_submitted(target)
}

#[test]
fn an_enter_held_on_a_box_opens_it_and_starts_nothing() {
    for target in [
        TextEntryTarget::SessionCommand,
        TextEntryTarget::DiscoveryQuery,
    ] {
        let (mut app, _) = page_with_box(target);
        send(&mut app, KeyCode::Enter, ButtonState::Pressed, false);
        app.update();
        for _ in 0..5 {
            send(&mut app, KeyCode::Enter, ButtonState::Pressed, true);
            app.update();
        }
        send(&mut app, KeyCode::Enter, ButtonState::Released, false);
        app.update();
        assert!(is_editing(&app), "{target:?}");
        assert_eq!(submitted(&mut app, target), None, "{target:?}");
        tap(&mut app, KeyCode::Enter);
        assert_eq!(submitted(&mut app, target).as_deref(), Some("ab"));
    }
}

#[test]
fn a_letter_and_tab_in_one_frame_are_typed_and_then_leave() {
    /// Everything the box ever held.
    #[derive(Resource, Default)]
    struct Draft(String);
    let target = TextEntryTarget::SourceField;
    let (mut app, keys) = page_with_box(target);
    app.init_resource::<Draft>().add_systems(
        Update,
        (move |entry: Res<TextEntry>, mut draft: ResMut<Draft>| {
            if let Some(text) = entry.text(target) {
                draft.0 = text.to_owned();
            }
        })
        .after(handle_text_entry_keyboard),
    );
    tap(&mut app, KeyCode::Enter);
    for key in [KeyCode::KeyX, KeyCode::Tab] {
        send(&mut app, key, ButtonState::Pressed, false);
        send(&mut app, key, ButtonState::Released, false);
    }
    for _ in 0..3 {
        app.update();
    }
    assert_eq!(app.world().resource::<Draft>().0, "abx");
    assert_eq!(ringed(&mut app), Some(keys[1]));
    assert!(!is_editing(&app));
    assert_eq!(submitted(&mut app, target), None, "only Enter submits");
}

/// How often the pause key and the controls key were pressed.
#[derive(Resource, Default)]
struct Shortcuts {
    pause: usize,
    controls: usize,
}

/// Leaves the menu on the pause key, as the viewer does.
fn with_shortcuts(app: &mut App) {
    app.init_resource::<Shortcuts>().add_systems(
        Update,
        (|input: ControlInput,
          mut count: ResMut<Shortcuts>,
          mut entry: ResMut<TextEntry>,
          mut menu: ResMut<PauseMenuState>| {
            if input.just_pressed(Action::ShowControls) {
                count.controls += 1;
            }
            if input.just_pressed(Action::PauseMenu) {
                count.pause += 1;
                if entry.is_active() {
                    entry.cancel();
                } else {
                    menu.resume();
                }
            }
        })
        .after(update_typing_focus),
    );
}

#[test]
fn keys_of_one_frame_act_in_the_order_they_came() {
    let mut app = bare_menu();
    with_shortcuts(&mut app);
    let (_, keys) = column(&mut app, FocusRegion::page(), 0.0, 1);
    app.update();
    app.update();
    let both = |app: &mut App, order: [KeyCode; 2]| {
        app.world_mut().resource_mut::<PauseMenuState>().paused = true;
        tap(app, KeyCode::Tab);
        app.world_mut().resource_mut::<Presses>().0.clear();
        for key in order {
            send(app, key, ButtonState::Pressed, false);
        }
        app.update();
        let is_open = app.world().resource::<PauseMenuState>().paused;
        for key in order {
            send(app, key, ButtonState::Released, false);
        }
        for _ in 0..3 {
            app.update();
        }
        assert!(!app.world().resource::<PauseMenuState>().paused);
        (
            is_open,
            std::mem::take(&mut app.world_mut().resource_mut::<Presses>().0),
        )
    };
    assert_eq!(
        both(&mut app, [KeyCode::Escape, KeyCode::Enter]),
        (false, vec![]),
        "the menu was left before Enter"
    );
    assert_eq!(
        both(&mut app, [KeyCode::Enter, KeyCode::Escape]),
        (true, vec![keys[0]]),
        "Enter pressed the key before the menu was left"
    );
}

#[test]
fn a_dialog_that_arrives_with_enter_stops_no_later_press() {
    let mut app = bare_menu();
    let (_, page) = column(&mut app, FocusRegion::page(), 0.0, 1);
    let (dialog, answers) = column(&mut app, FocusRegion::dialog(), 200.0, 2);
    app.world_mut().entity_mut(answers[1]).insert(SafeAnswer);
    app.world_mut().get_mut::<Node>(dialog).unwrap().display = Display::None;
    app.update();
    app.update();
    tap(&mut app, KeyCode::Tab);

    // The host's answer opens it in the frame Enter goes down.
    app.add_systems(
        Update,
        move |mut nodes: Query<&mut Node>, mut is_done: Local<bool>| {
            if !std::mem::replace(&mut *is_done, true) {
                nodes.get_mut(dialog).unwrap().display = Display::Flex;
            }
        },
    );
    send(&mut app, KeyCode::Enter, ButtonState::Pressed, false);
    app.update();
    assert_eq!(
        app.world().resource::<Presses>().0,
        [page[0]],
        "pressed at once"
    );
    for _ in 0..4 {
        send(&mut app, KeyCode::Enter, ButtonState::Pressed, true);
        app.update();
    }
    assert_eq!(
        app.world().resource::<Presses>().0,
        [page[0]],
        "and only then"
    );
    assert_eq!(ringed(&mut app), Some(answers[1]));
}

#[test]
fn a_menu_key_bound_to_pause_or_the_controls_does_only_that() {
    let mut app = bare_menu();
    with_shortcuts(&mut app);
    let (_, keys) = column(&mut app, FocusRegion::page(), 0.0, 3);
    app.update();
    app.update();
    let bind = |app: &mut App, action, key| {
        app.world_mut()
            .resource_mut::<ControlBindings>()
            .set_slot(action, 1, Some(Chord::plain(Input::Key(key))))
            .unwrap();
    };
    tap(&mut app, KeyCode::ArrowDown);
    bind(&mut app, Action::ShowControls, KeyCode::Enter);
    tap(&mut app, KeyCode::Enter);
    assert_eq!(app.world().resource::<Shortcuts>().controls, 1);
    assert!(app.world().resource::<Presses>().0.is_empty());
    tap(&mut app, KeyCode::Space);
    assert_eq!(app.world().resource::<Presses>().0, [keys[0]]);

    bind(&mut app, Action::PauseMenu, KeyCode::ArrowDown);
    app.update();
    send(&mut app, KeyCode::ArrowDown, ButtonState::Pressed, false);
    app.update();
    let world = app.world();
    assert_eq!(world.resource::<Shortcuts>().pause, 1);
    assert!(!world.resource::<PauseMenuState>().paused);
    assert!(
        !world.resource::<MenuFocus>().shows(keys[1]),
        "the focus stayed where it was"
    );
}

#[test]
fn a_space_bound_to_pause_is_still_typed() {
    let target = TextEntryTarget::SourceField;
    let (mut app, _) = page_with_box(target);
    with_shortcuts(&mut app);
    tap(&mut app, KeyCode::Enter);
    app.world_mut()
        .resource_mut::<ControlBindings>()
        .set_slot(
            Action::PauseMenu,
            1,
            Some(Chord::plain(Input::Key(KeyCode::Space))),
        )
        .unwrap();
    tap(&mut app, KeyCode::Space);
    let entry = app.world().resource::<TextEntry>();
    assert_eq!(entry.text(target), Some("ab "));
    assert_eq!(app.world().resource::<Shortcuts>().pause, 0);
}

#[test]
fn no_key_moves_or_presses_while_the_button_holds_something() {
    let mut app = bare_menu();
    let (_, keys) = column(&mut app, FocusRegion::page(), 0.0, 3);
    app.update();
    app.update();
    tap(&mut app, KeyCode::Tab);
    app.insert_resource(HoldsButton);
    app.update();
    for key in [
        KeyCode::Tab,
        KeyCode::Enter,
        KeyCode::ArrowDown,
        KeyCode::Space,
    ] {
        tap(&mut app, key);
        assert_eq!(ringed(&mut app), None, "{key:?}");
    }
    // Still down when the button is let go, it goes on doing nothing.
    send(&mut app, KeyCode::Tab, ButtonState::Pressed, false);
    app.update();
    app.world_mut().remove_resource::<HoldsButton>();
    for _ in 0..3 {
        app.update();
        send(&mut app, KeyCode::Tab, ButtonState::Pressed, true);
    }
    app.update();
    assert_eq!(ringed(&mut app), None);
    assert!(app.world().resource::<Presses>().0.is_empty());
    send(&mut app, KeyCode::Tab, ButtonState::Released, false);
    tap(&mut app, KeyCode::Tab);
    assert_eq!(ringed(&mut app), Some(keys[1]));
}

#[test]
fn a_letter_held_when_a_box_closes_flies_nowhere() {
    #[derive(Resource, Default)]
    struct Moved(bool);
    let (mut app, _) = page_with_box(TextEntryTarget::SourceField);
    app.init_resource::<Moved>().add_systems(
        Update,
        (|input: ControlInput, mut moved: ResMut<Moved>| {
            moved.0 |= input.pressed(Action::MoveForward);
        })
        .after(update_typing_focus),
    );
    app.world_mut()
        .resource_mut::<ControlBindings>()
        .set_slot(
            Action::MoveForward,
            0,
            Some(Chord::plain(Input::Key(KeyCode::KeyX))),
        )
        .unwrap();
    tap(&mut app, KeyCode::Enter);
    send(&mut app, KeyCode::KeyX, ButtonState::Pressed, false);
    app.update();
    app.world_mut().resource_mut::<TextEntry>().cancel();
    app.world_mut().resource_mut::<PauseMenuState>().resume();
    for _ in 0..3 {
        app.update();
    }
    assert!(!app.world().resource::<Moved>().0);
    send(&mut app, KeyCode::KeyX, ButtonState::Released, false);
    app.update();
    send(&mut app, KeyCode::KeyX, ButtonState::Pressed, false);
    app.update();
    assert!(app.world().resource::<Moved>().0, "pressed anew, it flies");
}

#[test]
fn a_dialog_that_names_no_safe_answer_takes_no_blind_enter() {
    let mut app = bare_menu();
    let (_, page) = column(&mut app, FocusRegion::page(), 0.0, 1);
    let (dialog, answers) = column(&mut app, FocusRegion::dialog(), 200.0, 2);
    app.world_mut().get_mut::<Node>(dialog).unwrap().display = Display::None;
    app.update();
    app.update();
    tap(&mut app, KeyCode::Tab);
    assert_eq!(ringed(&mut app), Some(page[0]));
    app.world_mut().get_mut::<Node>(dialog).unwrap().display = Display::Flex;
    app.update();
    app.update();
    tap(&mut app, KeyCode::Enter);
    tap(&mut app, KeyCode::Space);
    assert!(app.world().resource::<Presses>().0.is_empty());
    tap(&mut app, KeyCode::Tab);
    assert_eq!(ringed(&mut app), Some(answers[0]));
}

#[test]
fn every_dialog_names_its_safe_answer() {
    let mut app = layout_app(SIZE);
    let world = app.world_mut();
    let dialogs: Vec<Entity> = world
        .query::<(Entity, &FocusRegion)>()
        .iter(world)
        .filter(|(_, region)| region.is_dialog())
        .map(|(entity, _)| entity)
        .collect();
    assert!(dialogs.len() >= 4, "the menu's dialogs");
    let safe: Vec<Entity> = world
        .query_filtered::<Entity, With<SafeAnswer>>()
        .iter(world)
        .collect();
    for dialog in dialogs {
        let count = safe
            .iter()
            .filter(|answer| inside(world, **answer, dialog))
            .count();
        assert_eq!(count, 1, "{}", label(world, dialog));
    }
}

#[test]
fn enter_on_a_control_scrolled_away_only_brings_it_back() {
    let mut app = bare_menu();
    let mut keys = Vec::new();
    let body = app
        .world_mut()
        .spawn((
            Node {
                width: Val::Px(200.0),
                height: Val::Px(100.0),
                flex_direction: FlexDirection::Column,
                overflow: Overflow::scroll_y(),
                ..default()
            },
            FocusRegion::page(),
        ))
        .with_children(|column| {
            for _ in 0..12 {
                keys.push(column.spawn((key_node(), HudKey::raised())).id());
            }
        })
        .id();
    app.update();
    app.update();
    tap(&mut app, KeyCode::Tab);
    for key in [KeyCode::Enter, KeyCode::Space] {
        app.world_mut().resource_mut::<Presses>().0.clear();
        app.world_mut().get_mut::<ScrollPosition>(body).unwrap().y = 150.0;
        app.update();
        tap(&mut app, key);
        let world = app.world();
        assert!(world.resource::<Presses>().0.is_empty(), "{key:?}");
        assert_eq!(world.get::<ScrollPosition>(body).unwrap().y, 0.0);
        tap(&mut app, key);
        assert_eq!(app.world().resource::<Presses>().0, [keys[0]], "{key:?}");
    }
}

#[test]
fn a_control_off_for_a_moment_keeps_the_focus_and_takes_no_press() {
    let mut app = bare_menu();
    let (_, keys) = column(&mut app, FocusRegion::page(), 0.0, 3);
    app.update();
    app.update();
    tap(&mut app, KeyCode::ArrowDown);
    app.world_mut().entity_mut(keys[0]).insert((
        HudKey::raised().with_disabled(true),
        crate::focus::BrieflyOff,
    ));
    app.update();
    tap(&mut app, KeyCode::Enter);
    assert_eq!(ringed(&mut app), Some(keys[0]));
    assert!(app.world().resource::<Presses>().0.is_empty());
    app.world_mut()
        .entity_mut(keys[0])
        .insert(HudKey::raised())
        .remove::<crate::focus::BrieflyOff>();
    tap(&mut app, KeyCode::Enter);
    assert_eq!(app.world().resource::<Presses>().0, [keys[0]]);
}

/// The actions pressed in the last frame.
#[derive(Resource, Default)]
struct Read(Vec<Action>);

fn read_actions(input: ControlInput, mut read: ResMut<Read>) {
    let all = Action::ALL.iter().copied();
    read.0 = all.filter(|&action| input.just_pressed(action)).collect();
}

/// The actions `key` is read as while `held` are down.
fn actions_of(app: &mut App, held: &[KeyCode], key: KeyCode) -> Vec<Action> {
    for &modifier in held {
        send(app, modifier, ButtonState::Pressed, false);
    }
    send(app, key, ButtonState::Pressed, false);
    app.update();
    let read = std::mem::take(&mut app.world_mut().resource_mut::<Read>().0);
    for &key in held.iter().chain([&key]) {
        send(app, key, ButtonState::Released, false);
    }
    app.update();
    read
}

/// The scene, with nothing open in it.
fn scene() -> App {
    let mut app = bare_menu();
    app.world_mut().resource_mut::<PauseMenuState>().paused = false;
    app.init_resource::<Read>()
        .add_systems(Update, read_actions.before(handle_text_entry_keyboard));
    app.update();
    app
}

/// A panel's key still closes the box it opened, and the controls sheet opens
/// from one, unless the press belongs to the text: AltGr is Ctrl+Alt on some
/// keyboards.
#[test]
fn a_panel_key_answers_while_typing_only_if_it_types_nothing() {
    use KeyCode::{AltLeft, AltRight, ControlLeft};
    let none = Modifiers::NONE;
    let alt = none.with(Modifier::Alt);
    let ctrl = none.with(Modifier::Ctrl);
    let ctrl_alt = ctrl.with(Modifier::Alt);
    let cases: [(Action, Modifiers, KeyCode, &[KeyCode], bool); 17] = [
        (
            Action::ToggleSearch,
            ctrl,
            KeyCode::KeyF,
            &[ControlLeft, AltRight],
            false,
        ),
        (
            Action::ToggleSearch,
            ctrl,
            KeyCode::KeyF,
            &[ControlLeft],
            true,
        ),
        (
            Action::ToggleDiscover,
            ctrl,
            KeyCode::KeyI,
            &[ControlLeft],
            true,
        ),
        (
            Action::ToggleSources,
            ctrl,
            KeyCode::KeyO,
            &[ControlLeft],
            true,
        ),
        (
            Action::ToggleBillboards,
            ctrl,
            KeyCode::KeyB,
            &[ControlLeft],
            true,
        ),
        (
            Action::ToggleFolders,
            ctrl,
            KeyCode::KeyG,
            &[ControlLeft],
            true,
        ),
        (Action::ShowControls, none, KeyCode::F1, &[], true),
        (Action::ShowControls, none, KeyCode::KeyJ, &[], false),
        (Action::ToggleSearch, none, KeyCode::F8, &[], true),
        (Action::ToggleSearch, none, KeyCode::PageUp, &[], true),
        (Action::ToggleSearch, none, KeyCode::KeyJ, &[], false),
        (Action::ToggleSearch, none, KeyCode::Home, &[], false),
        (Action::ToggleSearch, none, KeyCode::Backspace, &[], false),
        (Action::ToggleSearch, alt, KeyCode::KeyJ, &[AltLeft], true),
        (Action::ToggleSearch, alt, KeyCode::KeyJ, &[AltRight], false),
        (
            Action::ToggleSearch,
            ctrl_alt,
            KeyCode::KeyJ,
            &[ControlLeft, AltRight],
            false,
        ),
        (
            Action::ToggleSearch,
            ctrl_alt,
            KeyCode::F8,
            &[ControlLeft, AltRight],
            true,
        ),
    ];
    let target = TextEntryTarget::Search;
    let mut app = scene();
    for (action, modifiers, key, held, expected) in cases {
        let chord = Chord {
            modifiers,
            ..Chord::plain(Input::Key(key))
        };
        let mut bindings = ControlBindings::default();
        bindings.set_slot(action, 0, Some(chord)).unwrap();
        app.insert_resource(bindings);
        for is_typing in [true, false] {
            let mut entry = app.world_mut().resource_mut::<TextEntry>();
            if is_typing {
                entry.begin(target, "ab");
            } else {
                entry.cancel();
            }
            let case = format!("{action:?} {} {held:?}, typing: {is_typing}", chord.name());
            let read = actions_of(&mut app, held, key);
            assert_eq!(read.contains(&action), expected || !is_typing, "{case}");
            if is_typing && expected {
                let entry = app.world().resource::<TextEntry>();
                assert_eq!(entry.text(target), Some("ab"), "{case}");
            }
        }
    }
}

#[test]
fn a_panel_key_leaves_the_bare_key_and_a_window_alone() {
    let mut app = scene();
    let ctrl = [KeyCode::ControlLeft];
    for (key, action) in [
        (KeyCode::KeyF, Action::ToggleSearch),
        (KeyCode::KeyI, Action::ToggleDiscover),
        (KeyCode::KeyO, Action::ToggleSources),
        (KeyCode::KeyB, Action::ToggleBillboards),
        (KeyCode::KeyG, Action::ToggleFolders),
    ] {
        for _ in 0..2 {
            let read = actions_of(&mut app, &ctrl, key);
            assert!(read.contains(&action));
            assert!(!read.contains(&Action::FitAll), "not a double-tapped F");
        }
        assert!(!actions_of(&mut app, &[], key).contains(&action), "{key:?}");
        app.world_mut().resource_mut::<WindowKeyboardFocus>().holder = Some("a window".into());
        assert_eq!(actions_of(&mut app, &ctrl, key), [], "{key:?}");
        app.world_mut().resource_mut::<WindowKeyboardFocus>().holder = None;
    }
}

#[test]
fn a_held_arrow_stops_where_a_dialog_opens() {
    let mut app = bare_menu();
    let (_, list) = column(&mut app, FocusRegion::list(), 0.0, 1);
    let (_, page) = column(&mut app, FocusRegion::page(), 200.0, 3);
    let (dialog, answers) = column(&mut app, FocusRegion::dialog(), 400.0, 2);
    app.world_mut().entity_mut(answers[1]).insert(SafeAnswer);
    let show = |app: &mut App, open: bool| {
        app.world_mut().get_mut::<Node>(dialog).unwrap().display = crate::display_if(open);
        app.update();
        app.update();
    };
    let repeat = |app: &mut App, key: KeyCode| {
        for _ in 0..3 {
            send(app, key, ButtonState::Pressed, true);
            app.update();
        }
    };
    show(&mut app, false);
    send(&mut app, KeyCode::Tab, ButtonState::Pressed, false);
    app.update();
    assert_eq!(ringed(&mut app), Some(list[0]));
    repeat(&mut app, KeyCode::Tab);
    send(&mut app, KeyCode::Tab, ButtonState::Released, false);
    assert_eq!(ringed(&mut app), Some(page[2]), "held, it crosses regions");

    send(&mut app, KeyCode::ArrowUp, ButtonState::Pressed, false);
    app.update();
    assert_eq!(ringed(&mut app), Some(page[1]));
    show(&mut app, true);
    repeat(&mut app, KeyCode::ArrowUp);
    assert_eq!(ringed(&mut app), Some(answers[1]), "the safe answer");
    show(&mut app, false);
    repeat(&mut app, KeyCode::ArrowUp);
    assert_eq!(ringed(&mut app), Some(page[1]), "nor does it go on after");
    send(&mut app, KeyCode::ArrowUp, ButtonState::Released, false);
    tap(&mut app, KeyCode::ArrowUp);
    assert_eq!(ringed(&mut app), Some(page[0]));
}

/// Whether the camera would fly on, and faster.
#[derive(Resource, Default, Debug, PartialEq)]
struct Flies {
    forward: bool,
    faster: bool,
}

fn note_flight(input: ControlInput, mut flies: ResMut<Flies>) {
    *flies = Flies {
        forward: input.pressed(Action::MoveForward),
        faster: input.pressed(Action::MoveFaster),
    };
}

#[test]
fn a_key_held_when_a_menu_a_plugin_or_a_window_lets_go_flies_nowhere() {
    let hold = |app: &mut App, holder: usize, on: bool| {
        let world = app.world_mut();
        let name = on.then(|| "holder".to_owned());
        match holder {
            0 => world.resource_mut::<PauseMenuState>().paused = on,
            1 => world.resource_mut::<PluginKeyboardFocus>().holder = name,
            _ => world.resource_mut::<WindowKeyboardFocus>().holder = name,
        }
    };
    let mut app = scene();
    app.init_resource::<Flies>()
        .add_systems(Update, note_flight.after(update_typing_focus));
    let by_ctrl = Chord::plain(Input::Modifier(Modifier::Ctrl));
    app.world_mut()
        .resource_mut::<ControlBindings>()
        .set_slot(Action::MoveForward, 1, Some(by_ctrl))
        .unwrap();
    let flies = |app: &mut App| {
        app.update();
        app.update();
        std::mem::take(&mut *app.world_mut().resource_mut::<Flies>())
    };
    for holder in 0..3 {
        for key in [KeyCode::KeyW, KeyCode::ControlLeft] {
            let case = format!("{key:?} into {holder}");
            hold(&mut app, holder, true);
            app.update();
            for key in [key, KeyCode::ShiftLeft] {
                send(&mut app, key, ButtonState::Pressed, false);
            }
            assert_eq!(flies(&mut app), Flies::default(), "{case}");
            hold(&mut app, holder, false);
            let faster = Flies {
                faster: true,
                ..default()
            };
            assert_eq!(flies(&mut app), faster, "{case}: Shift is for later keys");
            send(&mut app, KeyCode::ShiftLeft, ButtonState::Released, false);
            send(&mut app, key, ButtonState::Released, false);
            app.update();

            send(&mut app, key, ButtonState::Pressed, false);
            assert!(flies(&mut app).forward, "{case}: pressed anew");
            hold(&mut app, holder, true);
            assert!(!flies(&mut app).forward, "{case}: interrupted");
            hold(&mut app, holder, false);
            assert!(flies(&mut app).forward, "{case}: still the scene's");
            send(&mut app, key, ButtonState::Released, false);
            app.update();
        }
    }
    // The first the viewer sees of a key held as its window gets the keyboard.
    send(&mut app, KeyCode::KeyW, ButtonState::Pressed, true);
    assert!(!flies(&mut app).forward);
}

#[test]
fn an_escape_right_after_one_that_ends_a_recording_pauses() {
    let mut app = bare_menu();
    with_shortcuts(&mut app);
    let slot = crate::BindingSlot {
        action: Action::ToggleHud,
        slot: 0,
    };
    app.world_mut().resource_mut::<BindingEditor>().begin(slot);
    app.update();
    app.update();
    let pauses = |app: &App| app.world().resource::<Shortcuts>().pause;
    send(&mut app, KeyCode::Escape, ButtonState::Pressed, false);
    app.update();
    let editor = app.world().resource::<BindingEditor>();
    assert!(editor.capturing().is_none());
    assert_eq!(pauses(&app), 0, "the first only ends the recording");
    send(&mut app, KeyCode::Escape, ButtonState::Released, false);
    send(&mut app, KeyCode::Escape, ButtonState::Pressed, false);
    app.update();
    assert_eq!(pauses(&app), 1);
}

#[test]
fn a_letter_is_read_with_what_was_held_when_it_was_pressed() {
    let target = TextEntryTarget::SourceField;
    let (mut app, _) = page_with_box(target);
    tap(&mut app, KeyCode::Enter);
    send(&mut app, KeyCode::KeyX, ButtonState::Pressed, false);
    send(&mut app, KeyCode::KeyX, ButtonState::Released, false);
    send(&mut app, KeyCode::ControlLeft, ButtonState::Pressed, false);
    app.update();
    let text = |app: &App| {
        let entry = app.world().resource::<TextEntry>();
        entry.text(target).map(str::to_owned)
    };
    assert_eq!(text(&app).as_deref(), Some("abx"));
    // Ctrl is still down, and lets go in the frame of the next letter.
    send(&mut app, KeyCode::KeyX, ButtonState::Pressed, false);
    send(&mut app, KeyCode::KeyX, ButtonState::Released, false);
    send(&mut app, KeyCode::ControlLeft, ButtonState::Released, false);
    app.update();
    assert_eq!(text(&app).as_deref(), Some("abx"), "Ctrl+X");

    let mut app = scene();
    send(&mut app, KeyCode::KeyZ, ButtonState::Pressed, false);
    send(&mut app, KeyCode::ControlLeft, ButtonState::Pressed, false);
    for _ in 0..2 {
        app.update();
        assert!(!app.world().resource::<Read>().0.contains(&Action::Undo));
    }
}

#[test]
fn a_dialog_the_pointer_opened_shows_what_enter_presses() {
    for keeps_arrows in [false, true] {
        let mut app = bare_menu();
        let (_, page) = column(&mut app, FocusRegion::page(), 0.0, 1);
        let region = if keeps_arrows {
            FocusRegion::dialog().keeping_arrows()
        } else {
            FocusRegion::dialog()
        };
        let (dialog, answers) = column(&mut app, region, 200.0, 2);
        app.world_mut().entity_mut(answers[1]).insert(SafeAnswer);
        app.world_mut().get_mut::<Node>(dialog).unwrap().display = Display::None;
        app.update();
        app.update();
        click(&mut app, page[0]);
        assert_eq!(ringed(&mut app), None);
        app.world_mut().get_mut::<Node>(dialog).unwrap().display = Display::Flex;
        app.update();
        app.update();
        app.world_mut().resource_mut::<Presses>().0.clear();
        let shown = ringed(&mut app);
        tap(&mut app, KeyCode::Enter);
        // One with uses of its own for Enter presses nothing, and shows none.
        let expected = (!keeps_arrows).then_some(answers[1]);
        assert_eq!(shown, expected);
        assert_eq!(
            app.world().resource::<Presses>().0.first().copied(),
            expected
        );
    }
}
