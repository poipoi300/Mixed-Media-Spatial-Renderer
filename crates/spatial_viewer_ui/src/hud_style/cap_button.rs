//! Machined round cap buttons seated in a recessed socket, as on the dock.

use bevy::prelude::*;
use bevy::render::render_resource::{AsBindGroup, ShaderType};
use bevy::shader::ShaderRef;
use bevy::ui_render::prelude::UiMaterial;
use spatial_theme::{AccentTokens, Rgba, Theme};

use super::color::{srgb, srgb_lightened, srgb_scaled};
use super::interaction::{HudFocusable, HudHitShape, HudInteraction};
use super::material::{HudMaterialSpec, NodeMetrics};

/// Cap diameter as a fraction of the socket's.
pub const CAP_TO_SEAT: f32 = 42.0 / 52.0;

/// Color domain an engaged or selected control takes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum HudAccent {
    /// Hardware vermilion, for spatial and hardware controls.
    #[default]
    Hardware,
    /// Search tungsten, for search and selection.
    Search,
}

impl HudAccent {
    /// The theme tokens of this accent's domain.
    pub fn domain(self, theme: &Theme) -> &AccentTokens {
        match self {
            Self::Hardware => &theme.hardware.domain,
            Self::Search => &theme.search.domain,
        }
    }

    /// The bright rim line of an engaged control in this accent.
    pub fn rim(self, theme: &Theme) -> Rgba {
        match self {
            Self::Hardware => theme.hardware.highlight,
            Self::Search => theme.search.filament,
        }
    }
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
///
/// `engaged` and `open` are lasting state the app sets; hover, the
/// momentary press and focus come from [`HudInteraction`], and
/// [`HudDisabled`](super::HudDisabled) dims the cap.
#[derive(Component, Debug, Clone, Copy, PartialEq, Default)]
#[require(Node, HudFocusable)]
pub struct CapButton {
    /// Switched on: sunk into the socket in the accent's oxide.
    pub engaged: bool,
    /// The cap's popover or menu is open: a light ring around the cap.
    pub open: bool,
    /// Accent used when engaged and for the lamp.
    pub accent: HudAccent,
    /// Optional status lamp.
    pub led: Option<CapLed>,
}

impl CapButton {
    /// Center and radius of the cap at rest, in logical pixels within a
    /// node of `size`.
    pub fn cap_circle(size: Vec2) -> (Vec2, f32) {
        (size * 0.5, seat_radius(size) * CAP_TO_SEAT)
    }

