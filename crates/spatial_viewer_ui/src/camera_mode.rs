//! How a look-drag turns the camera: the "Camera" setting on the controls
//! sheet.

use bevy::prelude::*;
use spatial_api::ControlOption;

use crate::choice_control::{ComboChoices, ComboOwner, MenuCombobox};
use crate::hud_style::HudKey;
use crate::menu_style::{spawn_menu_text, MenuInk, MenuText};
use crate::{
    kit, set_text_if_neq, ButtonInteractionQuery, UiTextQuery, ViewerUiButton, ViewerUiText,
};

#[derive(Resource, Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum CameraMode {
    /// The horizon stays level, and looking up or down stops short of
    /// straight up or down.
    #[default]
    LevelHorizon,
    /// Turns around the camera's own axes, without a limit.
    FreeLook,
    /// Free look whose horizon eases back to level between turns.
    SelfLevelling,
}

impl CameraMode {
    pub const ALL: [Self; 3] = [Self::LevelHorizon, Self::FreeLook, Self::SelfLevelling];

    pub fn label(self) -> &'static str {
        match self {
            Self::LevelHorizon => "Level horizon",
            Self::FreeLook => "Free look",
            Self::SelfLevelling => "Free look, self-levelling",
        }
    }

    fn description(self) -> &'static str {
        match self {
            Self::LevelHorizon => {
                "The horizon always stays level. Looking up or down stops just short of \
                 straight up or down."
            }
            Self::FreeLook => {
                "Look anywhere, with no limit. The horizon can tilt, and the roll and level \
                 keys turn it."
            }
            Self::SelfLevelling => {
                "Look anywhere, with no limit. The horizon eases back to level when you stop \
                 turning, except near straight up or down."
            }
        }
    }

    /// The name it is saved under, which stays the same when labels change.
    pub fn key(self) -> &'static str {
        match self {
            Self::LevelHorizon => "level_horizon",
            Self::FreeLook => "free_look",
            Self::SelfLevelling => "self_levelling",
        }
    }

    pub fn from_key(key: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|mode| mode.key() == key)
    }

    fn choices(self) -> ComboChoices {
        ComboChoices {
            identity: "controls.camera".to_owned(),
            title: "Camera".to_owned(),
            options: Self::ALL
                .into_iter()
                .map(|mode| ControlOption {
                    value: mode.key().to_owned(),
                    label: mode.label().to_owned(),
                    detail: Some(mode.description().to_owned()),
                })
                .collect(),
            selected: self.key().to_owned(),
            disabled: Vec::new(),
        }
    }
}

/// The setting's row on the controls sheet, with what the mode does below.
pub(crate) fn spawn_camera_mode_row(sheet: &mut ChildSpawnerCommands) {
    sheet
        .spawn(Node {
            width: Val::Percent(100.0),
            align_items: AlignItems::Center,
            column_gap: Val::Px(12.0),
            ..default()
        })
        .with_children(|row| {
            row.spawn((Text::new("Camera"), MenuText::body(MenuInk::PRIMARY)));
            kit::spawn_dropdown_key(
                row,
                kit::KeySize::Row,
                Node {
                    min_width: Val::Px(180.0),
                    max_width: Val::Px(240.0),
                    flex_shrink: 0.0,
                    ..default()
                },
                ViewerUiButton::CameraModeOpen,
                ViewerUiText::CameraModeValue,
            );
            row.spawn(Node {
                flex_grow: 1.0,
                flex_basis: Val::Px(0.0),
                ..default()
            })
            .with_children(|cell| {
                spawn_menu_text(cell, ViewerUiText::CameraModeDescription, MenuInk::MUTED);
            });
        });
}

pub fn handle_camera_mode_buttons(
    mut mode: ResMut<CameraMode>,
    mut combo: ResMut<MenuCombobox>,
    buttons: ButtonInteractionQuery,
) {
    for (interaction, button) in &buttons {
        if *interaction != Interaction::Pressed {
            continue;
        }
        match *button {
            ViewerUiButton::CameraModeOpen => {
                combo.toggle(ComboOwner::CameraMode, mode.choices());
            }
            ViewerUiButton::MenuComboOption(row)
                if combo.owner() == Some(ComboOwner::CameraMode) =>
            {
                if let Some(picked) = combo
                    .pick(row)
                    .and_then(|(_, value)| CameraMode::from_key(&value))
                {
                    mode.set_if_neq(picked);
                }
            }
            _ => {}
        }
    }
}

pub fn update_camera_mode_ui(
    mode: Res<CameraMode>,
    combo: Res<MenuCombobox>,
    mut texts: UiTextQuery,
    mut keys: Query<(&ViewerUiButton, &mut HudKey)>,
) {
    for (mut text, kind) in &mut texts {
        match kind {
            ViewerUiText::CameraModeValue => set_text_if_neq(&mut text, mode.label()),
            ViewerUiText::CameraModeDescription => set_text_if_neq(&mut text, mode.description()),
            _ => {}
        }
    }
    let open = combo.owner() == Some(ComboOwner::CameraMode);
    for (button, mut key) in &mut keys {
        if matches!(button, ViewerUiButton::CameraModeOpen) {
            let next = key.with_selected(open);
            key.set_if_neq(next);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_camera_mode_is_picked_from_its_combobox() {
        let mut app = App::new();
        app.init_resource::<CameraMode>()
            .init_resource::<MenuCombobox>()
            .add_systems(
                Update,
                (handle_camera_mode_buttons, update_camera_mode_ui).chain(),
            );
        let mut press = |button: ViewerUiButton| {
            let key = app
                .world_mut()
                .spawn((Button, Interaction::Pressed, button))
                .id();
            app.update();
            app.world_mut().despawn(key);
            *app.world().resource::<CameraMode>()
        };
        for (row, mode) in CameraMode::ALL.into_iter().enumerate().rev() {
            press(ViewerUiButton::CameraModeOpen);
            assert_eq!(press(ViewerUiButton::MenuComboOption(row)), mode);
            assert_eq!(CameraMode::from_key(mode.key()), Some(mode));
        }
    }
}
