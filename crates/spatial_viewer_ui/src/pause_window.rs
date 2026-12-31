//! The pause menu: one window with the list of its pages always at the left
//! and the open page beside it, so any page is one press from any other.
//!
//! [`PAGE_LIST`] is what the list holds. A page fills a [`spawn_page`] node,
//! and [`update_pause_panels`] shows the one [`PauseMenuState`] names.

use bevy::prelude::*;

use crate::focus::FocusRegion;
use crate::hud_style::HudKey;
use crate::kit::{section_label, KeySize};
use crate::menu_style::{
    menu_chassis, spawn_key, spawn_menu_body, spawn_menu_head, MenuScrollBody, PANEL_GAP,
};
use crate::{
    discovery_panel, display_if, set_field, DiscoverInWorld, PauseMenuState, PauseScreen,
    UiPanelQuery, ViewerUiButton, ViewerUiPanel,
};

/// The window keeps one size whatever page is open, so the list never moves
/// under the pointer. Smaller screens shrink it.
const WINDOW_SIZE: Vec2 = Vec2::new(1000.0, 800.0);
/// Width of the page list.
const LIST_WIDTH: f32 = 160.0;

/// The page list: what is in the scene, then how the viewer is set up.
pub const PAGE_LIST: [(&str, &[(ViewerUiButton, &str)]); 2] = [
    (
        "Scene",
        &[
            (
                ViewerUiButton::PausePage(PauseScreen::CatalogOptions),
                "Sources",
            ),
            // Not a page: it opens in the scene and closes the menu.
            (
                ViewerUiButton::Discover(discovery_panel::Action::Open),
                "Discover",
            ),
            (ViewerUiButton::PausePage(PauseScreen::Windows), "Windows"),
            (ViewerUiButton::PausePage(PauseScreen::Scenery), "Scenery"),
        ],
    ),
    (
        "Setup",
        &[
            (ViewerUiButton::PausePage(PauseScreen::Settings), "General"),
            (
                ViewerUiButton::PausePage(PauseScreen::Animations),
                "Animations",
            ),
            (
                ViewerUiButton::PausePage(PauseScreen::Experimental),
                "Experimental",
            ),
            (
                ViewerUiButton::PausePage(PauseScreen::Components),
                "Components",
            ),
            (ViewerUiButton::PausePage(PauseScreen::Controls), "Controls"),
            (ViewerUiButton::PausePage(PauseScreen::Plugins), "Plugins"),
        ],
    ),
];

/// A key of the page list, which stays in its place when it is disabled.
#[derive(Component, Clone, Copy, Debug)]
pub struct PageListKey;

/// The window, its page list, and the pages `pages` spawns beside it.
pub(crate) fn spawn_pause_window(
    overlay: &mut ChildSpawnerCommands,
    pages: impl FnOnce(&mut ChildSpawnerCommands),
) {
    let mut window = menu_chassis(ViewerUiPanel::PauseWindow, WINDOW_SIZE.x);
    window.0.height = Val::Px(WINDOW_SIZE.y);
    overlay.spawn(window).with_children(|window| {
        spawn_menu_head(window, "Menu");
        window
            .spawn(Node {
                width: Val::Percent(100.0),
                flex_grow: 1.0,
                flex_basis: Val::Px(0.0),
                min_height: Val::Px(0.0),
                column_gap: Val::Px(16.0),
                ..default()
            })
            .with_children(|row| {
                row.spawn((
                    Node {
                        width: Val::Px(LIST_WIDTH),
                        height: Val::Percent(100.0),
                        flex_shrink: 0.0,
                        flex_direction: FlexDirection::Column,
                        justify_content: JustifyContent::SpaceBetween,
                        row_gap: Val::Px(2.0),
                        ..default()
                    },
                    FocusRegion::list(),
                ))
                .with_children(spawn_page_list);
                row.spawn(Node {
                    height: Val::Percent(100.0),
                    flex_grow: 1.0,
                    flex_basis: Val::Px(0.0),
                    min_width: Val::Px(0.0),
                    ..default()
                })
                .with_children(pages);
            });
    });
}

