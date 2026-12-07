//! Lays out every pause screen with Bevy's own UI layout, at small and
//! large window sizes, and checks that each screen's footer keys stay whole,
//! inside their panel and clear of the dock, whose Menu key would otherwise
//! take a click meant for them.

use bevy::asset::AssetPlugin;
use bevy::camera::{ComputedCameraValues, RenderTargetInfo, Viewport};
use bevy::input::InputPlugin;
use bevy::prelude::*;
use bevy::text::TextPlugin;
use bevy::ui::{UiGlobalTransform, UiPlugin};

use crate::controls_sheet::ControlsSheetButton;
use crate::hud_frame::hud_dock_rect;
use crate::hud_style::{Chassis, HudStylePlugin};
use crate::{
    spawn_pause_overlay, spawn_start_overlay, MenuStylePlugin, PauseMenuState, ViewerUiButton,
    ViewerUiPanel, ViewerUiText,
};

/// Shortest a footer key may be laid out.
const MIN_KEY_HEIGHT: f32 = 28.0;

/// A text long enough to wrap where the screen's real text does.
const STAND_IN_TEXT: &str = "Loaded 16 points from 3 folders and 2 URL catalogs; 4 skipped.";

/// Which marker a footer key carries. Footer markers carry no data, so
/// the variant alone names the key.
#[derive(Clone, Copy)]
enum Footer {
    Viewer(ViewerUiButton),
    Sheet(ControlsSheetButton),
}

/// A pause screen: its name, panel and footer keys.
struct Screen {
    name: &'static str,
    panel: ViewerUiPanel,
    footer: &'static [Footer],
}

fn same<T>(a: &T, b: &T) -> bool {
    std::mem::discriminant(a) == std::mem::discriminant(b)
}

const SCREENS: &[Screen] = &[
    Screen {
        name: "main",
        panel: ViewerUiPanel::PauseMain,
        footer: &[Footer::Viewer(ViewerUiButton::PauseQuit)],
    },
    Screen {
        name: "settings",
        panel: ViewerUiPanel::PauseSettings,
        footer: &[
            Footer::Viewer(ViewerUiButton::PauseBack),
            Footer::Viewer(ViewerUiButton::PauseCatalogOptions),
        ],
    },
    Screen {
        name: "animations",
        panel: ViewerUiPanel::PauseAnimations,
        footer: &[Footer::Viewer(ViewerUiButton::PauseBack)],
    },
    Screen {
        name: "windows",
        panel: ViewerUiPanel::PauseWindows,
        footer: &[
            Footer::Viewer(ViewerUiButton::PauseBack),
            Footer::Viewer(ViewerUiButton::RefreshWindowList),
        ],
    },
    Screen {
        name: "plugins",
        panel: ViewerUiPanel::PausePlugins,
        footer: &[
            Footer::Viewer(ViewerUiButton::PauseBack),
            Footer::Viewer(ViewerUiButton::PluginsRefresh),
        ],
    },
    Screen {
        name: "controls",
        panel: ViewerUiPanel::PauseControls,
        footer: &[
            Footer::Viewer(ViewerUiButton::PauseBack),
            Footer::Sheet(ControlsSheetButton::ResetAll),
        ],
    },
    Screen {
        name: "experimental",
        panel: ViewerUiPanel::PauseExperimental,
        footer: &[Footer::Viewer(ViewerUiButton::PauseBack)],
    },
    Screen {
        name: "catalog options",
        panel: ViewerUiPanel::StartOverlay,
        footer: &[
            Footer::Viewer(ViewerUiButton::StartLoadFolders),
            Footer::Viewer(ViewerUiButton::StartStopLoad),
            Footer::Viewer(ViewerUiButton::StartUseCurrentCatalog),
            Footer::Viewer(ViewerUiButton::StartResetLayout),
        ],
    },
];

/// An app that lays out UI for a window of `size`, with the viewer's
/// fonts and HUD styling but no renderer.
fn layout_app(size: UVec2) -> App {
    let mut app = App::new();
    app.add_plugins((
        MinimalPlugins,
        AssetPlugin::default(),
        InputPlugin,
        TransformPlugin,
        TextPlugin,
        UiPlugin,
    ))
    .init_asset::<Shader>()
    .init_asset::<Image>()
    .init_asset::<TextureAtlasLayout>()
    // The UI's viewport picking reads the pointer state; nothing points.
    .add_plugins((
        bevy::picking::PickingPlugin,
        bevy::picking::InteractionPlugin,
    ))
    .add_plugins((
        HudStylePlugin {
            user_theme_path: None,
        },
        MenuStylePlugin,
    ))
    .init_resource::<PauseMenuState>();
    app.world_mut().spawn((
        Camera2d,
        Camera {
            computed: ComputedCameraValues {
                target_info: Some(RenderTargetInfo {
                    physical_size: size,
                    scale_factor: 1.0,
                }),
                ..default()
            },
            viewport: Some(Viewport {
                physical_size: size,
                ..default()
            }),
            ..default()
        },
    ));
    let mut commands = app.world_mut().commands();
    commands
        .spawn(Node {
            width: Val::Percent(100.0),
            height: Val::Percent(100.0),
            ..default()
        })
        .with_children(|root| {
            spawn_pause_overlay(root);
            spawn_start_overlay(root);
        });
    app.world_mut().flush();
    app
}

