use std::time::Duration;

use spatial_api::{MeterDisplayStyle, ThemeColor};

/// Normalized straight-alpha sRGB in red, green, blue, alpha order.
#[derive(Debug, Clone, Copy, PartialEq)]
#[cfg_attr(test, derive(serde::Serialize))]
pub struct Rgba(pub [f32; 4]);

impl Rgba {
    /// Construct normalized sRGB with straight alpha.
    pub const fn new(r: f32, g: f32, b: f32, a: f32) -> Self {
        Self([r, g, b, a])
    }

    /// Construct normalized opaque sRGB.
    pub const fn rgb(r: f32, g: f32, b: f32) -> Self {
        Self::new(r, g, b, 1.0)
    }

    /// Construct opaque sRGB from a packed 24-bit RGB hexadecimal value.
    pub const fn hex(rgb: u32) -> Self {
        let r = ((rgb >> 16) & 0xff) as f32 / 255.0;
        let g = ((rgb >> 8) & 0xff) as f32 / 255.0;
        let b = (rgb & 0xff) as f32 / 255.0;
        Self::rgb(r, g, b)
    }

    /// Set straight alpha while preserving the RGB channels.
    pub const fn with_alpha(self, a: f32) -> Self {
        let [r, g, b, _] = self.0;
        Self::new(r, g, b, a)
    }
}

impl From<ThemeColor> for Rgba {
    fn from(color: ThemeColor) -> Self {
        Self(color.to_srgba_f32())
    }
}

/// Fully resolved viewer theme. Dimensions are in logical pixels.
#[derive(Debug, Clone, PartialEq)]
#[cfg_attr(test, derive(serde::Serialize))]
pub struct Theme {
    /// Stable identifier of the built-in preset used as the base.
    pub preset_id: &'static str,
    /// Display name for the resolved theme.
    pub name: String,
    /// Scene backdrop and markings.
    pub void: VoidTokens,
    /// Neutral text-bearing HUD surfaces.
    pub surface: SurfaceTokens,
    /// Text roles.
    pub ink: InkTokens,
    /// Tactile controls and their indicator lamps.
    pub hardware: HardwareTokens,
    /// Search, selection and staged-edit accents.
    pub search: SearchTokens,
    /// Telemetry and control meters.
    pub meter: MeterTokens,
    /// Speaker-grille pattern.
    pub grille: GrilleTokens,
    /// Cut and rounded edges.
    pub shape: ShapeTokens,
    /// Surface outlines and highlights.
    pub border: BorderTokens,
    /// Keyboard focus treatment.
    pub focus: FocusTokens,
    /// Section labels and state indicators.
    pub section: SectionTokens,
    /// Semantic status palette.
    pub status: StatusTokens,
    /// Orientation gizmo palette.
    pub axes: AxisTokens,
    /// Logical-pixel spacing scale.
    pub spacing: SpacingTokens,
    /// Font families, sizes, weights and tracking.
    pub typography: TypeTokens,
    /// Transition and indicator timing.
    pub motion: MotionTokens,
    /// Adaptive layout threshold and density.
    pub responsive: ResponsiveTokens,
}

/// Upper and lower stops of a surface gradient.
#[derive(Debug, Clone, Copy, PartialEq)]
#[cfg_attr(test, derive(serde::Serialize))]
pub struct Gradient {
    /// Upper stop.
    pub top: Rgba,
    /// Lower stop.
    pub bottom: Rgba,
}

impl Gradient {
    /// Construct a gradient with the given stops.
    pub const fn new(top: Rgba, bottom: Rgba) -> Self {
        Self { top, bottom }
    }

    /// Construct a flat fill expressed as a gradient.
    pub const fn solid(color: Rgba) -> Self {
        Self::new(color, color)
    }
}

/// Scene background and subtle spatial reference marks.
#[derive(Debug, Clone, PartialEq)]
#[cfg_attr(test, derive(serde::Serialize))]
pub struct VoidTokens {
    /// Background stops, composited over black for contrast checks.
    pub background: Gradient,
    /// Grid and fiducial lines.
    pub grid_line: Rgba,
    /// Orbital arc stroke.
    pub orbital_arc: Rgba,
}

