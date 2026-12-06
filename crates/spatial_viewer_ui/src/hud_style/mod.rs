//! Themed HUD styling: the resolved theme resource and the shader-drawn
//! primitives widgets are built from.
//!
//! Spawn a [`Chassis`], [`DotMatrix`], [`CapButton`], [`HudKey`],
//! [`HudSegmented`], [`HudToggle`] or [`StatusLamp`] component on a UI node.
//! [`HudStylePlugin`] gives it the matching UI material and keeps that
//! material in step with the component, the node's size, the window scale
//! factor, its [`HudInteraction`] and [`HudTheme`], so changing the theme
//! restyles every primitive.
//!
//! Widgets share one input path, described on [`HudInteraction`]:
//! shape-aware hover and press, keyboard focus, [`HudActivated`] messages
//! and slider drag, wheel and arrow-key handling. [`EngravedLabel`] lays out the
//! design's tracked uppercase labels.

mod cap_button;
mod chassis;
mod color;
mod controls;
mod dot_matrix;
mod fonts;
mod interaction;
mod label;
mod material;
mod shape;
mod theme;

use std::path::PathBuf;

use bevy::asset::{embedded_asset, AssetEventSystems};
use bevy::input::InputSystems;
use bevy::prelude::*;
use bevy::shader::load_shader_library;
use bevy::ui::UiSystems;
use bevy::ui_render::prelude::UiMaterialPlugin;

pub use cap_button::{
    cap_button_uniform, CapButton, CapButtonMaterial, CapButtonUniform, CapLed, HudAccent,
    CAP_TO_SEAT,
};
pub use chassis::{
    chassis_drop_shadow, chassis_uniform, css_blur, css_shadow, floating_drop_shadow,
    place_grille_slots, Chassis, ChassisMaterial, ChassisSurface, ChassisUniform, GrilleRegion,
    GrilleSlot, CHAMFER_SOFTEN_PX,
};
pub use color::{srgb, srgb_lightened, srgb_scaled, srgb_with_alpha, ui_color};
pub use controls::{
    apply_control_activations, key_shadow, key_uniform, lamp_uniform, segmented_uniform,
    style_key_labels, sync_key_pips, sync_segments, toggle_uniform, ControlMaterial,
    ControlUniform, HudKey, HudKeyLabel, HudKeyPip, HudSegment, HudSegmented, HudToggle, KeyStyle,
    LampTone, StatusLamp,
};
pub use dot_matrix::{
    dot_matrix_uniform, pack_levels, ColumnLevel, DotMatrix, DotMatrixMaterial, DotMatrixUniform,
    MatrixFill, MatrixHead, MatrixLayout, MATRIX_PAD, MAX_LEVEL_COLUMNS, NEEDLE_OVERHANG_PX,
};
pub use fonts::{HudFonts, TextRole, DOTO, GEIST, GEIST_MONO};
pub use interaction::{
    drag_hud_sliders, node_point, pointer_over_wheel_control, route_focus_keys, scroll_hud_sliders,
    set_slider_value, sync_focus_rings, sync_slider_displays, trim_hud_hits,
    update_hud_interactions, HudActivated, HudDisabled, HudFocus, HudFocusable, HudHitShape,
    HudInteraction, HudSlider, HudSliderInput,
};
pub use label::{layout_engraved_labels, EngravedGlyph, EngravedLabel, LabelInk};
pub use material::{
    release_hud_materials, sync_hud_corners, sync_hud_materials, HudMaterialOwner, HudMaterialSpec,
    NodeMetrics,
};
pub use shape::{Corner, CornerShape};
pub use theme::{
    read_user_theme, sync_server_theme, HudTheme, HudThemePlugin, HudThemeSystems, ThemeLayers,
    USER_THEME_FILE_NAME,
};

/// Systems that turn this frame's pointer and keyboard input into widget
/// state, in [`PreUpdate`] after Bevy's UI focus pass and before the viewer
/// samples [`UiInputCapture`](crate::UiInputCapture) and reads its key
/// bindings.
#[derive(SystemSet, Debug, Clone, PartialEq, Eq, Hash)]
pub struct HudInputSystems;