/// Show `screen` the way the pause menu does, with every list row it can
/// show filled in and every text written, so it is as tall as it gets.
fn show(app: &mut App, screen: ViewerUiPanel) {
    let world = app.world_mut();
    let mut panels = world.query::<(&mut Node, &ViewerUiPanel)>();
    for (mut node, panel) in panels.iter_mut(world) {
        let shown = match *panel {
            ViewerUiPanel::PauseOverlay => true,
            ViewerUiPanel::StartOverlay => same(&screen, &ViewerUiPanel::StartOverlay),
            ViewerUiPanel::WindowRow(_)
            | ViewerUiPanel::PluginRow(_)
            | ViewerUiPanel::PluginConfirm(_)
            | ViewerUiPanel::PluginDetail
            | ViewerUiPanel::PluginField(_)
            | ViewerUiPanel::PluginConfigActions
            | ViewerUiPanel::PluginLogs
            | ViewerUiPanel::StartFolderRow(_)
            | ViewerUiPanel::StartUrlCatalogRow(_)
            | ViewerUiPanel::StartUrlPageOptions => true,
            other if same(&other, &screen) => true,
            ViewerUiPanel::PauseMain
            | ViewerUiPanel::PauseSettings
            | ViewerUiPanel::PauseAnimations
            | ViewerUiPanel::PauseWindows
            | ViewerUiPanel::PausePlugins
            | ViewerUiPanel::PauseControls
            | ViewerUiPanel::PauseExperimental => false,
            _ => continue,
        };
        node.display = crate::display_if(shown);
    }
    let mut texts = world.query_filtered::<&mut Text, With<ViewerUiText>>();
    for mut text in texts.iter_mut(world) {
        if text.0.is_empty() {
            text.0 = STAND_IN_TEXT.to_owned();
        }
    }
    // Layout, then text measured in it, then layout again with the text.
    for _ in 0..4 {
        app.update();
    }
}

/// The laid-out rect of `entity`, in window pixels.
fn rect(world: &World, entity: Entity) -> Rect {
    let node = world.get::<ComputedNode>(entity).expect("laid out");
    let center = world
        .get::<UiGlobalTransform>(entity)
        .expect("placed")
        .translation;
    Rect::from_center_size(center, node.size())
}

/// Whether `entity` sits inside `ancestor`.
fn inside(world: &World, entity: Entity, ancestor: Entity) -> bool {
    let mut current = entity;
    while let Some(parent) = world.get::<ChildOf>(current) {
        if parent.parent() == ancestor {
            return true;
        }
        current = parent.parent();
    }
    false
}

/// The footer keys of the panel `panel` marked like `footer`.
fn footer_keys(world: &mut World, panel: Entity, footer: Footer) -> Vec<Entity> {
    let marked: Vec<Entity> = match footer {
        Footer::Viewer(action) => world
            .query::<(Entity, &ViewerUiButton)>()
            .iter(world)
            .filter(|(_, marker)| same(*marker, &action))
            .map(|(entity, _)| entity)
            .collect(),
        Footer::Sheet(action) => world
            .query::<(Entity, &ControlsSheetButton)>()
            .iter(world)
            .filter(|(_, marker)| **marker == action)
            .map(|(entity, _)| entity)
            .collect(),
    };
    marked
        .into_iter()
        .filter(|entity| inside(world, *entity, panel))
        .collect()
}

fn check_footers(size: UVec2) {
    let mut app = layout_app(size);
    let dock_top = hud_dock_rect(size.as_vec2()).min.y;
    for screen in SCREENS {
        show(&mut app, screen.panel);
        let world = app.world_mut();
        let panel = world
            .query_filtered::<(Entity, &ViewerUiPanel), With<Chassis>>()
            .iter(world)
            .find(|(_, panel)| same(*panel, &screen.panel))
            .map(|(entity, _)| entity)
            .expect("the screen has a chassis panel");
        let panel_rect = rect(world, panel);
        assert!(
            panel_rect.height() > 0.0,
            "{} at {size}: not laid out",
            screen.name
        );
        for (index, &footer) in screen.footer.iter().enumerate() {
            let keys = footer_keys(world, panel, footer);
            assert_eq!(
                keys.len(),
                1,
                "{} at {size}: footer key {index} found {} times",
                screen.name,
                keys.len()
            );
            let key = rect(world, keys[0]);
            let label = format!("{} at {size}: footer key {index} at {key:?}", screen.name);
            assert!(
                key.height() >= MIN_KEY_HEIGHT,
                "{label} is squashed below {MIN_KEY_HEIGHT}px"
            );
            assert!(
                key.min.x >= panel_rect.min.x - 0.5
                    && key.max.x <= panel_rect.max.x + 0.5
                    && key.min.y >= panel_rect.min.y - 0.5
                    && key.max.y <= panel_rect.max.y + 0.5,
                "{label} spills out of its panel {panel_rect:?}"
            );
            assert!(
                key.max.y <= dock_top,
                "{label} reaches under the dock, which starts at {dock_top}"
            );
        }
    }
}

#[test]
fn footer_keys_fit_their_panels_above_the_dock_in_a_small_window() {
    check_footers(UVec2::new(960, 540));
}

#[test]
fn footer_keys_fit_their_panels_above_the_dock_in_a_large_window() {
    check_footers(UVec2::new(1440, 900));
}
