use spatial_api::{MeterDisplayStyle, ThemeColor, ThemeDomainSpec, ThemeSpec};

use crate::{contrast, AccentTokens, Rgba, Theme, ThemeRegistry};

/// Resolved theme and diagnostics callers can log or display.
#[derive(Debug, Clone, PartialEq)]
pub struct ResolvedTheme {
    /// Theme with all applicable overrides applied.
    pub theme: Theme,
    /// Unknown preset, invalid token, and contrast fallback diagnostics.
    pub warnings: Vec<String>,
}

impl ThemeRegistry {
    /// Resolve the server's named preset or the viewer's active preset.
    ///
    /// An unknown identifier produces a warning and falls through to the
    /// active preset or the default. Missing overrides inherit from the
    /// selected preset.
    pub fn resolve(active_preset: Option<&str>, spec: Option<&ThemeSpec>) -> ResolvedTheme {
        Self::resolve_with_base(
            active_preset,
            spec.and_then(|spec| spec.preset.as_deref()),
            spec,
        )
    }

    pub(crate) fn resolve_with_base(
        active_preset: Option<&str>,
        requested_preset: Option<&str>,
        spec: Option<&ThemeSpec>,
    ) -> ResolvedTheme {
        let mut warnings = Vec::new();
        let mut lookup = |id: &str| {
            let preset = Self::get(id);
            if preset.is_none() {
                warnings.push(format!("Unknown theme preset {id:?}."));
            }
            preset
        };
        let preset = requested_preset
            .and_then(&mut lookup)
            .or_else(|| active_preset.and_then(lookup))
            .unwrap_or_default();
        let mut theme = preset.clone();
        if let Some(spec) = spec {
            apply_spec(&mut theme, spec, &mut warnings);
            contrast::guard(&mut theme, &preset, &mut warnings);
        }
        ResolvedTheme { theme, warnings }
    }
}

