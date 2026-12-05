use crate::{AxisTokens, Gradient, InkTokens, Rgba, Theme};

const PRIMARY_MIN: f32 = 4.5;
const SUPPORTING_MIN: f32 = 3.0;
const AXIS_LABEL_MIN: f32 = 6.5;

fn linear(channel: f32) -> f32 {
    if channel <= 0.04045 {
        channel / 12.92
    } else {
        ((channel + 0.055) / 1.055).powf(2.4)
    }
}

fn luminance([r, g, b]: [f32; 3]) -> f32 {
    0.2126 * linear(r) + 0.7152 * linear(g) + 0.0722 * linear(b)
}

fn rgb(Rgba([r, g, b, _]): Rgba) -> [f32; 3] {
    [r, g, b]
}

fn ratio(brighter: f32, darker: f32) -> f32 {
    (brighter + 0.05) / (darker + 0.05)
}

fn mix(background: f32, foreground: f32, alpha: f32) -> f32 {
    background * (1.0 - alpha) + foreground * alpha
}

#[derive(Clone, Copy)]
struct Range {
    min: f32,
    max: f32,
}

impl Range {
    const BLACK: Self = Self { min: 0.0, max: 0.0 };

    fn over(self, foreground: f32, alpha: f32) -> Self {
        Self {
            min: mix(self.min, foreground, alpha),
            max: mix(self.max, foreground, alpha),
        }
    }

    fn union(self, other: Self) -> Self {
        Self {
            min: self.min.min(other.min),
            max: self.max.max(other.max),
        }
    }

    fn linear_contrast(self, ink: Rgba) -> f32 {
        let foreground = luminance(rgb(ink));
        // The smallest ratio is at the nearest luminance, which can be
        // inside a gradient even when both endpoints contrast with the ink.
        let backdrop = foreground.clamp(self.min, self.max);
        let text = mix(backdrop, foreground, ink.0[3]);
        ratio(text.max(backdrop), text.min(backdrop))
    }

    fn contrast_bound(self, ink: Self) -> f32 {
        if ink.min > self.max {
            ratio(ink.min, self.max)
        } else if self.min > ink.max {
            ratio(self.min, ink.max)
        } else {
            1.0
        }
    }
}

#[derive(Clone, Copy)]
struct Backdrop {
    layers: [Gradient; 4],
    len: usize,
}

impl Backdrop {
    const BLACK: Self = Self {
        layers: [Gradient::solid(Rgba::new(0.0, 0.0, 0.0, 0.0)); 4],
        len: 0,
    };

    fn gradient(mut self, stops: Gradient, opacity: f32) -> Self {
        let fade = |color: Rgba| color.with_alpha(color.0[3] * opacity);
        let stops = Gradient::new(fade(stops.top), fade(stops.bottom));
        if stops.top.0[3] == 1.0 && stops.bottom.0[3] == 1.0 {
            self.len = 0;
        }
        self.layers[self.len] = stops;
        self.len += 1;
        self
    }

    fn contrast(self, ink: Rgba, minimum: f32) -> f32 {
        self.linear_contrast(ink)
            .min(self.srgb_contrast(ink, minimum, 8))
    }

    fn linear_contrast(self, ink: Rgba) -> f32 {
        self.layers[..self.len]
            .iter()
            .fold(Range::BLACK, |background, stops| {
                let over = |color: Rgba| background.over(luminance(rgb(color)), color.0[3]);
                over(stops.top).union(over(stops.bottom))
            })
            .linear_contrast(ink)
    }