/// Neutral HUD backgrounds intended to carry general-purpose ink.
#[derive(Debug, Clone, PartialEq)]
#[cfg_attr(test, derive(serde::Serialize))]
pub struct SurfaceTokens {
    /// Base chassis.
    pub chassis: Gradient,
    /// Chassis opacity multiplier, in 0..=1.
    pub chassis_alpha: f32,
    /// Raised neutral keys.
    pub raised: Gradient,
    /// Recessed section cards.
    pub tray: Gradient,
    /// Sunken input wells.
    pub sunken: Gradient,
    /// Alpha multiplier for floating chips, in 0..=1.
    pub translucent_alpha: f32,
    /// Requested backdrop blur radius where the renderer supports it.
    pub backdrop_blur_px: f32,
    /// Grain layer strength, in 0..=1.
    pub grain_strength: f32,
}

/// General text and text for special control states.
#[derive(Debug, Clone, PartialEq)]
#[cfg_attr(test, derive(serde::Serialize))]
pub struct InkTokens {
    /// Body and actionable text.
    pub primary: Rgba,
    /// Secondary labels.
    pub secondary: Rgba,
    /// De-emphasized labels.
    pub muted: Rgba,
    /// Disabled controls and decorative markings.
    pub disabled: Rgba,
    /// Text on bright selections.
    pub inverse: Rgba,
}

/// Accent, illumination and active cap colors shared by control domains.
#[derive(Debug, Clone, PartialEq)]
#[cfg_attr(test, derive(serde::Serialize))]
pub struct AccentTokens {
    /// Active indicator and main accent.
    pub accent: Rgba,
    /// Colored halo.
    pub glow: Rgba,
    /// Face and shadow stops for active caps.
    pub cap: Gradient,
    /// Translucent surface tint.
    pub surface_tint: Rgba,
    /// Unlit indicator.
    pub led_off: Rgba,
}

/// Machined hardware palette.
#[derive(Debug, Clone, PartialEq)]
#[cfg_attr(test, derive(serde::Serialize))]
pub struct HardwareTokens {
    /// Hardware accent and cap face and shadow.
    pub domain: AccentTokens,
    /// Cap rim highlight.
    pub highlight: Rgba,
    /// Lit facet of a pressed cap.
    pub pressed: Rgba,
}

/// Search and selection palette.
#[derive(Debug, Clone, PartialEq)]
#[cfg_attr(test, derive(serde::Serialize))]
pub struct SearchTokens {
    /// Amber-to-copper accent and cap ramp.
    pub domain: AccentTokens,
    /// Bright selection and match indicator.
    pub highlight: Rgba,
    /// Caret and filament highlight.
    pub filament: Rgba,
}

/// Ice-steel matrix display.
#[derive(Debug, Clone, PartialEq)]
#[cfg_attr(test, derive(serde::Serialize))]
pub struct MatrixTokens {
    /// Dark display glass.
    pub glass: Rgba,
    /// LED on color.
    pub lit: Rgba,
    /// Bright inner LED color.
    pub core: Rgba,
    /// LED off color.
    pub unlit: Rgba,
    /// Lit LED halo.
    pub glow: Rgba,
    /// Bright readout text.
    pub readout: Rgba,
    /// Preferred spacing between LED centers.
    pub dot_pitch_px: f32,
    /// Preferred LED corner radius, capped by the rendered dot size.
    pub dot_radius_px: f32,
    /// Preferred number of LED rows.
    pub dot_rows: u8,
}

/// Numeric meter colors and rendering preference.
#[derive(Debug, Clone, PartialEq)]
#[cfg_attr(test, derive(serde::Serialize))]
pub struct MeterTokens {
    /// Display and LED tokens.
    pub matrix: MatrixTokens,
    /// Slider cursor.
    pub cursor: Rgba,
    /// Leading cursor tip.
    pub cursor_tip: Rgba,
    /// Three segment colors in display order.
    pub ramp: [Rgba; 3],
    /// Default display style.
    pub style: MeterDisplayStyle,
}

