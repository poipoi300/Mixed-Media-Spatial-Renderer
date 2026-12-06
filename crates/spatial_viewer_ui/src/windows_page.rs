//! The windows screen of the pause menu: the desktop windows that can be
//! brought into the world, each with where to put it. The viewer lists the
//! windows when the screen opens and places the one picked; this screen
//! shows the list and passes the choice on. Also the hint that names the
//! window holding the keyboard.

use bevy::prelude::*;

use crate::hud_style::{floating_drop_shadow, Chassis, HudKey, TextRole};
use crate::menu_style::{
    key_node, menu_chassis, spawn_key, spawn_key_row, spawn_menu_body, spawn_menu_head,
    spawn_menu_text, well_row, KeyRow, MenuInk, MenuText, SMALL_KEY_HEIGHT,
};
use crate::{
    set_button_color, Action, ButtonInteractionQuery, ControlBindings, PauseMenuState, PauseScreen,
    UiButtonColorQuery, UiPanelQuery, UiTextQuery, ViewerUiButton, ViewerUiPanel, ViewerUiText,
    WindowKeyboardFocus,
};

/// Rows the screen has room for; the rest are counted below them.
pub const WINDOW_PICKER_ROWS: usize = 14;
const TITLE_MAX_CHARS: usize = 54;

#[derive(Clone, Debug, PartialEq)]
pub struct WindowPickerEntry {
    pub title: String,
    pub executable: Option<String>,
}

/// Where a picked window goes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WindowPlacement {
    /// Free in the world, in front of the view.
    PinAhead,
    /// On the screen, the panel that holds windows side by side.
    AddToScreen,
}

/// What the windows screen shows, and what was picked on it.
#[derive(Resource, Default)]
pub struct WindowPicker {
    entries: Vec<WindowPickerEntry>,
    status: String,
    list_requested: bool,
    placement_requested: Option<(usize, WindowPlacement)>,
}

impl WindowPicker {
    /// Replaces the list, in the order placement requests refer to it.
    pub fn show(&mut self, entries: Vec<WindowPickerEntry>, status: String) {
        self.entries = entries;
        self.status = status;
    }

    /// Replaces the line above the list, keeping the list.
    pub fn set_status(&mut self, status: String) {
        self.status = status;
    }

    /// The screen opened or asked for a fresh list.
    pub fn take_list_request(&mut self) -> bool {
        std::mem::take(&mut self.list_requested)
    }

    /// The row picked, by its index in the list last shown, and where to.
    pub fn take_placement_request(&mut self) -> Option<(usize, WindowPlacement)> {
        self.placement_requested.take()
    }
}

pub(crate) fn spawn_windows_screen(overlay: &mut ChildSpawnerCommands) {
    overlay
        .spawn(menu_chassis(ViewerUiPanel::PauseWindows, 640.0))
        .with_children(|screen| {
            spawn_menu_head(screen, "Windows", &[]);
            spawn_menu_body(screen, PauseScreen::Windows, |body| {
                spawn_menu_text(body, ViewerUiText::WindowListStatus, MenuInk::SECONDARY);
                body.spawn(Node {
                    flex_direction: FlexDirection::Column,
                    row_gap: Val::Px(4.0),
                    ..default()
                })
                .with_children(|rows| {
                    for row_index in 0..WINDOW_PICKER_ROWS {
                        spawn_window_row(rows, row_index);
                    }
                });
            });
            spawn_key_row(
                screen,
                &[
                    (ViewerUiButton::PauseBack, "Back"),
                    (ViewerUiButton::RefreshWindowList, "Refresh"),
                ],
                KeyRow::Raised,
            );
        });
}

/// One window: its title and program, and the two ways to place it. Hidden
/// while the list has no window for the row.
fn spawn_window_row(parent: &mut ChildSpawnerCommands, row_index: usize) {
    parent
        .spawn(well_row(ViewerUiPanel::WindowRow(row_index)))
        .with_children(|row| {
            row.spawn(Node {
                flex_direction: FlexDirection::Column,
                flex_grow: 1.0,
                flex_shrink: 1.0,
                overflow: Overflow::clip_x(),
                ..default()
            })
            .with_children(|labels| {
                labels.spawn((
                    Text::default(),
                    MenuText::body(MenuInk::PRIMARY),
                    ViewerUiText::WindowRowTitle(row_index),
                ));
                labels.spawn((
                    Text::default(),
                    MenuText::new(TextRole::Mono, MenuInk::MUTED),
                    ViewerUiText::WindowRowExecutable(row_index),
                ));
            });
            for (placement, label) in [
                (WindowPlacement::PinAhead, "Pin ahead"),
                (WindowPlacement::AddToScreen, "Add to screen"),
            ] {
                spawn_key(
                    row,
                    HudKey::raised(),
                    Node {
                        min_width: Val::Px(98.0),
                        height: Val::Px(SMALL_KEY_HEIGHT),
                        flex_shrink: 0.0,
                        ..key_node()
                    },
                    ViewerUiButton::PlaceWindow(row_index, placement),
                    Text::new(label),
                );
            }
        });
}

