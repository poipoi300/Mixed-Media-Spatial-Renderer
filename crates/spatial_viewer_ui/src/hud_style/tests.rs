use bevy::input::ButtonState;
use bevy::input::InputPlugin;
use bevy::prelude::*;
use bevy::ui_render::prelude::{MaterialNode, UiMaterial};
use spatial_theme::{Theme, ThemeRegistry, CLASSIC_PRESET_ID};

use super::*;

fn headless_app() -> App {
    let mut app = App::new();
    app.add_plugins((MinimalPlugins, AssetPlugin::default(), InputPlugin))
        .init_asset::<Shader>()
        .add_plugins(HudStylePlugin {
            user_theme_path: None,
        });
    app
}

fn material<M: UiMaterial + Clone>(app: &App, entity: Entity) -> M {
    let handle = app
        .world()
        .get::<MaterialNode<M>>(entity)
        .expect("material attached");
    app.world()
        .resource::<Assets<M>>()
        .get(handle.id())
        .expect("material asset")
        .clone()
}

fn chassis_material(app: &App, entity: Entity) -> ChassisMaterial {
    material(app, entity)
}

fn resize(app: &mut App, entity: Entity, size: Vec2, inverse_scale: f32) {
    let mut node = app
        .world_mut()
        .get_mut::<ComputedNode>(entity)
        .expect("computed node");
    node.size = size;
    node.inverse_scale_factor = inverse_scale;
}

#[test]
fn plugin_builds_and_runs_headless() {
    let mut app = headless_app();
    app.update();
    app.update();
    assert_eq!(**app.world().resource::<HudTheme>(), Theme::default());
}

#[test]
fn spawned_primitives_get_their_materials() {
    let mut app = headless_app();
    let chassis = app.world_mut().spawn(Chassis::panel()).id();
    let matrix = app.world_mut().spawn(DotMatrix::meter(0.5)).id();
    let cap = app.world_mut().spawn(CapButton::default()).id();
    let key = app.world_mut().spawn(HudKey::raised()).id();
    app.update();
    let world = app.world();
    assert!(world
        .get::<MaterialNode<ChassisMaterial>>(chassis)
        .is_some());
    assert!(world
        .get::<MaterialNode<DotMatrixMaterial>>(matrix)
        .is_some());
    assert!(world.get::<MaterialNode<CapButtonMaterial>>(cap).is_some());
    assert!(world.get::<MaterialNode<ControlMaterial>>(key).is_some());
    assert_eq!(
        world.get::<BoxShadow>(key).map(|shadow| shadow.len()),
        Some(1)
    );
}

/// Chassis material events seen by a system after Bevy's asset events.
#[derive(Resource, Default)]
struct SeenEvents(Vec<AssetEvent<ChassisMaterial>>);

fn record_events(
    mut events: MessageReader<AssetEvent<ChassisMaterial>>,
    mut seen: ResMut<SeenEvents>,
) {
    seen.0.extend(events.read().copied());
}

#[test]
fn material_events_arrive_in_the_frame_of_the_change() {
    let mut app = headless_app();
    app.init_resource::<SeenEvents>()
        .add_systems(PostUpdate, record_events.after(AssetEventSystems));
    let entity = app.world_mut().spawn(Chassis::panel()).id();
    app.update();
    let id = app
        .world()
        .get::<MaterialNode<ChassisMaterial>>(entity)
        .expect("material attached")
        .id();
    assert!(app
        .world()
        .resource::<SeenEvents>()
        .0
        .contains(&AssetEvent::Added { id }));

    app.world_mut().resource_mut::<SeenEvents>().0.clear();
    let classic = ThemeRegistry::get(CLASSIC_PRESET_ID).expect("classic preset");
    app.insert_resource(HudTheme(classic));
    app.update();
    assert!(app
        .world()
        .resource::<SeenEvents>()
        .0
        .contains(&AssetEvent::Modified { id }));
}

