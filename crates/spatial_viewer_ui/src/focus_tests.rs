//! The menus used from the keyboard, both with regions made up here and
//! through the menu as it is. Every key arrives as a real keyboard event.

use bevy::input::keyboard::{Key, KeyboardInput, NativeKey};
use bevy::input::ButtonState;
use bevy::prelude::*;
use spatial_api::ControlOption;

use crate::choice_control::{ComboChoices, ComboOwner, MenuCombobox};
use crate::hud_style::HudKey;
use crate::input_bindings::{update_control_input_state, update_typing_focus};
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
    PauseMenuState, PauseScreen, TextEntry, TextEntryBox, TextEntryTarget, TypingFocus,
    ViewerUiButton, ViewerUiPanel, ViewerUiText, WindowKeyboardFocus,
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
            update_control_input_state.after(bevy::input::InputSystems),
        )
        .add_systems(Update, note_presses)
        .add_systems(PostUpdate, inherit_visibility)
        .add_systems(
            Update,
            (handle_text_entry_keyboard, update_typing_focus)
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
    app.world_mut().write_message(KeyboardInput {
        key_code,
        logical_key: Key::Unidentified(NativeKey::Unidentified),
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

/// Stands in for the pointer, which needs a real window.
fn click_control(
    mut click: ResMut<Click>,
    mut mouse: ResMut<ButtonInput<MouseButton>>,
    mut interactions: Query<&mut Interaction>,
) {
    if let Some(control) = click.0.take() {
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
    assert_eq!(ringed(&mut app), Some(answers[0]));
    for expected in [answers[1], answers[0]] {
        tap(&mut app, KeyCode::Tab);
        assert_eq!(ringed(&mut app), Some(expected), "Tab stays in the dialog");
    }
    tap(&mut app, KeyCode::ArrowLeft);
    assert_eq!(ringed(&mut app), Some(answers[0]), "so do the arrows");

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
            for (_, fraction) in dragged_sliders(&sliders, Some(&mouse), Some(&active)) {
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
    app.world_mut().resource_mut::<BindingEditor>().begin(slot);
    app.update();
    for key in all {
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
        .insert(TextEntryBox(TextEntryTarget::SourceField));
    let well = keys[0];
    app.add_systems(
        Update,
        (move |buttons: Query<&Interaction, Changed<Interaction>>,
               mut entry: ResMut<TextEntry>| {
            if buttons.get(well) == Ok(&Interaction::Pressed) {
                entry.begin(TextEntryTarget::SourceField, "ab");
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
                .text(TextEntryTarget::SourceField),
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
                .take_submitted(TextEntryTarget::SourceField)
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
        .init_resource::<crate::UiInputCapture>()
        .add_systems(PreUpdate, crate::update_ui_input_capture)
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