    fn srgb_contrast(self, ink: Rgba, minimum: f32, splits: u8) -> f32 {
        // In premultiplied sRGB each layer's channel extrema lie at its
        // endpoints. Bound luminance only after compositing in sRGB.
        let layers = &self.layers[..self.len];
        let bounds = layers.iter().fold([Range::BLACK; 3], |background, stops| {
            let over = |color: Rgba| {
                std::array::from_fn::<_, 3, _>(|i| background[i].over(color.0[i], color.0[3]))
            };
            let top = over(stops.top);
            let bottom = over(stops.bottom);
            std::array::from_fn(|i| top[i].union(bottom[i]))
        });
        let text = std::array::from_fn(|i| bounds[i].over(ink.0[i], ink.0[3]));
        let lower = luminance_range(bounds).contrast_bound(luminance_range(text));
        if lower >= minimum || splits == 0 {
            return lower;
        }

        // A midpoint failure proves the gradient cannot pass. Otherwise,
        // subdivide to tighten the bound without trusting samples alone.
        let center = layers.iter().fold([0.0; 3], |background, stops| {
            let color = midpoint(*stops);
            std::array::from_fn(|i| mix(background[i], color.0[i], color.0[3]))
        });
        let text = std::array::from_fn(|i| mix(center[i], ink.0[i], ink.0[3]));
        let (background, text) = (luminance(center), luminance(text));
        if ratio(background.max(text), background.min(text)) < minimum {
            return lower;
        }
        let Some((index, &stops)) = layers
            .iter()
            .enumerate()
            .filter(|(_, stops)| stops.top != stops.bottom)
            .max_by(|(_, a), (_, b)| gradient_span(**a).total_cmp(&gradient_span(**b)))
        else {
            return lower;
        };
        let center = midpoint(stops);
        let mut half = self;
        half.layers[index].bottom = center;
        let top = half.srgb_contrast(ink, minimum, splits - 1);
        half.layers[index] = Gradient::new(center, stops.bottom);
        top.min(half.srgb_contrast(ink, minimum, splits - 1))
    }
}

fn luminance_range(bounds: [Range; 3]) -> Range {
    Range {
        min: luminance(bounds.map(|channel| channel.min)),
        max: luminance(bounds.map(|channel| channel.max)),
    }
}

fn midpoint(stops: Gradient) -> Rgba {
    let [a, b] = [stops.top.0[3], stops.bottom.0[3]];
    if a + b == 0.0 {
        return Rgba::new(0.0, 0.0, 0.0, 0.0);
    }
    let [r, g, blue] = std::array::from_fn(|i| mix(stops.top.0[i], stops.bottom.0[i], b / (a + b)));
    Rgba::new(r, g, blue, (a + b) / 2.0)
}