    /// Whether `point`, relative to the node's upper-left corner in logical
    /// pixels, lands on the button of a node of `size`.
    ///
    /// The target is the whole socket, not the cap: the cap face moves down
    /// when pressed or engaged, and a target that moved with it could slip
    /// out from under a pointer that has not moved. The socket never moves,
    /// and holds the cap in every state.
    pub fn contains(size: Vec2, point: Vec2) -> bool {
        point.distance(size * 0.5) <= seat_radius(size)
    }
}

impl HudHitShape for CapButton {
    fn hit(&self, _theme: &Theme, size: Vec2, point: Vec2) -> bool {
        Self::contains(size, point)
    }
}

/// How far the cap face sinks, in logical pixels.
fn press_offset(cap: &CapButton, state: HudInteraction) -> f32 {
    if state.disabled {
        0.0
    } else if cap.engaged {
        1.0
    } else if state.pressed {
        1.5
    } else {
        0.0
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
    /// Outline ring around the cap and the engaged accent halo.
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
    /// Outline ring width, then unused.
    pub extra: Vec4,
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

    fn material(
        &self,
        theme: &Theme,
        node: NodeMetrics,
        state: HudInteraction,
    ) -> CapButtonMaterial {
        CapButtonMaterial {
            uniform: cap_button_uniform(self, theme, node, state),
        }
    }

    fn border_radius(&self, _theme: &Theme) -> Option<BorderRadius> {
        Some(BorderRadius::MAX)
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

/// Map a cap spec, its interaction state and the theme onto shader
/// parameters.
pub fn cap_button_uniform(
    cap: &CapButton,
    theme: &Theme,
    node: NodeMetrics,
    state: HudInteraction,
) -> CapButtonUniform {
    let domain = cap.accent.domain(theme);
    let rim_accent = cap.accent.rim(theme);
    let facet = match cap.accent {
        HudAccent::Hardware => srgb(theme.hardware.pressed),
        HudAccent::Search => srgb_scaled(theme.search.domain.cap.top, 1.24),
    };
    let engaged = cap.engaged && !state.disabled;
    let seat = seat_radius(node.size);
    let brightness = if state.disabled {
        0.82
    } else if state.hovered {
        1.15
    } else {
        1.0
    };
    let specular = theme.border.specular;
    let (face, hot_spot, rim, mut ring, shadow) = if engaged {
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
    let mut ring_width = 1.0;
    if cap.open && !state.disabled {
        ring = srgb(specular.with_alpha((specular.0[3] * 1.85).min(1.0)));
        ring_width = 2.0;
    }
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
            press_offset(cap, state),
            brightness,
        ),
        shadow,
        params: Vec4::new(
            led_mode,
            if engaged { 0.035 } else { 0.03 },
            if engaged {
                domain.glow.0[3] * 0.33
            } else {
                0.0
            },
            node.scale,
        ),
        extra: Vec4::new(ring_width, 0.0, 0.0, 0.0),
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

    fn cap(engaged: bool, accent: HudAccent) -> CapButton {
        CapButton {
            engaged,
            open: false,
            accent,
            led: Some(CapLed::On),
        }
    }

    fn uniform(cap: CapButton, state: HudInteraction) -> CapButtonUniform {
        cap_button_uniform(&cap, &Theme::default(), NODE, state)
    }

    fn hovered() -> HudInteraction {
        HudInteraction {
            hovered: true,
            ..default()
        }
    }

    fn pressed() -> HudInteraction {
        HudInteraction {
            hovered: true,
            pressed: true,
            ..default()
        }
    }

    fn disabled() -> HudInteraction {
        HudInteraction {
            disabled: true,
            ..default()
        }
    }

    #[test]
    fn engaged_caps_take_their_accent_oxide() {
        let theme = Theme::default();
        let hardware = uniform(cap(true, HudAccent::Hardware), default());
        assert_eq!(hardware.face[0], srgb(theme.hardware.domain.cap.top));
        assert_eq!(hardware.face[2], srgb(theme.hardware.pressed));
        assert_eq!(hardware.led, srgb(theme.hardware.domain.accent));
        assert_eq!(hardware.geometry.z, 1.0);
        let search = uniform(cap(true, HudAccent::Search), default());
        assert_eq!(search.face[0], srgb(theme.search.domain.cap.top));
        assert_eq!(search.led, srgb(theme.search.domain.accent));
    }

    #[test]
    fn idle_caps_are_steel_whatever_the_accent() {
        let hardware = uniform(cap(false, HudAccent::Hardware), default());
        let search = uniform(cap(false, HudAccent::Search), default());
        assert_eq!(hardware.face, search.face);
        assert_eq!(hardware.face[1], srgb(Theme::default().surface.chassis.top));
        assert_eq!(hardware.geometry.z, 0.0);
        assert_eq!(hardware.ring, Vec4::ZERO);
    }

    #[test]
    fn a_momentary_press_sinks_steel_without_engaging() {
        let press = uniform(cap(false, HudAccent::Hardware), pressed());
        assert_eq!(press.geometry.z, 1.5);
        assert_eq!(press.face, steel_face(&Theme::default()));
        // An engaged cap stays at its engaged depth while pressed.
        assert_eq!(
            uniform(cap(true, HudAccent::Hardware), pressed())
                .geometry
                .z,
            1.0
        );
    }

    #[test]
    fn hover_brightens_and_disabled_dims() {
        let idle = cap(false, HudAccent::Hardware);
        assert!(uniform(idle, hovered()).geometry.w > 1.0);
        assert!(uniform(idle, disabled()).geometry.w < 1.0);
        assert_eq!(uniform(idle, default()).geometry.w, 1.0);
        // Disabled caps neither sink nor glow, even when engaged.
        let off = uniform(cap(true, HudAccent::Hardware), disabled());
        assert_eq!(off.geometry.z, 0.0);
        assert_eq!(off.params.z, 0.0);
    }

    #[test]
    fn open_caps_draw_a_wide_light_ring() {
        let mut open = cap(false, HudAccent::Hardware);
        open.open = true;
        let u = uniform(open, default());
        assert_eq!(u.extra.x, 2.0);
        assert!(u.ring.w > 0.0);
    }

    #[test]
    fn geometry_scales_with_the_node_not_the_dpi() {
        let u = uniform(cap(false, HudAccent::Hardware), default());
        assert_eq!(u.geometry.x, 25.0);
        assert!((u.geometry.y - 25.0 * CAP_TO_SEAT).abs() < 1e-5);
        assert_eq!(u.params.w, 1.25);
    }

    #[test]
    fn lamp_modes() {
        let theme = ThemeRegistry::get(CLASSIC_PRESET_ID).expect("classic preset");
        let mut cap = CapButton::default();
        assert_eq!(
            cap_button_uniform(&cap, &theme, NODE, default()).params.x,
            -1.0
        );
        cap.led = Some(CapLed::Off);
        let off = cap_button_uniform(&cap, &theme, NODE, default());
        assert_eq!(off.params.x, 0.0);
        assert_eq!(off.led, srgb(theme.hardware.domain.led_off));
    }

    #[test]
    fn hit_target_is_the_socket_in_every_state() {
        let size = Vec2::splat(52.0);
        let (center, radius) = CapButton::cap_circle(size);
        let press = uniform(cap(false, HudAccent::Hardware), pressed());
        let pressed_center = center + Vec2::new(0.0, press.geometry.z);
        // 26,6 is on the idle cap but above the sunk face; 26,47 is below
        // the idle cap but on the sunk face. A cap-shaped target would flip
        // under a still pointer as the press starts; the socket holds both.
        let above = Vec2::new(26.0, 6.0);
        assert!(above.distance(center) <= radius);
        assert!(above.distance(pressed_center) > radius);
        let below = Vec2::new(26.0, 47.0);
        assert!(below.distance(center) > radius);
        assert!(below.distance(pressed_center) <= radius);
        for point in [above, below, Vec2::splat(26.0)] {
            assert!(CapButton::contains(size, point));
        }
        assert!(!CapButton::contains(size, Vec2::new(3.0, 3.0)));
        assert!(!CapButton::contains(size, Vec2::new(26.0, 51.5)));
    }
}