#[test]
fn theme_changes_restyle_existing_materials_in_place() {
    let mut app = headless_app();
    let entity = app.world_mut().spawn(Chassis::panel()).id();
    app.update();
    let handle = app
        .world()
        .get::<MaterialNode<ChassisMaterial>>(entity)
        .expect("material attached")
        .0
        .clone();

    let classic = ThemeRegistry::get(CLASSIC_PRESET_ID).expect("classic preset");
    app.insert_resource(HudTheme(classic.clone()));
    app.update();
    let node = app
        .world()
        .get::<MaterialNode<ChassisMaterial>>(entity)
        .expect("material attached");
    assert_eq!(node.0, handle);
    let expected = chassis_uniform(
        &Chassis::panel(),
        &classic,
        NodeMetrics {
            size: Vec2::ZERO,
            scale: 1.0,
        },
    );
    assert_eq!(chassis_material(&app, entity).uniform, expected);
}

#[test]
fn layout_and_scale_changes_update_the_material() {
    let mut app = headless_app();
    let entity = app.world_mut().spawn(Chassis::tray()).id();
    app.update();
    resize(&mut app, entity, Vec2::new(400.0, 200.0), 0.5);
    app.update();
    assert_eq!(chassis_material(&app, entity).uniform.shape.w, 2.0);
}

#[test]
fn size_changes_alone_resync_displays_and_caps() {
    let mut app = headless_app();
    let matrix = app.world_mut().spawn(DotMatrix::meter(0.5)).id();
    let cap = app.world_mut().spawn(CapButton::default()).id();
    app.update();
    resize(&mut app, matrix, Vec2::new(280.0, 24.0), 1.0);
    resize(&mut app, cap, Vec2::new(52.0, 52.0), 1.0);
    app.update();
    let display: DotMatrixMaterial = material(&app, matrix);
    // 270 px of LED grid at a 6 px pitch.
    assert_eq!(display.uniform.grid.x, 45.0);
    assert_eq!(display.uniform.state.w, 1.0);
    let button: CapButtonMaterial = material(&app, cap);
    assert_eq!(button.uniform.geometry.x, 25.0);
    assert_eq!(button.uniform.params.w, 1.0);
}

#[test]
fn spec_changes_update_the_material() {
    let mut app = headless_app();
    let entity = app.world_mut().spawn(Chassis::tray()).id();
    app.update();
    let rect = Rect::new(4.0, 4.0, 60.0, 16.0);
    app.world_mut()
        .get_mut::<Chassis>(entity)
        .expect("chassis")
        .grille = Some(GrilleRegion {
        rect,
        edge_fade: 0.2,
    });
    app.update();
    assert_eq!(
        chassis_material(&app, entity).uniform.grille_rect,
        Vec4::new(4.0, 4.0, 56.0, 12.0)
    );
}

#[test]
fn swapping_specs_leaves_only_the_new_material() {
    let mut app = headless_app();
    let entity = app.world_mut().spawn(Chassis::panel()).id();
    app.update();
    app.world_mut()
        .entity_mut(entity)
        .remove::<Chassis>()
        .insert(DotMatrix::meter(0.2));
    app.update();
    let world = app.world();
    assert!(world.get::<MaterialNode<ChassisMaterial>>(entity).is_none());
    assert!(world.get::<HudMaterialOwner<Chassis>>(entity).is_none());
    assert!(world
        .get::<MaterialNode<DotMatrixMaterial>>(entity)
        .is_some());
}

#[test]
fn removing_a_spec_removes_the_shadow_it_owned() {
    let mut app = headless_app();
    let entity = app.world_mut().spawn(HudKey::raised()).id();
    app.update();
    app.world_mut().entity_mut(entity).remove::<HudKey>();
    app.update();
    let world = app.world();
    assert!(world.get::<MaterialNode<ControlMaterial>>(entity).is_none());
    assert!(world.get::<BoxShadow>(entity).is_none());
}

