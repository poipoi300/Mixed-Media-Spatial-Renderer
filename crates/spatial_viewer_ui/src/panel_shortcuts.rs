//! Keys that open and close the panels their buttons do: Search, Discover,
//! Sources, Billboards and Folders.

use bevy::ecs::system::SystemParam;
use bevy::prelude::*;

use crate::discovery_panel::Panel;
use crate::input_bindings::{Action, ControlInput};
use crate::text_entry::{TextEntry, TextEntryTarget};
use crate::{
    BillboardControls, ControlPanelState, DiscoverInWorld, FolderControls, HudVisibility,
    MenuCombobox, MenuFocus, PauseMenuState, PauseScreen, SearchControls, UiInputCapture,
};

/// The panel key pressed this frame. Read on its own because [`ControlInput`]
/// borrows what opening a panel changes.
#[derive(Resource, Default)]
pub struct PanelShortcut(Option<Action>);

pub fn read_panel_shortcut(input: ControlInput, mut pressed: ResMut<PanelShortcut>) {
    let action = Action::PANEL_KEYS
        .into_iter()
        .find(|&action| input.just_pressed(action));
    if pressed.0 != action {
        pressed.0 = action;
    }
}

/// What can be typed into: a text box, or the filter of an open list.
#[derive(SystemParam)]
pub struct Typing<'w> {
    entry: ResMut<'w, TextEntry>,
    catalog: ResMut<'w, ControlPanelState>,
    combo: Option<ResMut<'w, MenuCombobox>>,
}

impl Typing<'_> {
    /// Takes the keyboard back, before a panel opens or closes.
    fn end(&mut self) {
        self.entry.commit_on_blur();
        self.catalog.blur_text();
        if let Some(combo) = self.combo.as_mut().filter(|combo| combo.is_open()) {
            combo.close();
        }
    }
}