/// Speaker-grille perforation.
#[derive(Debug, Clone, PartialEq)]
#[cfg_attr(test, derive(serde::Serialize))]
pub struct GrilleTokens {
    /// Gap between hole centers.
    pub pitch_px: f32,
    /// Radius of the solid center of each hole.
    pub radius_px: f32,
    /// Pattern layer opacity, in 0..=1.
    pub opacity: f32,
    /// Recessed hole tone.
    pub recess: Rgba,
    /// Lower rim tone.
    pub rim: Rgba,
}

/// Corner cuts and radii for the major HUD components.
#[derive(Debug, Clone, PartialEq)]
#[cfg_attr(test, derive(serde::Serialize))]
pub struct ShapeTokens {
    /// Main chassis corner cut.
    pub chamfer_px: f32,
    /// Main chassis corner radius.
    pub corner_radius_px: f32,
    /// Small control corner radius.
    pub control_radius_px: f32,
    /// Dock corner cut.
    pub dock_chamfer_px: f32,
    /// Dock corner radius.
    pub dock_radius_px: f32,
    /// Cruise unit corner cut.
    pub cruise_chamfer_px: f32,
    /// Cruise unit corner radius.
    pub cruise_radius_px: f32,
    /// Popover corner radius.
    pub popover_radius_px: f32,
    /// Pill control radius, to be clamped to the control bounds.
    pub pill_radius_px: f32,
    /// Chamfer highlight start.
    pub chamfer_glow_start: Rgba,
    /// Chamfer highlight end.
    pub chamfer_glow_end: Rgba,
}

/// Neutral outlines and edge highlights.
#[derive(Debug, Clone, PartialEq)]
#[cfg_attr(test, derive(serde::Serialize))]
pub struct BorderTokens {
    /// Fine structural outline.
    pub subtle: Rgba,
    /// Specular highlight on the upper edge.
    pub specular: Rgba,
    /// Fine border thickness.
    pub hairline_px: f32,
    /// Lit chamfer stroke thickness.
    pub chamfer_stroke_px: f32,
}

/// Visible focus outline for keyboard interaction.
#[derive(Debug, Clone, PartialEq)]
#[cfg_attr(test, derive(serde::Serialize))]
pub struct FocusTokens {
    /// Outline color.
    pub ring: Rgba,
    /// Outline thickness.
    pub width_px: f32,
    /// Gap from the control edge.
    pub offset_px: f32,
}

/// Section card labels and state indicators for the tray surface.
#[derive(Debug, Clone, PartialEq)]
#[cfg_attr(test, derive(serde::Serialize))]
pub struct SectionTokens {
    /// Section heading ink.
    pub header: Rgba,
    /// Badge ink.
    pub badge: Rgba,
    /// Pending edits indicator.
    pub dirty: Rgba,
    /// Applied changes indicator.
    pub applied: Rgba,
    /// Failed changes indicator.
    pub error: Rgba,
    /// Section card corner radius.
    pub radius_px: f32,
}

/// Semantic indicator colors.
#[derive(Debug, Clone, PartialEq)]
#[cfg_attr(test, derive(serde::Serialize))]
pub struct StatusTokens {
    /// Live activity indicator.
    pub live: Rgba,
    /// Informational indicator.
    pub info: Rgba,
    /// Warning indicator.
    pub warning: Rgba,
    /// Error indicator.
    pub error: Rgba,
    /// Success indicator.
    pub ok: Rgba,
}

/// Axis gizmo colors and negative-pole treatment.
#[derive(Debug, Clone, PartialEq)]
#[cfg_attr(test, derive(serde::Serialize))]
pub struct AxisTokens {
    /// X, Y, Z colors in order.
    pub colors: [Rgba; 3],
    /// X, Y, Z label colors in order.
    pub labels: [Rgba; 3],
    /// White mix for negative-pole label contrast, in 0..=1.
    pub neg_label_lift: f32,
    /// Negative-pole label RGB multiplier before applying lift.
    pub neg_label_scale: f32,
    /// Negative-pole axis RGB multiplier.
    pub neg_axis_scale: f32,
    /// Gizmo label or pole backdrop.
    pub label_backdrop: Rgba,
}

/// Spacing scale for HUD components in increasing order.
#[derive(Debug, Clone, PartialEq)]
#[cfg_attr(test, derive(serde::Serialize))]
pub struct SpacingTokens {
    /// Extra-small gap.
    pub xs_px: f32,
    /// Small gap.
    pub sm_px: f32,
    /// Medium gap.
    pub md_px: f32,
    /// Large gap.
    pub lg_px: f32,
    /// Extra-large gap.
    pub xl_px: f32,
}