#[test]
fn materials_the_app_attached_are_never_touched() {
    let mut app = headless_app();
    let custom = app
        .world_mut()
        .resource_mut::<Assets<ChassisMaterial>>()
        .add(ChassisMaterial {
            uniform: ChassisUniform::default(),
        });
    let entity = app
        .world_mut()
        .spawn((Chassis::panel(), MaterialNode(custom.clone())))
        .id();
    app.update();
    let classic = ThemeRegistry::get(CLASSIC_PRESET_ID).expect("classic preset");
    app.insert_resource(HudTheme(classic));
    app.update();
    assert_eq!(
        chassis_material(&app, entity).uniform,
        ChassisUniform::default()
    );
    app.world_mut().entity_mut(entity).remove::<Chassis>();
    app.update();
    let node = app
        .world()
        .get::<MaterialNode<ChassisMaterial>>(entity)
        .expect("app material kept");
    assert_eq!(node.0, custom);
}

#[test]
fn chassis_sets_its_node_radius_from_the_silhouette() {
    let mut app = headless_app();
    let entity = app.world_mut().spawn(Chassis::panel()).id();
    app.update();
    let theme = Theme::default();
    let radius = app.world().get::<Node>(entity).expect("node").border_radius;
    assert_eq!(radius.top_right, Val::Px(theme.shape.chamfer_px));
    assert_eq!(radius.top_left, Val::Px(theme.shape.corner_radius_px));
}

#[test]
fn grille_slots_place_their_chassis_grille() {
    let mut app = headless_app();
    let slot = app.world_mut().spawn(GrilleSlot { edge_fade: 0.1 }).id();
    let panel = app.world_mut().spawn(Chassis::panel()).add_child(slot).id();
    app.update();
    resize(&mut app, panel, Vec2::new(400.0, 200.0), 0.5);
    resize(&mut app, slot, Vec2::new(100.0, 20.0), 0.5);
    let world = app.world_mut();
    // Physical pixels: the panel's center at (200, 100), the slot's at
    // (300, 40), so the slot's corner sits 250, 30 in from the panel's:
    // 125, 15 logical.
    world
        .entity_mut(panel)
        .insert(bevy::ui::UiGlobalTransform::from_translation(Vec2::new(
            200.0, 100.0,
        )));
    world
        .entity_mut(slot)
        .insert(bevy::ui::UiGlobalTransform::from_translation(Vec2::new(
            300.0, 40.0,
        )));
    app.update();
    let grille = app
        .world()
        .get::<Chassis>(panel)
        .expect("chassis")
        .grille
        .expect("grille placed");
    assert_eq!(grille.rect, Rect::new(125.0, 15.0, 175.0, 25.0));
    assert_eq!(
        chassis_material(&app, panel).uniform.grille_rect,
        Vec4::new(125.0, 15.0, 50.0, 10.0)
    );
}

#[test]
fn key_pips_light_with_their_key() {
    let mut app = headless_app();
    let pip = app.world_mut().spawn(HudKeyPip).id();
    let key = app
        .world_mut()
        .spawn(HudKey::flat().with_accent(HudAccent::Search))
        .add_child(pip)
        .id();
    app.update();
    let lamp = *app.world().get::<StatusLamp>(pip).expect("lamp");
    assert_eq!(lamp.tone, LampTone::Highlight);
    assert!(!lamp.lit);
    app.world_mut()
        .get_mut::<HudKey>(key)
        .expect("key")
        .selected = true;
    app.update();
    assert!(app.world().get::<StatusLamp>(pip).expect("lamp").lit);
}

