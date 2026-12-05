//! Machined round cap buttons seated in a recessed socket, as on the dock.

use bevy::prelude::*;
use bevy::render::render_resource::{AsBindGroup, ShaderType};
use bevy::shader::ShaderRef;
use bevy::ui_render::prelude::UiMaterial;
use spatial_theme::{AccentTokens, Theme};

use super::color::{srgb, srgb_lightened, srgb_scaled};
use super::material::{HudMaterialSpec, NodeMetrics};

/// Cap diameter as a fraction of the socket's.
pub const CAP_TO_SEAT: f32 = 42.0 / 52.0;

/// Interaction state of a cap.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CapState {
    /// At rest: brushed steel.
    #[default]
    Idle,
    /// Under the pointer: brighter steel.
    Hover,
    /// Engaged: sunk into the socket in the accent's oxide.
    Pressed,
    /// Unavailable: dimmed steel that ignores hover.
    Disabled,
}

/// Accent a pressed cap takes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CapAccent {
    /// Hardware vermilion.
    #[default]
    Hardware,
    /// Search tungsten.
    Search,
}

/// Status lamp in the socket's upper right.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CapLed {
    /// Unlit lamp.
    Off,
    /// Lit lamp with a glow.
    On,
}

/// A themed cap button. Spawn it on a square UI node the size of the
/// socket; the HUD style plugin adds and maintains its [`CapButtonMaterial`].
#[derive(Component, Debug, Clone, Copy, PartialEq, Default)]
#[require(Node)]
pub struct CapButton {
    /// Interaction state.
    pub state: CapState,
    /// Accent used when pressed and for the lamp.
    pub accent: CapAccent,
    /// Optional status lamp.
    pub led: Option<CapLed>,
}

impl CapButton {
    /// Center and radius of the cap, in logical pixels within a node of
    /// `size`, for hit tests.
    pub fn cap_circle(size: Vec2) -> (Vec2, f32) {
        (size * 0.5, seat_radius(size) * CAP_TO_SEAT)
    }

    /// Whether `point`, relative to the node's upper-left corner in logical
    /// pixels, lands on the cap of a node of `size`.
    pub fn contains(size: Vec2, point: Vec2) -> bool {
        let (center, radius) = Self::cap_circle(size);
        point.distance(center) <= radius
    }
}

fn seat_radius(size: Vec2) -> f32 {
    // Leave a pixel for the socket's lower lip.
    (size.min_element() * 0.5 - 1.0).max(0.0)
}

/// Shader parameters for [`CapButtonMaterial`]. Colors are sRGB with
/// straight alpha; lengths are logical pixels.
#[derive(ShaderType, Debug, Clone, Default, PartialEq)]
pub struct CapButtonUniform {
    /// Conic face stops, evenly spaced clockwise from the start angle.
    pub face: [Vec4; 4],
    /// Socket center and edge colors.
    pub seat: [Vec4; 2],
    /// Specular hot spot.
    pub hot_spot: Vec4,
    /// Upper inner rim.
    pub rim: Vec4,
    /// Pressed outline ring and accent halo.
    pub ring: Vec4,
    /// Lamp color and its glow strength in alpha.
    pub led: Vec4,
    /// Socket radius, cap radius, press offset, brightness.
    pub geometry: Vec4,
    /// Main and contact shadow: offset, blur, opacity, contact opacity.
    pub shadow: Vec4,
    /// Lamp mode (-1 none, 0 off, 1 on), lathe ring opacity, accent halo
    /// opacity, scale factor.
    pub params: Vec4,
}

/// UI material for [`CapButton`]s.
#[derive(Asset, TypePath, AsBindGroup, Debug, Clone, PartialEq)]
pub struct CapButtonMaterial {
    /// Shader parameters.
    #[uniform(0)]
    pub uniform: CapButtonUniform,
}

impl UiMaterial for CapButtonMaterial {
    fn fragment_shader() -> ShaderRef {
        "embedded://spatial_viewer_ui/hud_style/shaders/cap_button.wgsl".into()
    }
}

impl HudMaterialSpec for CapButton {
    type Material = CapButtonMaterial;

    fn material(&self, theme: &Theme, node: NodeMetrics) -> CapButtonMaterial {
        CapButtonMaterial {
            uniform: cap_button_uniform(self, theme, node),
        }
    }
}

/// Steel stops derived from the raised-key and chassis surfaces.
fn steel_face(theme: &Theme) -> [Vec4; 4] {
    let raised = theme.surface.raised;
    [
        srgb_scaled(raised.top, 1.27),
        srgb(theme.surface.chassis.top),
        srgb_scaled(raised.top, 1.52),
        srgb_scaled(raised.bottom, 0.86),
    ]
}

/// Oxide stops from the accent's cap gradient and its lit facet.
fn oxide_face(domain: &AccentTokens, facet: Vec4) -> [Vec4; 4] {
    [
        srgb(domain.cap.top),
        srgb(domain.cap.bottom),
        facet,
        srgb_scaled(domain.cap.bottom, 0.8),
    ]
}

