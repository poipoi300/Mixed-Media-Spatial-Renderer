use spatial_api::{
    MeterDisplayStyle, ThemeAxesSpec, ThemeColor, ThemeDomainSpec, ThemeMeterSpec, ThemeSpec,
    ThemeSurfaceSpec,
};

use crate::{contrast, AccentTokens, AxisTokens, MeterTokens, Rgba, Theme, ThemeRegistry};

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
        Self::resolve_from_presets(
            [spec.and_then(|spec| spec.preset.as_deref()), active_preset],
            spec,
        )
    }

    /// Apply a layer to an already resolved theme, restoring rejected tokens
    /// from that theme. The supplied base takes precedence over `spec.preset`.
    /// Supply a readable base to retain the contrast guarantees on fallback.
    pub fn resolve_over(base: &Theme, spec: &ThemeSpec) -> ResolvedTheme {
        let mut warnings = Vec::new();
        let mut theme = base.clone();
        apply_spec(&mut theme, spec, &mut warnings);
        contrast::guard(&mut theme, base, &mut warnings);
        ResolvedTheme { theme, warnings }
    }

    pub(crate) fn resolve_from_presets<const N: usize>(
        candidates: [Option<&str>; N],
        spec: Option<&ThemeSpec>,
    ) -> ResolvedTheme {
        let mut warnings = Vec::new();
        let mut base = None;
        for id in candidates.into_iter().flatten() {
            match Self::get(id) {
                Some(theme) => {
                    base.get_or_insert(theme);
                }
                None => warnings.push(format!("Unknown theme preset {id:?}.")),
            }
        }
        let base = base.unwrap_or_default();
        let theme = if let Some(spec) = spec {
            let resolved = Self::resolve_over(&base, spec);
            warnings.extend(resolved.warnings);
            resolved.theme
        } else {
            base
        };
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
        apply_surface(theme, tokens, warnings);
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
        apply_meter(&mut theme.meter, tokens, warnings);
    }
    if let Some(tokens) = &spec.axes {
        apply_axes(&mut theme.axes, tokens, warnings);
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

fn apply_surface(theme: &mut Theme, tokens: &ThemeSurfaceSpec, warnings: &mut Vec<String>) {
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

fn apply_meter(meter: &mut MeterTokens, tokens: &ThemeMeterSpec, warnings: &mut Vec<String>) {
    color(&mut meter.matrix.lit, tokens.lit);
    color(&mut meter.matrix.core, tokens.core);
    color(&mut meter.matrix.unlit, tokens.unlit);
    color(&mut meter.cursor, tokens.cursor);
    color(&mut meter.cursor_tip, tokens.cursor_tip);
    color(&mut meter.ramp[0], tokens.segment_1);
    color(&mut meter.ramp[1], tokens.segment_2);
    color(&mut meter.ramp[2], tokens.segment_3);
    if let Some(pitch) = tokens.dot_pitch_px {
        if pitch > 0.0 && pitch <= 48.0 {
            meter.matrix.dot_pitch_px = pitch;
        } else {
            warnings.push("Ignoring meter.dot_pitch_px. Expected a pitch in (0, 48].".into());
        }
    }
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

fn apply_axes(axes: &mut AxisTokens, tokens: &ThemeAxesSpec, warnings: &mut Vec<String>) {
    let base_lift = axes.neg_label_lift;
    number(
        &mut axes.neg_label_lift,
        tokens.neg_label_lift,
        1.0,
        "axes.neg_label_lift",
        warnings,
    );
    if axes.neg_label_lift != base_lift
        && ![Rgba::hex(0), Rgba::hex(0xffffff)]
            .into_iter()
            .any(|label| contrast::axis_label_is_readable(label, axes))
    {
        axes.neg_label_lift = base_lift;
        warnings.push(
            "axes.neg_label_lift prevents readable negative labels. Using base theme lift.".into(),
        );
    }
    for (index, (axis, label, field)) in [
        (tokens.x, tokens.x_label, "axes.x_label"),
        (tokens.y, tokens.y_label, "axes.y_label"),
        (tokens.z, tokens.z_label, "axes.z_label"),
    ]
    .into_iter()
    .enumerate()
    {
        let base_axis = axes.colors[index];
        color(&mut axes.colors[index], axis);
        if let Some(label) = label.map(Rgba::from) {
            if contrast::axis_label_is_readable(label, axes) {
                axes.labels[index] = label;
                continue;
            }
            warnings.push(format!(
                "{field} needs 6.5:1 contrast on the gizmo halo. Using the base or derived label color."
            ));
        }
        // A changed axis color gets a label derived from it; otherwise the
        // base label stays unless a lift change made it unreadable.
        if axes.colors[index] == base_axis
            && contrast::axis_label_is_readable(axes.labels[index], axes)
        {
            continue;
        }
        match contrast::derive_axis_label(axes.colors[index], axes) {
            Some(derived) => axes.labels[index] = derived,
            None => warnings.push(format!(
                "{field} has no readable color on the gizmo halo. Keeping the base label color."
            )),
        }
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
