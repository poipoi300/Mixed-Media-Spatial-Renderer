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

fn set_interaction(app: &mut App, entity: Entity, interaction: Interaction) {
    app.world_mut().entity_mut(entity).insert(interaction);
}

#[test]
fn interactive_widgets_are_bevy_buttons() {
    let mut app = headless_app();
    let cap = app.world_mut().spawn(CapButton::default()).id();
    let key = app.world_mut().spawn(HudKey::flat()).id();
    let toggle = app.world_mut().spawn(HudToggle::default()).id();
    for entity in [cap, key, toggle] {
        let entity = app.world().entity(entity);
        assert!(entity.contains::<Button>());
        assert!(entity.contains::<Interaction>());
        assert!(entity.contains::<HudInteraction>());
    }
    let panel = app.world_mut().spawn(Chassis::panel()).id();
    assert!(!app.world().entity(panel).contains::<Button>());
}

#[test]
fn bevy_hover_and_press_reach_the_material_in_the_same_frame() {
    let mut app = headless_app();
    let key = app.world_mut().spawn(HudKey::flat()).id();
    app.update();
    let idle: ControlMaterial = material(&app, key);
    assert_eq!(idle.uniform.fill_top.w, 0.0);

    set_interaction(&mut app, key, Interaction::Hovered);
    app.update();
    let state = *app.world().get::<HudInteraction>(key).expect("state");
    assert_eq!(
        state,
        HudInteraction {
            hovered: true,
            pressed: false
        }
    );
    let hovered: ControlMaterial = material(&app, key);
    assert!(hovered.uniform.fill_top.w > 0.0);
    assert_eq!(hovered.uniform.body.y, 0.0);

    set_interaction(&mut app, key, Interaction::Pressed);
    app.update();
    let pressed: ControlMaterial = material(&app, key);
    assert_eq!(pressed.uniform.body.y, 1.0);

    set_interaction(&mut app, key, Interaction::None);
    app.update();
    assert_eq!(
        *app.world().get::<HudInteraction>(key).expect("state"),
        HudInteraction::default()
    );
}

#[test]
fn disabled_specs_dim_and_ignore_hover() {
    let mut app = headless_app();
    let key = app
        .world_mut()
        .spawn(HudKey::flat().with_disabled(true))
        .id();
    set_interaction(&mut app, key, Interaction::Pressed);
    app.update();
    let off: ControlMaterial = material(&app, key);
    assert!(off.uniform.params.y < 1.0);
    assert_eq!(off.uniform.fill_top.w, 0.0);
    assert_eq!(off.uniform.body.y, 0.0);
}

#[test]
fn a_press_flips_a_toggle_once() {
    let mut app = headless_app();
    let toggle = app.world_mut().spawn(HudToggle::default()).id();
    let off = app
        .world_mut()
        .spawn(HudToggle {
            disabled: true,
            ..default()
        })
        .id();
    app.update();
    set_interaction(&mut app, toggle, Interaction::Pressed);
    set_interaction(&mut app, off, Interaction::Pressed);
    app.update();
    let on = |app: &App, entity| app.world().get::<HudToggle>(entity).expect("toggle").on;
    assert!(on(&app, toggle));
    assert!(!on(&app, off));
    // Held down: no new press, no new flip.
    app.update();
    assert!(on(&app, toggle));
    set_interaction(&mut app, toggle, Interaction::Hovered);
    app.update();
    set_interaction(&mut app, toggle, Interaction::Pressed);
    app.update();
    assert!(!on(&app, toggle));
}

#[test]
fn a_press_selects_its_segment_unless_the_group_is_disabled() {
    let mut app = headless_app();
    let first = app.world_mut().spawn(HudSegment(0)).id();
    let second = app.world_mut().spawn(HudSegment(1)).id();
    let group = app
        .world_mut()
        .spawn(HudSegmented::default())
        .add_children(&[first, second])
        .id();
    app.update();
    let selected = |app: &App, entity| app.world().get::<HudKey>(entity).expect("key").selected;
    assert!(selected(&app, first) && !selected(&app, second));

    set_interaction(&mut app, second, Interaction::Pressed);
    app.update();
    assert_eq!(
        app.world()
            .get::<HudSegmented>(group)
            .expect("group")
            .selected,
        1
    );
    assert!(!selected(&app, first) && selected(&app, second));

    app.world_mut()
        .get_mut::<HudSegmented>(group)
        .expect("group")
        .disabled = true;
    app.update();
    assert!(app.world().get::<HudKey>(first).expect("key").disabled);
    set_interaction(&mut app, first, Interaction::Pressed);
    app.update();
    assert_eq!(
        app.world()
            .get::<HudSegmented>(group)
            .expect("group")
            .selected,
        1
    );
}

#[test]
fn slider_setter_moves_fill_and_needle_in_the_same_frame() {
    let mut app = headless_app();
    let size = Vec2::new(200.0, 38.0);
    let slider = app.world_mut().spawn(DotMatrix::slider(0.0)).id();
    app.update();
    resize(&mut app, slider, size, 1.0);
    let mut entity = app.world_mut().entity_mut(slider);
    let mut display = entity.get_mut::<DotMatrix>().expect("display");
    assert!(set_slider_fraction(&mut display, 0.8));
    assert!(!set_slider_fraction(&mut display, 0.8));
    app.update();
    let shown: DotMatrixMaterial = material(&app, slider);
    assert_eq!(shown.uniform.marker.x, 0.8);
    // 190 px at a 6 px pitch is 32 columns; 0.8 of them light.
    assert_eq!(shown.uniform.state.y, 26.0);
}
