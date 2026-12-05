//! Themed HUD styling: the resolved theme resource and the shader-drawn
//! primitives widgets are built from.
//!
//! Spawn a [`Chassis`], [`DotMatrix`] or [`CapButton`] component on a UI
//! node. [`HudStylePlugin`] gives it the matching UI material and keeps that
//! material in step with the component, the node's size, the window scale
//! factor and [`HudTheme`], so changing the theme restyles every primitive.

mod cap_button;
mod chassis;
mod color;
mod dot_matrix;
mod fonts;
mod material;
mod shape;
mod theme;

use std::path::PathBuf;

use bevy::asset::embedded_asset;
use bevy::prelude::*;
use bevy::shader::load_shader_library;
use bevy::ui::UiSystems;
use bevy::ui_render::prelude::UiMaterialPlugin;

pub use cap_button::{
    cap_button_uniform, CapAccent, CapButton, CapButtonMaterial, CapButtonUniform, CapLed,
    CapState, CAP_TO_SEAT,
};
pub use chassis::{
    chassis_drop_shadow, chassis_uniform, Chassis, ChassisMaterial, ChassisSurface, ChassisUniform,
    GrilleRegion, CHAMFER_SOFTEN_PX,
};
pub use color::{srgb, srgb_lightened, srgb_scaled, srgb_with_alpha, ui_color};
pub use dot_matrix::{
    dot_matrix_uniform, pack_levels, ColumnLevel, DotMatrix, DotMatrixMaterial, DotMatrixUniform,
    MatrixFill, MatrixHead, MatrixLayout, MATRIX_PAD, MAX_LEVEL_COLUMNS, NEEDLE_OVERHANG_PX,
};
pub use fonts::{HudFonts, TextRole, DOTO, GEIST, GEIST_MONO};
pub use material::{sync_hud_materials, HudMaterialSpec, NodeMetrics};
pub use shape::{Corner, CornerShape};
pub use theme::{
    read_user_theme, sync_server_theme, HudTheme, HudThemePlugin, HudThemeSystems, ThemeLayers,
    USER_THEME_FILE_NAME,
};

/// Systems that create and update HUD materials, in [`PostUpdate`] after
/// layout.
#[derive(SystemSet, Debug, Clone, PartialEq, Eq, Hash)]
pub struct HudMaterialSystems;

/// Registers the HUD theme, its fonts, materials and shaders. Add it after
/// Bevy's text plugin so the fonts land in its font assets.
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
        fonts::add_embedded_fonts(app);
        app.add_plugins(HudThemePlugin {
            user_theme_path: self.user_theme_path.clone(),
        })
        .add_plugins((
            UiMaterialPlugin::<ChassisMaterial>::default(),
            UiMaterialPlugin::<DotMatrixMaterial>::default(),
            UiMaterialPlugin::<CapButtonMaterial>::default(),
        ))
        .configure_sets(PostUpdate, HudMaterialSystems.after(UiSystems::Layout))
        .add_systems(
            PostUpdate,
            (
                sync_hud_materials::<Chassis>,
                sync_hud_materials::<DotMatrix>,
                sync_hud_materials::<CapButton>,
            )
                .in_set(HudMaterialSystems),
        );
    }
}

#[cfg(test)]
mod tests;