/// Systems that bring node styles (corner radii, labels, segment and slider
/// displays, focus rings) in step with specs and the theme, in
/// [`PostUpdate`] before layout.
#[derive(SystemSet, Debug, Clone, PartialEq, Eq, Hash)]
pub struct HudLayoutSystems;

/// Systems that create and update HUD materials, in [`PostUpdate`] after
/// layout and before Bevy turns queued asset changes into events, so a
/// material change renders in the frame that caused it.
#[derive(SystemSet, Debug, Clone, PartialEq, Eq, Hash)]
pub struct HudMaterialSystems;

/// Registers the HUD theme, its fonts, materials, shaders and input
/// handling. Add it after Bevy's input and text plugins so the fonts land
/// in its font assets.
pub struct HudStylePlugin {
    /// Location of the user theme file; `None` skips that layer.
    pub user_theme_path: Option<PathBuf>,
}

impl Plugin for HudStylePlugin {
    fn build(&self, app: &mut App) {
        load_shader_library!(app, "shaders/hud_common.wgsl");
        embedded_asset!(app, "shaders/chassis.wgsl");
        embedded_asset!(app, "shaders/dot_matrix.wgsl");
        embedded_asset!(app, "shaders/cap_button.wgsl");
        embedded_asset!(app, "shaders/control.wgsl");
        fonts::add_embedded_fonts(app);
        app.add_plugins(HudThemePlugin {
            user_theme_path: self.user_theme_path.clone(),
        })
        .add_plugins((
            UiMaterialPlugin::<ChassisMaterial>::default(),
            UiMaterialPlugin::<DotMatrixMaterial>::default(),
            UiMaterialPlugin::<CapButtonMaterial>::default(),
            UiMaterialPlugin::<ControlMaterial>::default(),
        ))
        .init_resource::<HudFocus>()
        .add_message::<HudActivated>()
        .add_message::<HudSliderInput>();
        add_input_systems(app);
        add_style_systems(app);
    }
}

fn add_input_systems(app: &mut App) {
    app.configure_sets(
        PreUpdate,
        HudInputSystems
            .after(InputSystems)
            .after(UiSystems::Focus)
            .before(crate::update_ui_input_capture)
            .before(crate::update_control_input_state),
    )
    .add_systems(
        PreUpdate,
        (
            (
                trim_hud_hits::<Chassis>,
                trim_hud_hits::<CapButton>,
                trim_hud_hits::<HudKey>,
                trim_hud_hits::<HudToggle>,
            ),
            update_hud_interactions,
            route_focus_keys,
            (drag_hud_sliders, scroll_hud_sliders),
            apply_control_activations,
        )
            .chain()
            .in_set(HudInputSystems),
    );
}

/// Corner, release and material systems for each spec, in that order.
macro_rules! spec_systems {
    ($($spec:ty),*) => {
        (
            ($(sync_hud_corners::<$spec>,)*),
            ($(release_hud_materials::<$spec>,)*),
            ($(sync_hud_materials::<$spec>,)*),
        )
    };
}

fn add_style_systems(app: &mut App) {
    let (corners, releases, materials) = spec_systems!(
        Chassis,
        DotMatrix,
        CapButton,
        HudKey,
        HudSegmented,
        HudToggle,
        StatusLamp
    );
    app.configure_sets(PostUpdate, HudLayoutSystems.before(UiSystems::Prepare))
        .configure_sets(
            PostUpdate,
            HudMaterialSystems
                .after(UiSystems::Layout)
                .before(AssetEventSystems),
        )
        .add_systems(
            PostUpdate,
            (
                corners,
                layout_engraved_labels,
                (sync_segments, sync_key_pips).chain(),
                style_key_labels,
                sync_slider_displays,
                sync_focus_rings,
            )
                .in_set(HudLayoutSystems),
        )
        .add_systems(
            PostUpdate,
            (place_grille_slots, releases, materials)
                .chain()
                .in_set(HudMaterialSystems),
        );
}

#[cfg(test)]
mod tests;