fn spawn_page_list(list: &mut ChildSpawnerCommands) {
    spawn_menu_body(list, MenuScrollBody::PageList, |keys| {
        keys.spawn(Node {
            width: Val::Percent(100.0),
            flex_direction: FlexDirection::Column,
            row_gap: Val::Px(2.0),
            ..default()
        })
        .with_children(|keys| {
            spawn_list_key(keys, ViewerUiButton::PauseResume, "Resume");
            for (heading, pages) in PAGE_LIST {
                keys.spawn((
                    section_label(heading),
                    Node {
                        margin: UiRect::new(
                            Val::Px(10.0),
                            Val::Px(0.0),
                            Val::Px(8.0),
                            Val::Px(2.0),
                        ),
                        ..default()
                    },
                ));
                for &(action, label) in pages {
                    spawn_list_key(keys, action, label);
                }
            }
        });
    });
    spawn_list_key(list, ViewerUiButton::PauseQuit, "Quit");
}

fn spawn_list_key(list: &mut ChildSpawnerCommands, action: ViewerUiButton, label: &str) {
    spawn_key(
        list,
        HudKey::flat(),
        Node {
            width: Val::Percent(100.0),
            justify_content: JustifyContent::FlexStart,
            // All of them fit a 960×600 window at this size.
            ..KeySize::Drawer.node()
        },
        (action, PageListKey),
        Text::new(label),
    );
}

/// The page `screen`: a column that fills the room beside the page list,
/// hidden until the page opens. A row of keys after the page's scroll body
/// stays at the bottom of the window.
pub(crate) fn spawn_page(
    pages: &mut ChildSpawnerCommands,
    screen: PauseScreen,
    content: impl FnOnce(&mut ChildSpawnerCommands),
) {
    pages
        .spawn((
            Node {
                display: Display::None,
                width: Val::Percent(100.0),
                height: Val::Percent(100.0),
                min_width: Val::Px(0.0),
                flex_direction: FlexDirection::Column,
                justify_content: JustifyContent::SpaceBetween,
                row_gap: Val::Px(PANEL_GAP),
                ..default()
            },
            ViewerUiPanel::PausePage(screen),
        ))
        .with_children(content);
}

/// Shows the menu's scrim, its window, the open page, and Discover.
pub fn update_pause_panels(
    pause_menu: Res<PauseMenuState>,
    in_world: Option<Res<DiscoverInWorld>>,
    added: Query<(), Added<ViewerUiPanel>>,
    mut panels: UiPanelQuery,
) {
    if !pause_menu.is_changed()
        && !in_world.as_ref().is_some_and(|world| world.is_changed())
        && added.is_empty()
    {
        return;
    }
    let in_world = in_world.as_deref().is_some_and(|world| world.enabled);
    for (mut node, panel) in &mut panels {
        let shown = match *panel {
            // Discover without a pause renders over the centered overlay when
            // no in-world billboard is active; in live billboard mode the
            // overlay stays hidden and the Discover panel lives on the world
            // billboard instead.
            ViewerUiPanel::PauseOverlay => {
                pause_menu.paused || (pause_menu.discovering() && !in_world)
            }
            ViewerUiPanel::PauseWindow => pause_menu.paused,
            ViewerUiPanel::PausePage(screen) => pause_menu.shows(screen),
            ViewerUiPanel::Discover => {
                // In the world the surface itself sets both dimensions.
                // Restore the modal limits when returning to the overlay.
                let dimension = |limit| {
                    if in_world {
                        Val::Percent(100.0)
                    } else {
                        Val::Px(limit)
                    }
                };
                let width = dimension(discovery_panel::MODAL_MAX_WIDTH);
                let height = dimension(discovery_panel::MODAL_MAX_HEIGHT);
                set_field(&mut node, |node| &mut node.width, width);
                set_field(&mut node, |node| &mut node.height, height);
                pause_menu.discovering()
            }
            _ => continue,
        };
        set_field(&mut node, |node| &mut node.display, display_if(shown));
    }
}