/// Map a cap spec and the theme onto shader parameters.
pub fn cap_button_uniform(cap: &CapButton, theme: &Theme, node: NodeMetrics) -> CapButtonUniform {
    let (domain, facet, rim_accent) = match cap.accent {
        CapAccent::Hardware => (
            &theme.hardware.domain,
            srgb(theme.hardware.pressed),
            theme.hardware.highlight,
        ),
        CapAccent::Search => (
            &theme.search.domain,
            srgb_scaled(theme.search.domain.cap.top, 1.24),
            theme.search.filament,
        ),
    };
    let pressed = cap.state == CapState::Pressed;
    let seat = seat_radius(node.size);
    let brightness = match cap.state {
        CapState::Hover => 1.15,
        CapState::Disabled => 0.82,
        CapState::Idle | CapState::Pressed => 1.0,
    };
    let specular = theme.border.specular;
    let (face, hot_spot, rim, ring, shadow) = if pressed {
        (
            oxide_face(domain, facet),
            srgb_lightened(rim_accent, 0.5, 0.22),
            srgb(rim_accent.with_alpha(0.6)),
            srgb(rim_accent.with_alpha(0.35)),
            Vec4::new(3.0, 5.0, 0.6, 0.0),
        )
    } else {
        (
            steel_face(theme),
            Vec4::new(1.0, 1.0, 1.0, 0.17),
            srgb(specular.with_alpha((specular.0[3] * 2.0).min(1.0))),
            Vec4::ZERO,
            Vec4::new(6.0, 9.0, 0.6, 0.6),
        )
    };
    let led_mode = match cap.led {
        None => -1.0,
        Some(CapLed::Off) => 0.0,
        Some(CapLed::On) => 1.0,
    };
    let led = match cap.led {
        Some(CapLed::On) => srgb(domain.accent),
        _ => srgb(domain.led_off),
    };
    CapButtonUniform {
        face,
        seat: [srgb(theme.surface.sunken.top), srgb(theme.surface.tray.top)],
        hot_spot,
        rim,
        ring,
        led,
        geometry: Vec4::new(
            seat,
            seat * CAP_TO_SEAT,
            if pressed { 1.0 } else { 0.0 },
            brightness,
        ),
        shadow,
        params: Vec4::new(
            led_mode,
            if pressed { 0.035 } else { 0.03 },
            if pressed {
                domain.glow.0[3] * 0.33
            } else {
                0.0
            },
            node.scale,
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use spatial_theme::{ThemeRegistry, CLASSIC_PRESET_ID};

    const NODE: NodeMetrics = NodeMetrics {
        size: Vec2::new(52.0, 52.0),
        scale: 1.25,
    };

    fn uniform(state: CapState, accent: CapAccent) -> CapButtonUniform {
        let cap = CapButton {
            state,
            accent,
            led: Some(CapLed::On),
        };
        cap_button_uniform(&cap, &Theme::default(), NODE)
    }

    #[test]
    fn pressed_caps_take_their_accent_oxide() {
        let theme = Theme::default();
        let hardware = uniform(CapState::Pressed, CapAccent::Hardware);
        assert_eq!(hardware.face[0], srgb(theme.hardware.domain.cap.top));
        assert_eq!(hardware.face[2], srgb(theme.hardware.pressed));
        assert_eq!(hardware.led, srgb(theme.hardware.domain.accent));
        assert_eq!(hardware.geometry.z, 1.0);
        let search = uniform(CapState::Pressed, CapAccent::Search);
        assert_eq!(search.face[0], srgb(theme.search.domain.cap.top));
        assert_eq!(search.led, srgb(theme.search.domain.accent));
    }

    #[test]
    fn idle_caps_are_steel_whatever_the_accent() {
        let hardware = uniform(CapState::Idle, CapAccent::Hardware);
        let search = uniform(CapState::Idle, CapAccent::Search);
        assert_eq!(hardware.face, search.face);
        assert_eq!(hardware.face[1], srgb(Theme::default().surface.chassis.top));
        assert_eq!(hardware.geometry.z, 0.0);
        assert_eq!(hardware.ring, Vec4::ZERO);
    }

    #[test]
    fn hover_brightens_and_disabled_dims() {
        assert!(uniform(CapState::Hover, CapAccent::Hardware).geometry.w > 1.0);
        assert!(uniform(CapState::Disabled, CapAccent::Hardware).geometry.w < 1.0);
        assert_eq!(uniform(CapState::Idle, CapAccent::Hardware).geometry.w, 1.0);
    }

    #[test]
    fn geometry_scales_with_the_node_not_the_dpi() {
        let u = uniform(CapState::Idle, CapAccent::Hardware);
        assert_eq!(u.geometry.x, 25.0);
        assert!((u.geometry.y - 25.0 * CAP_TO_SEAT).abs() < 1e-5);
        assert_eq!(u.params.w, 1.25);
    }

    #[test]
    fn lamp_modes() {
        let theme = ThemeRegistry::get(CLASSIC_PRESET_ID).expect("classic preset");
        let mut cap = CapButton::default();
        assert_eq!(cap_button_uniform(&cap, &theme, NODE).params.x, -1.0);
        cap.led = Some(CapLed::Off);
        let off = cap_button_uniform(&cap, &theme, NODE);
        assert_eq!(off.params.x, 0.0);
        assert_eq!(off.led, srgb(theme.hardware.domain.led_off));
    }

    #[test]
    fn hit_test_is_the_cap_circle() {
        let size = Vec2::splat(52.0);
        assert!(CapButton::contains(size, Vec2::splat(26.0)));
        assert!(CapButton::contains(size, Vec2::new(26.0, 6.0)));
        assert!(!CapButton::contains(size, Vec2::new(3.0, 3.0)));
    }
}
