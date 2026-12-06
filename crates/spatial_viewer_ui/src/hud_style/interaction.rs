//! Momentary widget state HUD materials show.
//!
//! Widgets keep lasting state in their own components (a key's `selected`,
//! a cap's `engaged`). [`HudInteraction`] carries only the momentary state:
//! hover, a press in progress, and whether [`HudDisabled`] switches the
//! widget off.

use bevy::prelude::*;

/// Momentary pointer state of a HUD widget.
#[derive(Component, Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct HudInteraction {
    /// The pointer is over the widget.
    pub hovered: bool,
    /// A press on the widget is held.
    pub pressed: bool,
    /// The widget carries [`HudDisabled`]; every other flag is then false.
    pub disabled: bool,
}

impl HudInteraction {
    /// Hovered or pressed: the widget should look awake.
    pub fn engaged(&self) -> bool {
        self.hovered || self.pressed
    }
}

/// Switches a widget off: it shows its disabled look.
#[derive(Component, Debug, Clone, Copy, Default)]
pub struct HudDisabled;