#[test]
fn disabled_widgets_drop_focus_and_show_it() {
    let mut app = headless_app();
    let key = app.world_mut().spawn(HudKey::flat()).id();
    app.update();
    app.world_mut().resource_mut::<HudFocus>().set(Some(key));
    app.update();
    assert!(
        app.world()
            .get::<HudInteraction>(key)
            .expect("state")
            .focused
    );
    let outline = app.world().get::<Outline>(key).expect("focus ring");
    assert_ne!(outline.color, Color::NONE);
    app.world_mut().entity_mut(key).insert(HudDisabled);
    app.update();
    assert_eq!(app.world().resource::<HudFocus>().get(), None);
    let state = *app.world().get::<HudInteraction>(key).expect("state");
    assert!(state.disabled && !state.focused);
    app.update();
    let outline = app.world().get::<Outline>(key).expect("focus ring");
    assert_eq!(outline.color, Color::NONE);
}

/// Put the primary window's cursor at `cursor` (physical pixels).
fn place_cursor(app: &mut App, cursor: Vec2) {
    let mut windows = app
        .world_mut()
        .query_filtered::<&mut Window, With<bevy::window::PrimaryWindow>>();
    let mut window = match windows.single_mut(app.world_mut()) {
        Ok(window) => window,
        Err(_) => {
            app.world_mut()
                .spawn((Window::default(), bevy::window::PrimaryWindow));
            return place_cursor(app, cursor);
        }
    };
    window.set_physical_cursor_position(Some(cursor.as_dvec2()));
}

fn press_mouse(app: &mut App) {
    app.world_mut()
        .write_message(bevy::input::mouse::MouseButtonInput {
            button: MouseButton::Left,
            state: ButtonState::Pressed,
            window: Entity::PLACEHOLDER,
        });
}

/// A laid-out node of `size` whose upper-left corner is at the origin.
fn lay_out(app: &mut App, entity: Entity, size: Vec2) {
    resize(app, entity, size, 1.0);
    app.world_mut()
        .entity_mut(entity)
        .insert(bevy::ui::UiGlobalTransform::from_translation(size * 0.5));
}

fn capture_app() -> App {
    let mut app = headless_app();
    app.init_resource::<crate::UiInputCapture>()
        .init_resource::<crate::PauseMenuState>()
        .add_systems(PreUpdate, crate::update_ui_input_capture);
    app
}

#[test]
fn presses_in_a_cut_corner_reach_the_scene() {
    let mut app = capture_app();
    let size = Vec2::new(300.0, 120.0);
    let panel = app.world_mut().spawn(Chassis::panel()).id();
    app.update();
    lay_out(&mut app, panel, size);
    // Bevy's rounded box holds this point; the 22 px cut does not.
    place_cursor(&mut app, Vec2::new(size.x - 8.0, 8.0));
    app.world_mut()
        .entity_mut(panel)
        .insert(Interaction::Pressed);
    press_mouse(&mut app);
    app.update();
    assert_eq!(
        *app.world().get::<Interaction>(panel).expect("interaction"),
        Interaction::None
    );
    let capture = *app.world().resource::<crate::UiInputCapture>();
    assert!(!capture.blocks_world_clicks());

    // The same press on the face belongs to the panel.
    place_cursor(&mut app, Vec2::new(150.0, 60.0));
    app.world_mut()
        .entity_mut(panel)
        .insert(Interaction::Pressed);
    press_mouse(&mut app);
    app.update();
    assert!(
        app.world()
            .resource::<crate::UiInputCapture>()
            .pointer_over_ui
    );
}

#[test]
fn presses_in_a_key_corner_do_not_trigger_it() {
    let mut app = headless_app();
    let size = Vec2::new(80.0, 26.0);
    let key = app.world_mut().spawn(HudKey::raised()).id();
    app.update();
    lay_out(&mut app, key, size);
    place_cursor(&mut app, Vec2::new(1.5, 1.5));
    app.world_mut().entity_mut(key).insert(Interaction::Pressed);
    press_mouse(&mut app);
    app.update();
    let state = *app.world().get::<HudInteraction>(key).expect("state");
    assert!(!state.pressed && !state.hovered);
    assert_eq!(app.world().resource::<HudFocus>().get(), None);
}

