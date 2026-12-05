//! Themed HUD styling: the resolved theme resource and the shader-drawn
//! primitives widgets are built from.

mod theme;

pub use theme::{
    read_user_theme, sync_server_theme, HudTheme, HudThemePlugin, HudThemeSystems, ThemeLayers,
    USER_THEME_FILE_NAME,
};
