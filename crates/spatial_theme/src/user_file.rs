use std::{error::Error, fmt, fs, io, path::Path};

use serde::{Deserialize, Serialize};
use spatial_api::ThemeSpec;

use crate::{ResolvedTheme, ThemeRegistry};

/// JSON file containing a flat theme spec and an optional base preset.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct UserThemeFile {
    /// Base preset identifier. When recognized, it takes precedence over the spec's preset.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_base"
    )]
    pub base: Option<String>,
    /// Override fields at the top level of the JSON object.
    #[serde(flatten)]
    pub overrides: ThemeSpec,
}

impl UserThemeFile {
    /// Parse a JSON file at the path supplied by the viewer and resolve it.
    ///
    /// If neither preset identifier is set or recognized, inherit from
    /// the supplied active preset, then the default.
    pub fn load(
        path: impl AsRef<Path>,
        active_preset: Option<&str>,
    ) -> Result<ResolvedTheme, UserThemeError> {
        let data = fs::read(path).map_err(UserThemeError::Read)?;
        let file: Self = serde_json::from_slice(&data).map_err(UserThemeError::Parse)?;
        Ok(file.resolve(active_preset))
    }

    /// Resolve parsed file tokens with the same rules as server overrides.
    pub fn resolve(&self, active_preset: Option<&str>) -> ResolvedTheme {
        ThemeRegistry::resolve_from_presets(
            [
                self.base.as_deref(),
                self.overrides.preset.as_deref(),
                active_preset,
            ],
            Some(&self.overrides),
        )
    }
}

fn deserialize_base<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<String>, D::Error> {
    let value = Option::<serde_json::Value>::deserialize(deserializer)?;
    Ok(match value {
        Some(serde_json::Value::String(base)) => Some(base),
        _ => None,
    })
}

/// Failure to read or parse a user theme file.
#[derive(Debug)]
pub enum UserThemeError {
    /// The file could not be read.
    Read(io::Error),
    /// The file does not contain a JSON theme object.
    Parse(serde_json::Error),
}

impl fmt::Display for UserThemeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Read(error) => write!(f, "Could not read theme file: {error}"),
            Self::Parse(error) => write!(f, "Could not parse theme file: {error}"),
        }
    }
}

impl Error for UserThemeError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Read(error) => Some(error),
            Self::Parse(error) => Some(error),
        }
    }
}
