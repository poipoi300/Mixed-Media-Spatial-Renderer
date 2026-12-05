//! Extensible viewer theme wire contract.
//!
//! The viewer owns its built-in themes and layout defaults, while any API
//! server can optionally supply a [`ThemeSpec`] on [`crate::ControlPanel`] to
//! select a viewer preset, tweak individual tokens, or provide a complete
//! custom palette. Every field is optional and leniently deserialized so a
//! malformed color or future enum value from a remote server never breaks a
//! catalog snapshot.

use serde::{Deserialize, Deserializer, Serialize, Serializer};

/// A validated 8-bit sRGB + alpha color (`#RGB`, `#RGBA`, `#RRGGBB`, or
/// `#RRGGBBAA` on the wire).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ThemeColor {
    pub r: u8,
    pub g: u8,
    pub b: u8,
    pub a: u8,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ThemeColorError {
    pub input: String,
}

impl std::fmt::Display for ThemeColorError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "invalid hex color {:?}: expected #RGB, #RGBA, #RRGGBB, or #RRGGBBAA",
            self.input
        )
    }
}

impl std::error::Error for ThemeColorError {}

impl ThemeColor {
    pub const fn rgb(r: u8, g: u8, b: u8) -> Self {
        Self { r, g, b, a: 255 }
    }

    pub const fn rgba(r: u8, g: u8, b: u8, a: u8) -> Self {
        Self { r, g, b, a }
    }

    /// Parse `#RGB`, `#RGBA`, `#RRGGBB`, or `#RRGGBBAA` (ASCII hex).
    pub fn parse(input: &str) -> Result<Self, ThemeColorError> {
        let trimmed = input.trim();
        let Some(hex) = trimmed.strip_prefix('#') else {
            return Err(ThemeColorError {
                input: input.to_owned(),
            });
        };
        let bytes = hex.as_bytes();
        let err = || ThemeColorError {
            input: input.to_owned(),
        };
        match bytes.len() {
            3 => Ok(Self {
                r: expand_nibble(parse_hex_digit(bytes[0]).ok_or_else(err)?),
                g: expand_nibble(parse_hex_digit(bytes[1]).ok_or_else(err)?),
                b: expand_nibble(parse_hex_digit(bytes[2]).ok_or_else(err)?),
                a: 255,
            }),
            4 => Ok(Self {
                r: expand_nibble(parse_hex_digit(bytes[0]).ok_or_else(err)?),
                g: expand_nibble(parse_hex_digit(bytes[1]).ok_or_else(err)?),
                b: expand_nibble(parse_hex_digit(bytes[2]).ok_or_else(err)?),
                a: expand_nibble(parse_hex_digit(bytes[3]).ok_or_else(err)?),
            }),
            6 => Ok(Self {
                r: parse_hex_byte(bytes[0], bytes[1]).ok_or_else(err)?,
                g: parse_hex_byte(bytes[2], bytes[3]).ok_or_else(err)?,
                b: parse_hex_byte(bytes[4], bytes[5]).ok_or_else(err)?,
                a: 255,
            }),
            8 => Ok(Self {
                r: parse_hex_byte(bytes[0], bytes[1]).ok_or_else(err)?,
                g: parse_hex_byte(bytes[2], bytes[3]).ok_or_else(err)?,
                b: parse_hex_byte(bytes[4], bytes[5]).ok_or_else(err)?,
                a: parse_hex_byte(bytes[6], bytes[7]).ok_or_else(err)?,
            }),
            _ => Err(err()),
        }
    }

    /// Normalized `[r, g, b, a]` in `0.0..=1.0` (sRGB space).
    pub fn to_srgba_f32(self) -> [f32; 4] {
        [
            f32::from(self.r) / 255.0,
            f32::from(self.g) / 255.0,
            f32::from(self.b) / 255.0,
            f32::from(self.a) / 255.0,
        ]
    }

    pub fn to_hex(self) -> String {
        if self.a == 255 {
            format!("#{:02x}{:02x}{:02x}", self.r, self.g, self.b)
        } else {
            format!("#{:02x}{:02x}{:02x}{:02x}", self.r, self.g, self.b, self.a)
        }
    }
}

