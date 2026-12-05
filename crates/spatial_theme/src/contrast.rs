use crate::{Gradient, InkTokens, Rgba, Theme};

const PRIMARY_MIN: f32 = 4.5;
const SUPPORTING_MIN: f32 = 3.0;

/// Linear-light luminance bounds after compositing. The interval covers
/// gradients interpolated in premultiplied linear light.
#[derive(Clone, Copy)]
struct Levels {
    min: f32,
    max: f32,
}

impl Levels {
    const BLACK: Self = Self { min: 0.0, max: 0.0 };

    fn gradient(self, stops: Gradient, opacity: f32) -> Self {
        let top = self.over(stops.top, opacity);
        let bottom = self.over(stops.bottom, opacity);
        Self {
            min: top.min.min(bottom.min),
            max: top.max.max(bottom.max),
        }
    }

    fn over(self, color: Rgba, opacity: f32) -> Self {
        let alpha = color.0[3] * opacity;
        let foreground = luminance(color) * alpha;
        Self {
            min: foreground + self.min * (1.0 - alpha),
            max: foreground + self.max * (1.0 - alpha),
        }
    }

    fn contrast(self, ink: Rgba) -> f32 {
        let foreground = luminance(ink);
        // Contrast is smallest where the backdrop is closest in luminance to
        // the ink, including any point inside a gradient's luminance range.
        let backdrop = foreground.clamp(self.min, self.max);
        let text = foreground * ink.0[3] + backdrop * (1.0 - ink.0[3]);
        (text.max(backdrop) + 0.05) / (text.min(backdrop) + 0.05)
    }
}

fn luminance(color: Rgba) -> f32 {
    let [r, g, b, _] = color.0;
    let linear = |channel: f32| {
        if channel <= 0.04045 {
            channel / 12.92
        } else {
            ((channel + 0.055) / 1.055).powf(2.4)
        }
    };
    0.2126 * linear(r) + 0.7152 * linear(g) + 0.0722 * linear(b)
}

fn readable(ink: &InkTokens, levels: Levels) -> bool {
    levels.contrast(ink.primary) >= PRIMARY_MIN
        && levels.contrast(ink.secondary) >= SUPPORTING_MIN
        && levels.contrast(ink.muted) >= SUPPORTING_MIN
}