/// The line naming the window that has the keyboard, at the top of the
/// view. Shown even with the interface hidden: it is why keys do nothing
/// else.
pub(crate) fn spawn_window_keyboard_hint(parent: &mut ChildSpawnerCommands) {
    parent
        .spawn((
            Node {
                display: Display::None,
                position_type: PositionType::Absolute,
                top: Val::Px(14.0),
                padding: UiRect::axes(Val::Px(16.0), Val::Px(7.0)),
                ..default()
            },
            Chassis::floating().with_radius(f32::MAX),
            floating_drop_shadow(),
            ViewerUiPanel::WindowKeyboardHint,
        ))
        .with_child((
            Text::default(),
            MenuText::body(MenuInk::PRIMARY),
            ViewerUiText::WindowKeyboardHint,
        ));
}

/// Opening the screen asks for the list; picking a row closes the menu, so
/// the window is in view as it arrives.
pub fn handle_window_picker_buttons(
    mut pause_menu: ResMut<PauseMenuState>,
    mut picker: ResMut<WindowPicker>,
    interaction_query: ButtonInteractionQuery,
) {
    for (interaction, button) in &interaction_query {
        if *interaction != Interaction::Pressed {
            continue;
        }
        match *button {
            ViewerUiButton::PauseWindows => {
                pause_menu.open_windows();
                picker.list_requested = true;
            }
            ViewerUiButton::RefreshWindowList => picker.list_requested = true,
            ViewerUiButton::PlaceWindow(row_index, placement) => {
                if row_index < picker.entries.len() {
                    picker.placement_requested = Some((row_index, placement));
                    pause_menu.resume();
                }
            }
            _ => {}
        }
    }
}

pub fn update_window_picker_text(
    picker: Res<WindowPicker>,
    window_focus: Res<WindowKeyboardFocus>,
    bindings: Res<ControlBindings>,
    mut text_query: UiTextQuery,
) {
    for (mut text, text_kind) in &mut text_query {
        match *text_kind {
            ViewerUiText::WindowListStatus => {
                let hidden = picker.entries.len().saturating_sub(WINDOW_PICKER_ROWS);
                **text = if hidden > 0 {
                    format!("{} (+{hidden} more not shown)", picker.status)
                } else {
                    picker.status.clone()
                };
            }
            ViewerUiText::WindowRowTitle(row_index) => {
                **text = picker
                    .entries
                    .get(row_index)
                    .map(|entry| truncated(&entry.title, TITLE_MAX_CHARS))
                    .unwrap_or_default();
            }
            ViewerUiText::WindowRowExecutable(row_index) => {
                **text = picker
                    .entries
                    .get(row_index)
                    .and_then(|entry| entry.executable.clone())
                    .unwrap_or_default();
            }
            ViewerUiText::WindowKeyboardHint => {
                if let Some(holder) = &window_focus.holder {
                    **text = format!(
                        "Keys go to {}  ·  {} or a click on empty space takes them back",
                        truncated(holder, TITLE_MAX_CHARS),
                        bindings.label(Action::ReleaseWindowKeyboard)
                    );
                }
            }
            _ => {}
        }
    }
}

pub fn update_window_picker_panels(
    pause_menu: Res<PauseMenuState>,
    picker: Res<WindowPicker>,
    window_focus: Res<WindowKeyboardFocus>,
    mut panel_query: UiPanelQuery,
) {
    for (mut node, panel) in &mut panel_query {
        match *panel {
            ViewerUiPanel::PauseWindows => {
                node.display = crate::display_if(
                    pause_menu.paused && pause_menu.screen == PauseScreen::Windows,
                );
            }
            ViewerUiPanel::WindowRow(row_index) => {
                node.display = crate::display_if(row_index < picker.entries.len());
            }
            ViewerUiPanel::WindowKeyboardHint => {
                node.display = crate::display_if(window_focus.holder.is_some());
            }
            _ => {}
        }
    }
}

pub fn update_window_picker_button_colors(mut button_query: UiButtonColorQuery) {
    for (button, interaction, color) in &mut button_query {
        if matches!(
            button,
            ViewerUiButton::PauseWindows
                | ViewerUiButton::RefreshWindowList
                | ViewerUiButton::PlaceWindow(..)
        ) {
            set_button_color(color, false, interaction);
        }
    }
}

/// `text` cut to `max_chars` characters, with an ellipsis when cut.
fn truncated(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_owned();
    }
    let kept: String = text.chars().take(max_chars.saturating_sub(1)).collect();
    format!("{kept}…")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn long_titles_are_cut_on_characters_with_an_ellipsis() {
        assert_eq!(truncated("short", 10), "short");
        assert_eq!(truncated("ünïcödé title", 6), "ünïcö…");
    }

    #[test]
    fn requests_are_taken_once() {
        let mut picker = WindowPicker {
            list_requested: true,
            placement_requested: Some((2, WindowPlacement::PinAhead)),
            ..default()
        };
        assert!(picker.take_list_request());
        assert!(!picker.take_list_request());
        assert_eq!(
            picker.take_placement_request(),
            Some((2, WindowPlacement::PinAhead))
        );
        assert_eq!(picker.take_placement_request(), None);
    }
}