fn apply_spec(theme: &mut Theme, spec: &ThemeSpec, warnings: &mut Vec<String>) {
    if let Some(name) = &spec.name {
        if name.trim().is_empty() {
            warnings.push("Ignoring empty theme name.".into());
        } else {
            theme.name.clone_from(name);
        }
    }
    if let Some(tokens) = &spec.void {
        color(&mut theme.void.background.top, tokens.background_top);
        color(&mut theme.void.background.bottom, tokens.background_bottom);
        color(&mut theme.void.grid_line, tokens.grid_line);
        color(&mut theme.void.orbital_arc, tokens.orbital_arc);
    }
    if let Some(tokens) = &spec.surface {
        let surface = &mut theme.surface;
        color(&mut surface.chassis.top, tokens.chassis_top);
        color(&mut surface.chassis.bottom, tokens.chassis_bottom);
        color(&mut surface.tray.top, tokens.tray_top);
        color(&mut surface.tray.bottom, tokens.tray_bottom);
        color(&mut surface.sunken.top, tokens.well_top);
        color(&mut surface.sunken.bottom, tokens.well_bottom);
        color(&mut surface.raised.top, tokens.key_top);
        color(&mut surface.raised.bottom, tokens.key_bottom);
        color(&mut theme.border.specular, tokens.specular);
        color(&mut theme.border.subtle, tokens.border_subtle);
        color(
            &mut theme.shape.chamfer_glow_start,
            tokens.chamfer_glow_start,
        );
        color(&mut theme.shape.chamfer_glow_end, tokens.chamfer_glow_end);
        for (target, source, maximum, field) in [
            (
                &mut surface.chassis_alpha,
                tokens.chassis_alpha,
                1.0,
                "surface.chassis_alpha",
            ),
            (
                &mut surface.grain_strength,
                tokens.grain_strength,
                1.0,
                "surface.grain_strength",
            ),
            (
                &mut theme.grille.opacity,
                tokens.perforation_strength,
                1.0,
                "surface.perforation_strength",
            ),
            (
                &mut theme.shape.chamfer_px,
                tokens.chamfer_px,
                48.0,
                "surface.chamfer_px",
            ),
            (
                &mut theme.shape.corner_radius_px,
                tokens.corner_radius_px,
                48.0,
                "surface.corner_radius_px",
            ),
            (
                &mut theme.shape.control_radius_px,
                tokens.control_radius_px,
                48.0,
                "surface.control_radius_px",
            ),
        ] {
            number(target, source, maximum, field, warnings);
        }
    }
    if let Some(tokens) = &spec.ink {
        color(&mut theme.ink.primary, tokens.primary);
        color(&mut theme.ink.secondary, tokens.secondary);
        color(&mut theme.ink.muted, tokens.muted);
        color(&mut theme.ink.inverse, tokens.inverse);
    }
    if let Some(tokens) = &spec.hardware {
        apply_domain(&mut theme.hardware.domain, tokens);
    }
    if let Some(tokens) = &spec.search {
        apply_domain(&mut theme.search.domain, tokens);
    }
    if let Some(tokens) = &spec.meter {
        let meter = &mut theme.meter;
        color(&mut meter.matrix.lit, tokens.lit);
        color(&mut meter.matrix.core, tokens.core);
        color(&mut meter.matrix.unlit, tokens.unlit);
        color(&mut meter.cursor, tokens.cursor);
        color(&mut meter.cursor_tip, tokens.cursor_tip);
        color(&mut meter.ramp[0], tokens.segment_1);
        color(&mut meter.ramp[1], tokens.segment_2);
        color(&mut meter.ramp[2], tokens.segment_3);
        let pitch = tokens.dot_pitch_px.filter(|pitch| {
            if *pitch <= 0.0 {
                warnings.push("Ignoring meter.dot_pitch_px. Expected a positive pitch.".into());
                return false;
            }
            true
        });
        number(
            &mut meter.matrix.dot_pitch_px,
            pitch,
            48.0,
            "meter.dot_pitch_px",
            warnings,
        );
        if let Some(rows) = tokens.dot_rows {
            if (1..=8).contains(&rows) {
                meter.matrix.dot_rows = rows;
            } else {
                warnings.push("Ignoring meter.dot_rows. Expected 1..=8.".into());
            }
        }
        if let Some(style) = tokens.style {
            if style == MeterDisplayStyle::Unknown {
                warnings.push("Ignoring unrecognized meter.style.".into());
            } else {
                meter.style = style;
            }
        }
    }
    if let Some(tokens) = &spec.axes {
        for (index, source) in [tokens.x, tokens.y, tokens.z].into_iter().enumerate() {
            color(&mut theme.axes.colors[index], source);
            color(&mut theme.axes.labels[index], source);
        }
        number(
            &mut theme.axes.neg_label_lift,
            tokens.neg_label_lift,
            1.0,
            "axes.neg_label_lift",
            warnings,
        );
    }
    if let Some(tokens) = &spec.status {
        color(&mut theme.status.live, tokens.live);
        color(&mut theme.status.warning, tokens.warning);
        color(&mut theme.status.error, tokens.error);
        color(&mut theme.status.ok, tokens.ok);
        color(&mut theme.section.dirty, tokens.warning);
        color(&mut theme.section.applied, tokens.ok);
        color(&mut theme.section.error, tokens.error);
    }
}

fn apply_domain(target: &mut AccentTokens, tokens: &ThemeDomainSpec) {
    color(&mut target.accent, tokens.accent);
    color(&mut target.glow, tokens.glow);
    color(&mut target.cap.top, tokens.cap_top);
    color(&mut target.cap.bottom, tokens.cap_bottom);
    color(&mut target.surface_tint, tokens.surface_tint);
    color(&mut target.led_off, tokens.led_off);
}

fn color(target: &mut Rgba, source: Option<ThemeColor>) {
    if let Some(source) = source {
        *target = source.into();
    }
}

fn number(
    target: &mut f32,
    source: Option<f32>,
    maximum: f32,
    field: &str,
    warnings: &mut Vec<String>,
) {
    if let Some(source) = source {
        if (0.0..=maximum).contains(&source) {
            *target = source;
        } else {
            warnings.push(format!("Ignoring {field}. Expected 0..={maximum}."));
        }
    }
}
