//! Viewer-owned HUD tokens, built-in presets, and lenient theme resolution.
//!
//! Renderers consume resolved data. Server and user overrides share the
//! same theme specification and contrast checks.

mod contrast;
mod overrides;
mod presets;
mod tokens;
mod user_file;

pub use overrides::ResolvedTheme;
pub use presets::{ThemeRegistry, CLASSIC_PRESET_ID, DEFAULT_PRESET_ID};
pub use tokens::*;
pub use user_file::{UserThemeError, UserThemeFile};

#[cfg(test)]
mod tests;
