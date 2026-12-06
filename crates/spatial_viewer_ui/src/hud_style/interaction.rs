//! Hover and press looks, taken from Bevy's own [`Interaction`].
//!
//! Interactive HUD widgets ([`CapButton`](super::CapButton),
//! [`HudKey`](super::HudKey), [`HudToggle`](super::HudToggle)) require
//! [`HudInteraction`], which brings a [`Button`]: Bevy's UI focus pass sets
//! their [`Interaction`] from the node rectangle like any other HUD button,
//! and [`sync_hud_interactions`] copies it into the [`HudInteraction`] their
//! materials read. Lasting state (selected, on, engaged, disabled) lives in
//! each widget's spec.

use bevy::prelude::*;

/// Momentary pointer state a HUD widget's material shows. Written from the
/// node's [`Interaction`] when it changes; an app may also write it after
/// [`HudStateSystems`](super::HudStateSystems) to show a state on purpose.
#[derive(Component, Debug, Clone, Copy, Default, PartialEq, Eq)]
#[require(Button)]
pub struct HudInteraction {
    /// The pointer is over the widget.
    pub hovered: bool,
    /// A press on the widget is held.
    pub pressed: bool,
}

impl HudInteraction {
    /// Hovered or pressed: the widget should look awake.
    pub fn engaged(&self) -> bool {
        self.hovered || self.pressed
    }

    /// The state Bevy's `interaction` stands for.
    pub fn from_interaction(interaction: Interaction) -> Self {
        Self {
            hovered: interaction != Interaction::None,
            pressed: interaction == Interaction::Pressed,
        }
    }
}

/// Copy each widget's changed [`Interaction`] into its [`HudInteraction`].
pub fn sync_hud_interactions(
    mut widgets: Query<(&Interaction, &mut HudInteraction), Changed<Interaction>>,
) {
    for (interaction, mut state) in &mut widgets {
        state.set_if_neq(HudInteraction::from_interaction(*interaction));
    }
}