/// Typography independent of any renderer font handle.
#[derive(Debug, Clone, PartialEq)]
#[cfg_attr(test, derive(serde::Serialize))]
pub struct TypeTokens {
    /// Proportional family name.
    pub sans_family: &'static str,
    /// Monospaced family name.
    pub mono_family: &'static str,
    /// Dot display family name.
    pub display_family: &'static str,
    /// Body size.
    pub body_px: f32,
    /// Button label size.
    pub control_px: f32,
    /// Engraved label size.
    pub label_px: f32,
    /// Heading size.
    pub title_px: f32,
    /// Display readout size.
    pub display_px: f32,
    /// Uppercase label tracking in logical pixels.
    pub uppercase_tracking_px: f32,
    /// Normal text weight.
    pub regular_weight: u16,
    /// Emphasized text weight.
    pub medium_weight: u16,
    /// Section-heading weight.
    pub semibold_weight: u16,
    /// Axis badge weight.
    pub bold_weight: u16,
    /// Numeric display weight.
    pub display_weight: u16,
}

/// Renderer-independent transition easing.
#[derive(Debug, Clone, Copy, PartialEq)]
#[cfg_attr(test, derive(serde::Serialize))]
pub enum Easing {
    /// Constant rate of change.
    Linear,
    /// Cubic Bézier control points in x1, y1, x2, y2 order.
    CubicBezier(f32, f32, f32, f32),
    /// Discrete steps with jumps at the start or end of each interval.
    Steps {
        /// Number of steps.
        count: u32,
        /// Jump at the start of each interval when true.
        jump_start: bool,
    },
}

impl Easing {
    /// Standard smooth ease curve.
    pub const EASE: Self = Self::CubicBezier(0.25, 0.1, 0.25, 1.0);
    /// Standard ease-in curve.
    pub const EASE_IN: Self = Self::CubicBezier(0.42, 0.0, 1.0, 1.0);
    /// Standard ease-out curve.
    pub const EASE_OUT: Self = Self::CubicBezier(0.0, 0.0, 0.58, 1.0);
    /// Standard ease-in-out curve.
    pub const EASE_IN_OUT: Self = Self::CubicBezier(0.42, 0.0, 0.58, 1.0);
}

/// Duration and easing for one transition.
#[derive(Debug, Clone, Copy, PartialEq)]
#[cfg_attr(test, derive(serde::Serialize))]
pub struct Transition {
    /// Duration of the transition.
    pub duration: Duration,
    /// Curve that maps time to transition progress.
    pub easing: Easing,
}

/// HUD motion timings.
#[derive(Debug, Clone, PartialEq)]
#[cfg_attr(test, derive(serde::Serialize))]
pub struct MotionTokens {
    /// Button press feedback.
    pub press: Transition,
    /// Hover or surface color change.
    pub feedback: Transition,
    /// Panel open transition.
    pub panel_open: Transition,
    /// Panel close transition.
    pub panel_close: Transition,
    /// HUD visibility fade.
    pub hud_fade: Transition,
    /// Live indicator pulse.
    pub live_pulse: Transition,
    /// Pending indicator blink.
    pub pending_blink: Transition,
}

/// Density for one viewport size band.
#[derive(Debug, Clone, PartialEq)]
#[cfg_attr(test, derive(serde::Serialize))]
pub struct DensityTokens {
    /// Dock gap.
    pub dock_gap_px: f32,
    /// Gap between cap buttons.
    pub cap_gap_px: f32,
    /// Gap between section cards.
    pub section_gap_px: f32,
    /// Dock label size.
    pub dock_label_px: f32,
}

/// Responsive HUD layout tokens.
#[derive(Debug, Clone, PartialEq)]
#[cfg_attr(test, derive(serde::Serialize))]
pub struct ResponsiveTokens {
    /// Greatest viewport width using compact density.
    pub compact_max_width_px: f32,
    /// Density at or below the threshold.
    pub compact: DensityTokens,
    /// Density above the threshold.
    pub regular: DensityTokens,
}