fn parse_hex_digit(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

fn expand_nibble(nibble: u8) -> u8 {
    (nibble << 4) | nibble
}

fn parse_hex_byte(high: u8, low: u8) -> Option<u8> {
    Some((parse_hex_digit(high)? << 4) | parse_hex_digit(low)?)
}

impl Serialize for ThemeColor {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.to_hex())
    }
}

impl<'de> Deserialize<'de> for ThemeColor {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = String::deserialize(deserializer)?;
        Self::parse(&raw).map_err(serde::de::Error::custom)
    }
}

/// Deserializes an optional string, ignoring any non-string wire value.
fn deserialize_lenient_string<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<String>, D::Error> {
    let raw: Option<serde_json::Value> = Option::deserialize(deserializer)?;
    let Some(serde_json::Value::String(text)) = raw else {
        return Ok(None);
    };
    Ok(Some(text))
}

/// Deserializes an optional hex color, silently falling back to `None` when a
/// remote server sends an unrecognized or malformed color string so a theme
/// typo never drops a projection snapshot.
fn deserialize_lenient_color<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<ThemeColor>, D::Error> {
    let raw: Option<serde_json::Value> = Option::deserialize(deserializer)?;
    let Some(serde_json::Value::String(text)) = raw else {
        return Ok(None);
    };
    Ok(ThemeColor::parse(&text).ok())
}

/// Preserve numbers for range validation when applying the theme.
fn deserialize_lenient_f32<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<f32>, D::Error> {
    let raw = serde_json::Value::deserialize(deserializer)?;
    Ok(raw.as_f64().map(|value| value as f32))
}

fn deserialize_lenient_dot_rows<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<u8>, D::Error> {
    let raw = serde_json::Value::deserialize(deserializer)?;
    let serde_json::Value::Number(number) = raw else {
        return Ok(None);
    };
    // Zero preserves the presence of a number outside the field's integer
    // representation. The resolver rejects it along with any invalid count.
    Ok(Some(
        number
            .as_u64()
            .and_then(|rows| u8::try_from(rows).ok())
            .unwrap_or(0),
    ))
}

/// Deserializes an optional [`MeterDisplayStyle`], ignoring non-string wire
/// values while mapping unrecognized strings to [`MeterDisplayStyle::Unknown`].
pub(crate) fn deserialize_lenient_meter_style<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<MeterDisplayStyle>, D::Error> {
    let raw: Option<serde_json::Value> = Option::deserialize(deserializer)?;
    let Some(value @ serde_json::Value::String(_)) = raw else {
        return Ok(None);
    };
    Ok(serde_json::from_value(value).ok())
}

/// Deserializes a nested theme token group only when the wire value is a JSON
/// object, leaving sibling groups intact when one group is malformed.
fn deserialize_lenient_subspec<'de, D, T>(deserializer: D) -> Result<Option<T>, D::Error>
where
    D: Deserializer<'de>,
    T: for<'a> Deserialize<'a>,
{
    let raw: Option<serde_json::Value> = Option::deserialize(deserializer)?;
    let Some(value @ serde_json::Value::Object(_)) = raw else {
        return Ok(None);
    };
    Ok(serde_json::from_value(value).ok())
}

/// Deserializes an optional [`ThemeSpec`] on [`crate::ControlPanel`], falling
/// back to `None` if `theme` is not a JSON object so malformed remote theme
/// payloads never drop a snapshot.
pub(crate) fn deserialize_lenient_theme<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<ThemeSpec>, D::Error> {
    deserialize_lenient_subspec(deserializer)
}

/// Visual rendering style for numeric sliders and meters.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MeterDisplayStyle {
    #[default]
    Matrix,
    Bar,
    Segmented,
    #[serde(other)]
    Unknown,
}

impl MeterDisplayStyle {
    pub const fn as_wire_str(self) -> &'static str {
        match self {
            Self::Matrix => "matrix",
            Self::Bar => "bar",
            Self::Segmented => "segmented",
            Self::Unknown => "unknown",
        }
    }
}

