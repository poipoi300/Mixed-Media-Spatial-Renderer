use bevy::prelude::*;
use bevy::ui_render::prelude::MaterialNode;
use spatial_theme::{Theme, ThemeRegistry, CLASSIC_PRESET_ID};

use super::*;

fn headless_app() -> App {
    let mut app = App::new();
    app.add_plugins((MinimalPlugins, AssetPlugin::default()))
        .init_asset::<Shader>()
        .add_plugins(HudStylePlugin {
            user_theme_path: None,
        });
    app
}

fn chassis_material(app: &App, entity: Entity) -> ChassisMaterial {
    let handle = app
        .world()
        .get::<MaterialNode<ChassisMaterial>>(entity)
        .expect("material attached");
    app.world()
        .resource::<Assets<ChassisMaterial>>()
        .get(handle.id())
        .expect("material asset")
        .clone()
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
    app.update();
    let world = app.world();
    assert!(world
        .get::<MaterialNode<ChassisMaterial>>(chassis)
        .is_some());
    assert!(world
        .get::<MaterialNode<DotMatrixMaterial>>(matrix)
        .is_some());
    assert!(world.get::<MaterialNode<CapButtonMaterial>>(cap).is_some());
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
    {
        let mut node = app
            .world_mut()
            .get_mut::<ComputedNode>(entity)
            .expect("computed node");
        node.size = Vec2::new(400.0, 200.0);
        node.inverse_scale_factor = 0.5;
    }
    app.update();
    assert_eq!(chassis_material(&app, entity).uniform.shape.w, 2.0);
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