/// Opens the panel whose key was pressed, or closes it when it is open. The
/// drawers sit in the interface behind menus: their keys do nothing while a
/// menu covers it, and bring it back when it is hidden.
pub fn apply_panel_shortcut(
    pressed: Res<PanelShortcut>,
    mut pause: ResMut<PauseMenuState>,
    mut hud: ResMut<HudVisibility>,
    mut search: ResMut<SearchControls>,
    mut billboards: ResMut<BillboardControls>,
    mut folders: ResMut<FolderControls>,
    mut discover: ResMut<Panel>,
    mut typing: Typing,
    in_world: Option<Res<DiscoverInWorld>>,
    mut capture: Option<ResMut<UiInputCapture>>,
    mut focus: Option<ResMut<MenuFocus>>,
) {
    let Some(action) = pressed.0 else { return };
    match action {
        Action::ToggleDiscover => {
            if pause.discovering() {
                typing.end();
                pause.close_discovery();
            } else if discover.available() {
                typing.end();
                crate::discovery_panel::open(
                    &mut discover,
                    &mut pause,
                    in_world.as_deref(),
                    capture.as_deref_mut(),
                    &mut typing.entry,
                    &mut typing.catalog,
                    focus.as_deref_mut(),
                );
            }
            return;
        }
        Action::ToggleSources => {
            typing.end();
            if pause.catalog_options_open() {
                pause.resume();
            } else {
                pause.open_page(PauseScreen::CatalogOptions);
            }
            return;
        }
        _ => {}
    }
    if pause.paused || capture.is_some_and(|capture| capture.menu_open) {
        return;
    }
    let open = match action {
        Action::ToggleSearch => &mut search.pill_expanded,
        Action::ToggleBillboards => &mut billboards.billboards_pill_expanded,
        Action::ToggleFolders => &mut folders.pill_expanded,
        _ => return,
    };
    // Hidden with the interface, a panel is not open to the user.
    *open = hud.hidden || !*open;
    let opened = *open;
    if hud.hidden {
        hud.hidden = false;
    }
    if action != Action::ToggleSearch {
        return;
    }
    if opened {
        typing.end();
        typing.entry.begin(TextEntryTarget::Search, search.query());
    } else if typing.entry.editing() == Some(TextEntryTarget::Search) {
        typing.entry.cancel();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::choice_control::{ComboChoices, ComboOwner};

    fn app() -> App {
        let mut app = App::new();
        app.init_resource::<PanelShortcut>()
            .init_resource::<PauseMenuState>()
            .init_resource::<HudVisibility>()
            .init_resource::<SearchControls>()
            .insert_resource(BillboardControls::new(1024, 0))
            .init_resource::<FolderControls>()
            .init_resource::<ControlPanelState>()
            .init_resource::<Panel>()
            .init_resource::<TextEntry>()
            .init_resource::<MenuCombobox>()
            .add_systems(Update, apply_panel_shortcut);
        app
    }

    fn press(app: &mut App, action: Action) {
        app.world_mut().resource_mut::<PanelShortcut>().0 = Some(action);
        app.update();
        app.world_mut().resource_mut::<PanelShortcut>().0 = None;
    }

    fn drawers(app: &App) -> [bool; 3] {
        let world = app.world();
        [
            world.resource::<SearchControls>().pill_expanded,
            world
                .resource::<BillboardControls>()
                .billboards_pill_expanded,
            world.resource::<FolderControls>().pill_expanded,
        ]
    }

    #[test]
    fn a_drawer_key_opens_then_closes_its_drawer() {
        let mut app = app();
        for (index, action) in [
            Action::ToggleSearch,
            Action::ToggleBillboards,
            Action::ToggleFolders,
        ]
        .into_iter()
        .enumerate()
        {
            press(&mut app, action);
            let mut expected = [false; 3];
            expected[index] = true;
            assert_eq!(drawers(&app), expected);
            press(&mut app, action);
            assert_eq!(drawers(&app), [false; 3]);
        }
    }

    #[test]
    fn the_search_key_puts_the_cursor_in_the_box_and_takes_it_out() {
        let mut app = app();
        press(&mut app, Action::ToggleSearch);
        let editing = |app: &App| app.world().resource::<TextEntry>().editing();
        assert_eq!(editing(&app), Some(TextEntryTarget::Search));
        press(&mut app, Action::ToggleSearch);
        assert_eq!(editing(&app), None);
    }

    /// Leaving a Target pole by a click keeps what was typed; so does a key.
    #[test]
    fn a_panel_key_keeps_the_target_pole_being_typed() {
        for action in [Action::ToggleSearch, Action::ToggleSources] {
            let mut app = app();
            let mut entry = app.world_mut().resource_mut::<TextEntry>();
            entry.begin(TextEntryTarget::TargetPole(2), "calm sea");
            press(&mut app, action);
            let mut entry = app.world_mut().resource_mut::<TextEntry>();
            let kept = vec![(2, "calm sea".to_owned())];
            assert_eq!(entry.drain_submitted_poles(), kept, "{action:?}");
            assert_eq!(entry.pole_value(2), Some("calm sea"));
            assert!(entry.drain_cancelled_poles().is_empty());
        }
    }

    /// Both would read the keys: the box would type into the list's filter.
    #[test]
    fn the_search_key_closes_an_open_list_but_not_from_behind_a_menu() {
        let mut app = app();
        let list = |app: &App| app.world().resource::<MenuCombobox>().is_open();
        app.world_mut()
            .resource_mut::<MenuCombobox>()
            .toggle(ComboOwner::DiscoverSampler, ComboChoices::default());
        app.world_mut().resource_mut::<PauseMenuState>().paused = true;
        press(&mut app, Action::ToggleSearch);
        assert!(list(&app));
        app.world_mut().resource_mut::<PauseMenuState>().resume();
        press(&mut app, Action::ToggleSearch);
        assert!(!list(&app));
        assert!(app.world().resource::<TextEntry>().is_active());
    }

    #[test]
    fn drawer_keys_wait_for_menus_and_bring_back_a_hidden_interface() {
        let mut app = app();
        app.world_mut().resource_mut::<PauseMenuState>().paused = true;
        press(&mut app, Action::ToggleSearch);
        assert_eq!(drawers(&app), [false; 3]);
        app.world_mut().resource_mut::<PauseMenuState>().resume();

        press(&mut app, Action::ToggleFolders);
        app.world_mut().resource_mut::<HudVisibility>().hidden = true;
        press(&mut app, Action::ToggleFolders);
        assert!(!app.world().resource::<HudVisibility>().hidden);
        assert_eq!(drawers(&app), [false, false, true], "shown, not closed");
    }

    #[test]
    fn the_sources_key_opens_and_closes_the_sources_screen() {
        let mut app = app();
        for open in [true, false] {
            press(&mut app, Action::ToggleSources);
            let pause = app.world().resource::<PauseMenuState>();
            assert_eq!((pause.catalog_options_open(), pause.paused), (open, open));
        }
    }

    #[test]
    fn the_discover_key_opens_it_only_with_something_to_discover() {
        let mut app = app();
        let discovering = |app: &App| app.world().resource::<PauseMenuState>().discovering();
        press(&mut app, Action::ToggleDiscover);
        assert!(!discovering(&app));
        app.world_mut().resource_mut::<Panel>().offer = spatial_api::DiscoveryOffer {
            crawlers: vec![spatial_api::CrawlerOffer {
                generation: (1, 1),
                plugin_id: "gallery".into(),
                label: "Gallery".into(),
            }],
            semantic_target: false,
            batch_commit: true,
        };
        for open in [true, false] {
            press(&mut app, Action::ToggleDiscover);
            assert_eq!(discovering(&app), open);
        }
    }
}