/// Partial or complete theme description that an API server may attach to a
/// [`crate::ControlPanel`], or that a user may load from a JSON theme file.
///
/// Omitted or invalid fields inherit from the viewer's selected base theme.
/// Numeric ranges are checked when the viewer applies the spec.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ThemeSpec {
    /// Named viewer-owned preset (`"basalt_tungsten"` or `"classic"`).
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_lenient_string"
    )]
    pub preset: Option<String>,
    /// Human-readable label shown in the viewer's Appearance menu when an API
    /// provides a custom theme.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_lenient_string"
    )]
    pub name: Option<String>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_lenient_subspec"
    )]
    pub void: Option<ThemeVoidSpec>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_lenient_subspec"
    )]
    pub surface: Option<ThemeSurfaceSpec>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_lenient_subspec"
    )]
    pub ink: Option<ThemeInkSpec>,
    /// Primary tactile hardware domain (active mode caps, dock buttons,
    /// live LEDs, slider cursor needle).
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_lenient_subspec"
    )]
    pub hardware: Option<ThemeDomainSpec>,
    /// Search, selection, and staged-edit domain (search controls, match
    /// beacon, selected billboard halo, staged Apply/Discard strip).
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_lenient_subspec"
    )]
    pub search: Option<ThemeDomainSpec>,
    /// Numeric dot-matrix display & telemetry meter domain.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_lenient_subspec"
    )]
    pub meter: Option<ThemeMeterSpec>,
    /// World axis indicator colors (X, Y, Z) and negative-pole contrast lift.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_lenient_subspec"
    )]
    pub axes: Option<ThemeAxesSpec>,
    /// Semantic status colors.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_lenient_subspec"
    )]
    pub status: Option<ThemeStatusSpec>,
}