#[test]
fn dragging_a_slider_moves_fill_and_needle_together() {
    let mut app = capture_app();
    let size = Vec2::new(200.0, 38.0);
    let slider = app
        .world_mut()
        .spawn((HudSlider::new(0.0, 10.0, 1.0, 0.0), DotMatrix::slider(0.0)))
        .id();
    app.update();
    lay_out(&mut app, slider, size);
    // 145 of the 190 px between the pads: 0.763, which snaps to 8.
    place_cursor(&mut app, Vec2::new(150.0, 19.0));
    app.world_mut()
        .entity_mut(slider)
        .insert(Interaction::Pressed);
    press_mouse(&mut app);
    app.update();
    assert_eq!(
        app.world().get::<HudSlider>(slider).expect("slider").value,
        8.0
    );
    let display: DotMatrixMaterial = material(&app, slider);
    assert_eq!(display.uniform.marker.x, 0.8);
    // 190 px at a 6 px pitch is 32 columns; 0.8 of them light.
    assert_eq!(display.uniform.state.y, 26.0);
    assert_eq!(app.world().resource::<HudFocus>().get(), Some(slider));
    let messages = app.world().resource::<Messages<HudSliderInput>>();
    let mut reader = messages.get_cursor();
    let input: Vec<_> = reader.read(messages).copied().collect();
    assert_eq!(
        input,
        [HudSliderInput {
            entity: slider,
            value: 8.0
        }]
    );
    // Hovering the slider takes the wheel from the camera.
    assert!(
        app.world()
            .resource::<crate::UiInputCapture>()
            .pointer_over_wheel_control
    );
}

fn release_mouse(app: &mut App) {
    app.world_mut()
        .write_message(bevy::input::mouse::MouseButtonInput {
            button: MouseButton::Left,
            state: ButtonState::Released,
            window: Entity::PLACEHOLDER,
        });
}

/// Activations an app system read, in order.
#[derive(Resource, Default)]
struct Activations(Vec<HudActivated>);

fn record_activations(mut read: MessageReader<HudActivated>, mut seen: ResMut<Activations>) {
    seen.0.extend(read.read().copied());
}

/// Activations read since the last call.
fn activations(app: &mut App) -> Vec<HudActivated> {
    std::mem::take(&mut app.world_mut().resource_mut::<Activations>().0)
}

#[test]
fn clicks_activate_whether_or_not_they_span_frames() {
    let mut app = headless_app();
    app.init_resource::<Activations>()
        .add_systems(Update, record_activations);
    let size = Vec2::new(38.0, 20.0);
    let toggle = app.world_mut().spawn(HudToggle::default()).id();
    app.update();
    lay_out(&mut app, toggle, size);
    place_cursor(&mut app, Vec2::new(19.0, 10.0));
    // Pressed and released in one frame: Bevy reports it as pressed.
    app.world_mut()
        .entity_mut(toggle)
        .insert(Interaction::Pressed);
    press_mouse(&mut app);
    release_mouse(&mut app);
    app.update();
    assert_eq!(activations(&mut app), [HudActivated { entity: toggle }]);
    assert!(app.world().get::<HudToggle>(toggle).expect("toggle").on);

    // Pressed in one frame and released over it in a later one.
    app.update();
    app.update();
    app.world_mut()
        .entity_mut(toggle)
        .insert(Interaction::Pressed);
    press_mouse(&mut app);
    app.update();
    assert!(activations(&mut app).is_empty());
    app.world_mut()
        .entity_mut(toggle)
        .insert(Interaction::Hovered);
    release_mouse(&mut app);
    app.update();
    assert_eq!(activations(&mut app), [HudActivated { entity: toggle }]);
    assert!(!app.world().get::<HudToggle>(toggle).expect("toggle").on);
}