fn surfaces(theme: &Theme) -> [(&'static str, Levels); 7] {
    let backdrop = Levels::BLACK.gradient(theme.void.background, 1.0);
    let surface = &theme.surface;
    [
        ("void.background", backdrop),
        (
            "surface.chassis",
            backdrop.gradient(surface.chassis, surface.chassis_alpha),
        ),
        (
            "surface.translucent",
            backdrop.gradient(surface.chassis, surface.translucent_alpha),
        ),
        ("surface.tray", backdrop.gradient(surface.tray, 1.0)),
        ("surface.well", backdrop.gradient(surface.sunken, 1.0)),
        ("surface.key", backdrop.gradient(surface.raised, 1.0)),
        ("meter.glass", backdrop.over(theme.meter.matrix.glass, 1.0)),
    ]
}

pub(crate) fn guard(theme: &mut Theme, preset: &Theme, warnings: &mut Vec<String>) {
    // Restoring an ink may expose an incompatible surface override, and a
    // restored surface may invalidate an ink that worked with the override.
    // Each pass only restores changed tokens, so it converges to the preset
    // in the worst case.
    loop {
        let surfaces = surfaces(theme);
        let ink = &mut theme.ink;
        restore_ink(
            &mut ink.primary,
            preset.ink.primary,
            "ink.primary",
            PRIMARY_MIN,
            &surfaces,
            warnings,
        );
        restore_ink(
            &mut ink.secondary,
            preset.ink.secondary,
            "ink.secondary",
            SUPPORTING_MIN,
            &surfaces,
            warnings,
        );
        restore_ink(
            &mut ink.muted,
            preset.ink.muted,
            "ink.muted",
            SUPPORTING_MIN,
            &surfaces,
            warnings,
        );
        if !repair_surfaces(theme, preset, warnings) {
            break;
        }
    }
}

fn restore_ink(
    color: &mut Rgba,
    preset: Rgba,
    field: &str,
    minimum: f32,
    surfaces: &[(&str, Levels)],
    warnings: &mut Vec<String>,
) {
    if *color == preset {
        return;
    }
    if let Some((surface, _)) = surfaces
        .iter()
        .find(|(_, levels)| levels.contrast(*color) < minimum)
    {
        *color = preset;
        warnings.push(format!(
            "{field} needs {minimum}:1 contrast on {surface}. Using preset ink."
        ));
    }
}

fn repair_surfaces(theme: &mut Theme, preset: &Theme, warnings: &mut Vec<String>) -> bool {
    let ink = &theme.ink;
    let mut changed = restore_stops(
        &mut theme.void.background,
        preset.void.background,
        ["void.background_top", "void.background_bottom"],
        |stops| readable(ink, Levels::BLACK.gradient(stops, 1.0)),
        warnings,
    );
    let backdrop = Levels::BLACK.gradient(theme.void.background, 1.0);
    let surface = &mut theme.surface;
    let preset = &preset.surface;

    let readable_chassis = |stops, opacity| {
        readable(ink, backdrop.gradient(stops, opacity))
            && readable(ink, backdrop.gradient(stops, surface.translucent_alpha))
    };
    if surface.chassis_alpha != preset.chassis_alpha
        && !readable_chassis(surface.chassis, surface.chassis_alpha)
        && (readable_chassis(surface.chassis, preset.chassis_alpha)
            || !readable_chassis(preset.chassis, surface.chassis_alpha))
    {
        surface.chassis_alpha = preset.chassis_alpha;
        warn_surface("surface.chassis_alpha", warnings);
        changed = true;
    }
    changed |= restore_stops(
        &mut surface.chassis,
        preset.chassis,
        ["surface.chassis_top", "surface.chassis_bottom"],
        |stops| readable_chassis(stops, surface.chassis_alpha),
        warnings,
    );

    for (stops, preset, fields) in [
        (
            &mut surface.tray,
            preset.tray,
            ["surface.tray_top", "surface.tray_bottom"],
        ),
        (
            &mut surface.sunken,
            preset.sunken,
            ["surface.well_top", "surface.well_bottom"],
        ),
        (
            &mut surface.raised,
            preset.raised,
            ["surface.key_top", "surface.key_bottom"],
        ),
    ] {
        changed |= restore_stops(
            stops,
            preset,
            fields,
            |stops| readable(ink, backdrop.gradient(stops, 1.0)),
            warnings,
        );
    }
    changed
}

fn restore_stops(
    stops: &mut Gradient,
    preset: Gradient,
    [top, bottom]: [&str; 2],
    readable: impl Fn(Gradient) -> bool,
    warnings: &mut Vec<String>,
) -> bool {
    let original = *stops;
    if original == preset || readable(original) {
        return false;
    }

    // Prefer restoring one stop if it fixes the gradient. Ties preserve the
    // top stop, which is the main face of the surface.
    let restore_bottom = Gradient::new(original.top, preset.bottom);
    let restore_top = Gradient::new(preset.top, original.bottom);
    *stops = if readable(restore_bottom) {
        restore_bottom
    } else if readable(restore_top) {
        restore_top
    } else {
        preset
    };
    if stops.top != original.top {
        warn_surface(top, warnings);
    }
    if stops.bottom != original.bottom {
        warn_surface(bottom, warnings);
    }
    true
}

fn warn_surface(field: &str, warnings: &mut Vec<String>) {
    warnings.push(format!(
        "{field} reduces text contrast. Using preset surface token."
    ));
}

#[cfg(test)]
pub(crate) fn contrast_by_surface(theme: &Theme) -> impl Iterator<Item = (&str, f32, f32)> + '_ {
    surfaces(theme).into_iter().map(|(name, surface)| {
        (
            name,
            surface.contrast(theme.ink.primary),
            surface.contrast(theme.ink.muted),
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn contrast_checks_the_interior_of_a_gradient() {
        let black = Rgba::hex(0);
        let white = Rgba::hex(0xffffff);
        let gray = Rgba::hex(0x757575);
        let levels = Levels::BLACK.gradient(Gradient::new(black, white), 1.0);
        assert!(Levels::BLACK.over(black, 1.0).contrast(gray) >= PRIMARY_MIN);
        assert!(Levels::BLACK.over(white, 1.0).contrast(gray) >= PRIMARY_MIN);
        assert_eq!(levels.contrast(gray), 1.0);
    }
}