impl ThemeSpec {
    pub fn is_empty(&self) -> bool {
        self.preset.is_none()
            && self.name.is_none()
            && self.void.is_none()
            && self.surface.is_none()
            && self.ink.is_none()
            && self.hardware.is_none()
            && self.search.is_none()
            && self.meter.is_none()
            && self.axes.is_none()
            && self.status.is_none()
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ThemeVoidSpec {
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_lenient_color"
    )]
    pub background_top: Option<ThemeColor>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_lenient_color"
    )]
    pub background_bottom: Option<ThemeColor>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_lenient_color"
    )]
    pub grid_line: Option<ThemeColor>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_lenient_color"
    )]
    pub orbital_arc: Option<ThemeColor>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ThemeSurfaceSpec {
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_lenient_color"
    )]
    pub chassis_top: Option<ThemeColor>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_lenient_color"
    )]
    pub chassis_bottom: Option<ThemeColor>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_lenient_f32"
    )]
    pub chassis_alpha: Option<f32>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_lenient_color"
    )]
    pub tray_top: Option<ThemeColor>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_lenient_color"
    )]
    pub tray_bottom: Option<ThemeColor>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_lenient_color"
    )]
    pub well_top: Option<ThemeColor>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_lenient_color"
    )]
    pub well_bottom: Option<ThemeColor>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_lenient_color"
    )]
    pub key_top: Option<ThemeColor>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_lenient_color"
    )]
    pub key_bottom: Option<ThemeColor>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_lenient_color"
    )]
    pub specular: Option<ThemeColor>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_lenient_color"
    )]
    pub border_subtle: Option<ThemeColor>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_lenient_f32"
    )]
    pub grain_strength: Option<f32>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_lenient_f32"
    )]
    pub perforation_strength: Option<f32>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_lenient_f32"
    )]
    pub chamfer_px: Option<f32>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_lenient_color"
    )]
    pub chamfer_glow_start: Option<ThemeColor>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_lenient_color"
    )]
    pub chamfer_glow_end: Option<ThemeColor>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_lenient_f32"
    )]
    pub corner_radius_px: Option<f32>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_lenient_f32"
    )]
    pub control_radius_px: Option<f32>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ThemeInkSpec {
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_lenient_color"
    )]
    pub primary: Option<ThemeColor>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_lenient_color"
    )]
    pub secondary: Option<ThemeColor>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_lenient_color"
    )]
    pub muted: Option<ThemeColor>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_lenient_color"
    )]
    pub inverse: Option<ThemeColor>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ThemeDomainSpec {
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_lenient_color"
    )]
    pub accent: Option<ThemeColor>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_lenient_color"
    )]
    pub glow: Option<ThemeColor>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_lenient_color"
    )]
    pub cap_top: Option<ThemeColor>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_lenient_color"
    )]
    pub cap_bottom: Option<ThemeColor>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_lenient_color"
    )]
    pub surface_tint: Option<ThemeColor>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_lenient_color"
    )]
    pub led_off: Option<ThemeColor>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ThemeMeterSpec {
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_lenient_color"
    )]
    pub lit: Option<ThemeColor>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_lenient_color"
    )]
    pub core: Option<ThemeColor>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_lenient_color"
    )]
    pub unlit: Option<ThemeColor>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_lenient_color"
    )]
    pub cursor: Option<ThemeColor>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_lenient_color"
    )]
    pub cursor_tip: Option<ThemeColor>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_lenient_color"
    )]
    pub segment_1: Option<ThemeColor>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_lenient_color"
    )]
    pub segment_2: Option<ThemeColor>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_lenient_color"
    )]
    pub segment_3: Option<ThemeColor>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_lenient_f32"
    )]
    pub dot_pitch_px: Option<f32>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_lenient_dot_rows"
    )]
    pub dot_rows: Option<u8>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_lenient_meter_style"
    )]
    pub style: Option<MeterDisplayStyle>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ThemeAxesSpec {
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_lenient_color"
    )]
    pub x: Option<ThemeColor>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_lenient_color"
    )]
    pub y: Option<ThemeColor>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_lenient_color"
    )]
    pub z: Option<ThemeColor>,
    /// Optional X label color, subject to contrast against the gizmo halo.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_lenient_color"
    )]
    pub x_label: Option<ThemeColor>,
    /// Optional Y label color, subject to contrast against the gizmo halo.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_lenient_color"
    )]
    pub y_label: Option<ThemeColor>,
    /// Optional Z label color, subject to contrast against the gizmo halo.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_lenient_color"
    )]
    pub z_label: Option<ThemeColor>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_lenient_f32"
    )]
    pub neg_label_lift: Option<f32>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ThemeStatusSpec {
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_lenient_color"
    )]
    pub live: Option<ThemeColor>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_lenient_color"
    )]
    pub warning: Option<ThemeColor>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_lenient_color"
    )]
    pub error: Option<ThemeColor>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_lenient_color"
    )]
    pub ok: Option<ThemeColor>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn theme_color_parses_all_hex_forms_and_rejects_bad_input() {
        assert_eq!(
            ThemeColor::parse("#f43").unwrap(),
            ThemeColor::rgb(255, 68, 51)
        );
        assert_eq!(
            ThemeColor::parse("#f438").unwrap(),
            ThemeColor::rgba(255, 68, 51, 136)
        );
        assert_eq!(
            ThemeColor::parse("#ff4633").unwrap(),
            ThemeColor::rgb(255, 70, 51)
        );
        assert_eq!(
            ThemeColor::parse("#8EC5D9CC").unwrap(),
            ThemeColor::rgba(142, 197, 217, 204)
        );
        assert_eq!(ThemeColor::rgb(255, 70, 51).to_hex(), "#ff4633");
        assert_eq!(ThemeColor::rgba(142, 197, 217, 204).to_hex(), "#8ec5d9cc");
        assert!(ThemeColor::parse("ff4633").is_err());
        assert!(ThemeColor::parse("#12345").is_err());
        assert!(ThemeColor::parse("#gggggg").is_err());
    }

    #[test]
    fn theme_spec_keeps_numbers_for_range_validation() {
        let json = r##"{
            "preset": "basalt_tungsten",
            "hardware": { "accent": "#ff4633", "glow": "not-a-color" },
            "surface": { "chassis_alpha": 1.8, "chamfer_px": -4.0, "corner_radius_px": 14.0, "control_radius_px": 49.0 },
            "meter": { "lit": "#8ec5d9", "dot_rows": 9, "style": "future_oscilloscope" }
        }"##;
        let spec: ThemeSpec = serde_json::from_str(json).unwrap();
        assert_eq!(spec.preset.as_deref(), Some("basalt_tungsten"));
        let hw = spec.hardware.unwrap();
        assert_eq!(hw.accent, Some(ThemeColor::rgb(255, 70, 51)));
        assert_eq!(hw.glow, None);
        let surf = spec.surface.unwrap();
        assert_eq!(surf.chassis_alpha, Some(1.8));
        assert_eq!(surf.chamfer_px, Some(-4.0));
        assert_eq!(surf.corner_radius_px, Some(14.0));
        assert_eq!(surf.control_radius_px, Some(49.0));
        let meter = spec.meter.unwrap();
        assert_eq!(meter.lit, Some(ThemeColor::rgb(142, 197, 217)));
        assert_eq!(meter.dot_rows, Some(9));
        assert_eq!(meter.style, Some(MeterDisplayStyle::Unknown));
    }

    #[test]
    fn dot_rows_retains_invalid_numbers_and_ignores_other_types() {
        for (value, expected) in [
            (serde_json::json!(-1), Some(0)),
            (serde_json::json!(2.5), Some(0)),
            (serde_json::json!(256), Some(0)),
            (serde_json::json!("4"), None),
            (serde_json::json!(4), Some(4)),
        ] {
            let spec: ThemeMeterSpec =
                serde_json::from_value(serde_json::json!({"dot_rows": value})).unwrap();
            assert_eq!(spec.dot_rows, expected);
        }
    }

    #[test]
    fn theme_spec_round_trips_cleanly() {
        let spec = ThemeSpec {
            preset: Some("basalt_tungsten".to_owned()),
            name: Some("Studio Custom".to_owned()),
            hardware: Some(ThemeDomainSpec {
                accent: Some(ThemeColor::rgb(255, 70, 51)),
                ..Default::default()
            }),
            meter: Some(ThemeMeterSpec {
                lit: Some(ThemeColor::rgb(142, 197, 217)),
                dot_rows: Some(4),
                dot_pitch_px: Some(5.0),
                style: Some(MeterDisplayStyle::Matrix),
                ..Default::default()
            }),
            axes: Some(ThemeAxesSpec {
                x_label: Some(ThemeColor::rgb(255, 180, 170)),
                ..Default::default()
            }),
            ..Default::default()
        };
        let encoded = serde_json::to_string(&spec).unwrap();
        let decoded: ThemeSpec = serde_json::from_str(&encoded).unwrap();
        assert_eq!(spec, decoded);
    }

    #[test]
    fn malformed_theme_fields_preserve_valid_sibling_tokens_and_snapshot() {
        use crate::CatalogSnapshot;
        use serde_json::json;

        for bad_fields in [
            json!({"preset": 12}),
            json!({"name": ["bad"]}),
            json!({"surface": "not an object"}),
            json!({"meter": {"style": ["matrix"]}}),
        ] {
            let mut theme = json!({"ink": {"primary": "#123"}});
            theme
                .as_object_mut()
                .unwrap()
                .extend(bad_fields.as_object().unwrap().clone());
            let payload = json!({
                "panel": {"theme": theme},
                "projection": {"offset": 0, "limit": 10, "total": 0, "points": []}
            });
            let snapshot: CatalogSnapshot = serde_json::from_value(payload).unwrap();
            assert_eq!(
                snapshot.panel.theme.unwrap().ink.unwrap().primary,
                Some(ThemeColor::rgb(17, 34, 51))
            );
        }

        // Non-object `panel.theme` drops only the theme, never the snapshot.
        let payload = json!({
            "panel": {"theme": 42},
            "projection": {"offset": 0, "limit": 10, "total": 0, "points": []}
        });
        let snapshot: CatalogSnapshot = serde_json::from_value(payload).unwrap();
        assert!(snapshot.panel.theme.is_none());
    }
}