fn gradient_span(stops: Gradient) -> f32 {
    let [a, b] = [stops.top.0[3], stops.bottom.0[3]];
    (0..3)
        .map(|i| (stops.top.0[i] * a - stops.bottom.0[i] * b).abs())
        .fold((a - b).abs(), f32::max)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Layer {
    Void,
    Chassis,
    Floating,
    Tray,
    Well,
    Key,
}

#[derive(Clone, Copy)]
struct Surface {
    name: &'static str,
    stack: &'static [Layer],
}

use Layer::{Chassis, Floating, Key, Tray, Void, Well};

// Back to front. Floating chips use the chassis colors at their own opacity.
// Wells and keys occur in trays and can also sit directly on the chassis.
const SURFACES: [Surface; 8] = [
    Surface {
        name: "void.background",
        stack: &[Void],
    },
    Surface {
        name: "surface.chassis",
        stack: &[Void, Chassis],
    },
    Surface {
        name: "surface.translucent",
        stack: &[Void, Floating],
    },
    Surface {
        name: "surface.tray",
        stack: &[Void, Chassis, Tray],
    },
    Surface {
        name: "surface.well",
        stack: &[Void, Chassis, Tray, Well],
    },
    Surface {
        name: "surface.well",
        stack: &[Void, Chassis, Well],
    },
    Surface {
        name: "surface.key",
        stack: &[Void, Chassis, Tray, Key],
    },
    Surface {
        name: "surface.key",
        stack: &[Void, Chassis, Key],
    },
];

impl Surface {
    fn background(self, theme: &Theme) -> Backdrop {
        self.stack
            .iter()
            .fold(Backdrop::BLACK, |background, layer| {
                let surface = &theme.surface;
                let (stops, opacity) = match layer {
                    Void => (theme.void.background, 1.0),
                    Chassis => (surface.chassis, surface.chassis_alpha),
                    Floating => (surface.chassis, surface.translucent_alpha),
                    Tray => (surface.tray, 1.0),
                    Well => (surface.sunken, 1.0),
                    Key => (surface.raised, 1.0),
                };
                background.gradient(stops, opacity)
            })
    }

    fn has_layer(self, layer: Layer) -> bool {
        self.stack.contains(&layer) || (layer == Chassis && self.stack.contains(&Floating))
    }
}

fn readable(ink: &InkTokens, backdrop: Backdrop) -> bool {
    backdrop.contrast(ink.primary, PRIMARY_MIN) >= PRIMARY_MIN
        && backdrop.contrast(ink.secondary, SUPPORTING_MIN) >= SUPPORTING_MIN
        && backdrop.contrast(ink.muted, SUPPORTING_MIN) >= SUPPORTING_MIN
}

pub(crate) fn guard(theme: &mut Theme, base: &Theme, warnings: &mut Vec<String>) {
    // Each pass only restores changed tokens, and a restoration can reveal a
    // conflict elsewhere in the stack. A readable base bounds the fallback.
    loop {
        let backgrounds = SURFACES.map(|surface| (surface.name, surface.background(theme)));
        let ink = &mut theme.ink;
        for (color, base, field, minimum) in [
            (
                &mut ink.primary,
                base.ink.primary,
                "ink.primary",
                PRIMARY_MIN,
            ),
            (
                &mut ink.secondary,
                base.ink.secondary,
                "ink.secondary",
                SUPPORTING_MIN,
            ),
            (&mut ink.muted, base.ink.muted, "ink.muted", SUPPORTING_MIN),
        ] {
            restore_ink(color, base, field, minimum, &backgrounds, warnings);
        }
        if !repair_surfaces(theme, base, warnings) {
            break;
        }
    }
    guard_matrix(theme, base, warnings);
}

fn restore_ink(
    color: &mut Rgba,
    base: Rgba,
    field: &str,
    minimum: f32,
    backgrounds: &[(&str, Backdrop)],
    warnings: &mut Vec<String>,
) {
    if *color == base {
        return;
    }
    if let Some((surface, _)) = backgrounds
        .iter()
        .find(|(_, backdrop)| backdrop.contrast(*color, minimum) < minimum)
    {
        *color = base;
        warnings.push(format!(
            "{field} needs {minimum}:1 contrast on {surface}. Using base theme ink."
        ));
    }
}

fn matrix_glass(theme: &Theme) -> Backdrop {
    // Model the recessed display glass over a black backing.
    Backdrop::BLACK.gradient(Gradient::solid(theme.meter.matrix.glass), 1.0)
}

fn guard_matrix(theme: &mut Theme, base: &Theme, warnings: &mut Vec<String>) {
    let background = [("meter.glass", matrix_glass(theme))];
    let matrix = &mut theme.meter.matrix;
    let base = &base.meter.matrix;
    for (color, base, field, minimum) in [
        (
            &mut matrix.readout,
            base.readout,
            "meter.readout",
            PRIMARY_MIN,
        ),
        (&mut matrix.lit, base.lit, "meter.lit", SUPPORTING_MIN),
        (&mut matrix.core, base.core, "meter.core", SUPPORTING_MIN),
    ] {
        restore_ink(color, base, field, minimum, &background, warnings);
    }
}

struct SurfaceRepair {
    layer: Layer,
    stops: fn(&mut Theme) -> &mut Gradient,
    base: fn(&Theme) -> Gradient,
    fields: [&'static str; 2],
}

const SURFACE_REPAIRS: [SurfaceRepair; 5] = [
    SurfaceRepair {
        layer: Void,
        stops: |theme| &mut theme.void.background,
        base: |theme| theme.void.background,
        fields: ["void.background_top", "void.background_bottom"],
    },
    SurfaceRepair {
        layer: Chassis,
        stops: |theme| &mut theme.surface.chassis,
        base: |theme| theme.surface.chassis,
        fields: ["surface.chassis_top", "surface.chassis_bottom"],
    },
    SurfaceRepair {
        layer: Tray,
        stops: |theme| &mut theme.surface.tray,
        base: |theme| theme.surface.tray,
        fields: ["surface.tray_top", "surface.tray_bottom"],
    },
    SurfaceRepair {
        layer: Well,
        stops: |theme| &mut theme.surface.sunken,
        base: |theme| theme.surface.sunken,
        fields: ["surface.well_top", "surface.well_bottom"],
    },
    SurfaceRepair {
        layer: Key,
        stops: |theme| &mut theme.surface.raised,
        base: |theme| theme.surface.raised,
        fields: ["surface.key_top", "surface.key_bottom"],
    },
];

fn repair_surfaces(theme: &mut Theme, base: &Theme, warnings: &mut Vec<String>) -> bool {
    let mut changed = false;
    for tokens in SURFACE_REPAIRS {
        changed |= tokens.repair(theme, base, warnings, |surface| {
            surface.stack.last() == Some(&tokens.layer)
                || (tokens.layer == Chassis && surface.stack.last() == Some(&Floating))
        });
    }
    // A restored or inherited surface can still fail due to its parent.
    // Give child overrides the first chance to recover, then walk back
    // towards the void until the remaining inherited surfaces are readable.
    changed
        || SURFACE_REPAIRS.into_iter().rev().any(|tokens| {
            tokens.repair(theme, base, warnings, |surface| {
                surface.has_layer(tokens.layer)
            })
        })
}

impl SurfaceRepair {
    fn repair(
        &self,
        theme: &mut Theme,
        base: &Theme,
        warnings: &mut Vec<String>,
        relevant: impl Fn(Surface) -> bool,
    ) -> bool {
        let original = *(self.stops)(theme);
        let fallback = (self.base)(base);
        let alpha_changed =
            self.layer == Chassis && theme.surface.chassis_alpha != base.surface.chassis_alpha;
        if !alpha_changed && original == fallback {
            return false;
        }
        let readable = |theme: &Theme| {
            SURFACES
                .into_iter()
                .filter(|surface| relevant(*surface))
                .all(|surface| readable(&theme.ink, surface.background(theme)))
        };
        if readable(theme) {
            return false;
        }
        if alpha_changed {
            let alpha = theme.surface.chassis_alpha;
            theme.surface.chassis_alpha = base.surface.chassis_alpha;
            if original == fallback || readable(theme) {
                warn_surface("surface.chassis_alpha", warnings);
                return true;
            }
            theme.surface.chassis_alpha = alpha;
        }
        self.restore_stops(theme, original, fallback, readable, warnings);
        true
    }

    fn restore_stops(
        &self,
        theme: &mut Theme,
        original: Gradient,
        fallback: Gradient,
        readable: impl Fn(&Theme) -> bool,
        warnings: &mut Vec<String>,
    ) {
        // Try restoring one endpoint first, preserving the top when either
        // endpoint works. The top is the main face of the surface.
        for candidate in [
            Gradient::new(original.top, fallback.bottom),
            Gradient::new(fallback.top, original.bottom),
            fallback,
        ] {
            *(self.stops)(theme) = candidate;
            if readable(theme) {
                break;
            }
        }
        let restored = (self.stops)(theme);
        if restored.top != original.top {
            warn_surface(self.fields[0], warnings);
        }
        if restored.bottom != original.bottom {
            warn_surface(self.fields[1], warnings);
        }
    }
}

fn warn_surface(field: &str, warnings: &mut Vec<String>) {
    warnings.push(format!(
        "{field} reduces text contrast. Using base theme surface token."
    ));
}

fn quantize(color: Rgba) -> Rgba {
    Rgba(color.0.map(|channel| (channel * 255.0).round() / 255.0))
}

fn axis_label_contrast(label: Rgba, axes: &AxisTokens) -> f32 {
    // Use the halo's own tone, as for the gizmo's label atlas.
    let halo = Gradient::solid(axes.label_backdrop.with_alpha(1.0));
    let backdrop = Backdrop::BLACK.gradient(halo, 1.0);
    let negative = |label: Rgba| {
        let [r, g, b] = rgb(label).map(|c| mix(c * axes.neg_label_scale, 1.0, axes.neg_label_lift));
        Rgba::new(r, g, b, label.0[3])
    };
    [
        label,
        quantize(label),
        negative(label),
        quantize(negative(quantize(label))),
    ]
    .into_iter()
    .map(|color| backdrop.contrast(color, AXIS_LABEL_MIN))
    .fold(f32::INFINITY, f32::min)
}

pub(crate) fn axis_label_is_readable(label: Rgba, axes: &AxisTokens) -> bool {
    axis_label_contrast(label, axes) >= AXIS_LABEL_MIN
}

/// The color closest to `axis` that reads at 6.5:1 on the gizmo halo, mixed
/// toward white or black; `None` when neither extreme is readable there.
pub(crate) fn derive_axis_label(axis: Rgba, axes: &AxisTokens) -> Option<Rgba> {
    if axis_label_is_readable(axis, axes) {
        return Some(axis);
    }
    let white = Rgba::hex(0xffffff);
    let black = Rgba::hex(0);
    let white_contrast = axis_label_contrast(white, axes);
    let target =
        if white_contrast < AXIS_LABEL_MIN && axis_label_contrast(black, axes) > white_contrast {
            black
        } else {
            white
        };
    let candidate = |amount| {
        quantize(Rgba(std::array::from_fn(|i| {
            mix(axis.0[i], target.0[i], amount)
        })))
    };

    let mut low = 0.0;
    let mut high = 1.0;
    for _ in 0..16 {
        let amount = (low + high) / 2.0;
        if axis_label_is_readable(candidate(amount), axes) {
            high = amount;
        } else {
            low = amount;
        }
    }
    Some(candidate(high)).filter(|label| axis_label_is_readable(*label, axes))
}

#[cfg(test)]
pub(crate) fn contrast_by_surface(
    theme: &Theme,
) -> impl Iterator<Item = (&str, f32, f32, f32)> + '_ {
    SURFACES.into_iter().map(|surface| {
        let backdrop = surface.background(theme);
        (
            surface.name,
            backdrop.contrast(theme.ink.primary, PRIMARY_MIN),
            backdrop.contrast(theme.ink.secondary, SUPPORTING_MIN),
            backdrop.contrast(theme.ink.muted, SUPPORTING_MIN),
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
        let backdrop = |stops| Backdrop::BLACK.gradient(stops, 1.0);
        for color in [black, white] {
            assert!(backdrop(Gradient::solid(color)).contrast(gray, PRIMARY_MIN) >= PRIMARY_MIN);
        }
        let gradient = backdrop(Gradient::new(black, white));
        assert_eq!(gradient.linear_contrast(gray), 1.0);
        assert_eq!(gradient.srgb_contrast(gray, PRIMARY_MIN, 8), 1.0);
    }

    #[test]
    fn srgb_gradient_can_fail_between_readable_stops() {
        let red = Rgba::hex(0xff0000);
        let green = Rgba::hex(0x009500);
        let ink = Rgba::hex(0);
        for stop in [red, green] {
            let backdrop = Backdrop::BLACK.gradient(Gradient::solid(stop), 1.0);
            assert!(backdrop.contrast(ink, PRIMARY_MIN) >= PRIMARY_MIN);
        }
        let gradient = Backdrop::BLACK.gradient(Gradient::new(red, green), 1.0);
        assert!(gradient.linear_contrast(ink) >= PRIMARY_MIN);
        assert!(gradient.contrast(ink, PRIMARY_MIN) < PRIMARY_MIN);
    }

    /// Endpoint bounds alone reject a readable hue gradient; subdividing it
    /// tightens the bound enough to prove it clears the minimum.
    #[test]
    fn subdividing_an_srgb_gradient_tightens_its_bound() {
        let gradient = Gradient::new(Rgba::hex(0xff0000), Rgba::hex(0x00ff00));
        let backdrop = Backdrop::BLACK.gradient(gradient, 1.0);
        let ink = Rgba::hex(0);
        assert!(backdrop.srgb_contrast(ink, SUPPORTING_MIN, 0) < SUPPORTING_MIN);
        assert!(backdrop.contrast(ink, SUPPORTING_MIN) >= SUPPORTING_MIN);
    }

    #[test]
    fn basalt_chassis_contrast_depends_on_blend_model() {
        let stops = Gradient::solid(Theme::default().surface.chassis.top);
        let chassis = Backdrop::BLACK.gradient(stops, 1.0);
        let ink = Rgba::hex(0xffffff).with_alpha(77.0 / 255.0);
        assert!(chassis.linear_contrast(ink) > PRIMARY_MIN);
        assert!((chassis.srgb_contrast(ink, PRIMARY_MIN, 8) - 2.71).abs() < 0.01);
    }

    #[test]
    fn preset_matrix_inks_contrast_with_the_glass() {
        for id in crate::ThemeRegistry::IDS {
            let theme = crate::ThemeRegistry::get(id).unwrap();
            let matrix = &theme.meter.matrix;
            let glass = matrix_glass(&theme);
            assert!(
                glass.contrast(matrix.readout, PRIMARY_MIN) >= PRIMARY_MIN,
                "{id}"
            );
            for ink in [matrix.lit, matrix.core] {
                assert!(
                    glass.contrast(ink, SUPPORTING_MIN) >= SUPPORTING_MIN,
                    "{id}"
                );
            }
        }
    }
}
