//! Machined chassis surfaces: panels, the dock, section trays, wells and
//! raised keys, drawn by one shader.

use bevy::prelude::*;
use bevy::render::render_resource::{AsBindGroup, ShaderType};
use bevy::shader::ShaderRef;
use bevy::ui_render::prelude::UiMaterial;
use spatial_theme::{Gradient, Theme};

use super::color::{srgb, srgb_with_alpha};
use super::material::{HudMaterialSpec, NodeMetrics};
use super::shape::{Corner, CornerShape};

/// Radius that softens the vertices of a chamfer cut, in logical pixels.
pub const CHAMFER_SOFTEN_PX: f32 = 2.5;

/// Theme surface a [`Chassis`] node draws.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChassisSurface {
    /// Main floating panel: chassis gradient, chamfer, grain.
    Panel,
    /// Bottom dock: chassis gradient with the dock's radius and chamfer.
    Dock,
    /// Recessed section card.
    Tray,
    /// Sunken input well.
    Well,
    /// Raised neutral key.
    Raised,
}

/// Perforated speaker-grille area inside a chassis node.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct GrilleRegion {
    /// Area in logical pixels, relative to the node's upper-left corner.
    pub rect: Rect,
    /// Width of the soft fade at the left and right ends, as a fraction of
    /// the area's width (0 for hard ends).
    pub edge_fade: f32,
}

/// A themed chassis surface. Spawn it on a UI node; the HUD style plugin
/// adds and maintains its [`ChassisMaterial`].
///
/// The material draws inside the node only. Give the node a
/// [`chassis_drop_shadow`] for the lift shadow under floating surfaces.
#[derive(Component, Debug, Clone, PartialEq)]
#[require(Node)]
pub struct Chassis {
    /// Theme surface.
    pub surface: ChassisSurface,
    /// Corner that takes the surface's chamfer, for panels and the dock.
    pub chamfer: Option<Corner>,
    /// Draw the accent glow along the chamfer.
    pub glow: bool,
    /// Optional speaker-grille perforation.
    pub grille: Option<GrilleRegion>,
}

impl Chassis {
    /// A floating panel with its chamfer and glow at the upper right.
    pub const fn panel() -> Self {
        Self::chamfered(ChassisSurface::Panel)
    }

    /// The dock, chamfered and glowing at the upper right.
    pub const fn dock() -> Self {
        Self::chamfered(ChassisSurface::Dock)
    }

    /// A recessed section card.
    pub const fn tray() -> Self {
        Self::plain(ChassisSurface::Tray)
    }

    /// A sunken input well.
    pub const fn well() -> Self {
        Self::plain(ChassisSurface::Well)
    }

    /// A raised key.
    pub const fn raised() -> Self {
        Self::plain(ChassisSurface::Raised)
    }

    const fn chamfered(surface: ChassisSurface) -> Self {
        Self {
            surface,
            chamfer: Some(Corner::TopRight),
            glow: true,
            grille: None,
        }
    }

    const fn plain(surface: ChassisSurface) -> Self {
        Self {
            surface,
            chamfer: None,
            glow: false,
            grille: None,
        }
    }

    /// The same chassis with a grille over `rect`.
    pub fn with_grille(mut self, rect: Rect, edge_fade: f32) -> Self {
        self.grille = Some(GrilleRegion { rect, edge_fade });
        self
    }

    /// The same chassis with its chamfer at `corner`, or none.
    pub fn with_chamfer(mut self, corner: Option<Corner>) -> Self {
        self.chamfer = corner;
        self
    }

    /// The same chassis with or without the chamfer glow.
    pub fn with_glow(mut self, glow: bool) -> Self {
        self.glow = glow;
        self
    }

    /// Outline under `theme`, for drawing and hit tests.
    pub fn shape(&self, theme: &Theme) -> CornerShape {
        let shape = &theme.shape;
        let (radius, chamfer) = match self.surface {
            ChassisSurface::Panel => (shape.corner_radius_px, shape.chamfer_px),
            ChassisSurface::Dock => (shape.dock_radius_px, shape.dock_chamfer_px),
            ChassisSurface::Tray => (theme.section.radius_px, 0.0),
            ChassisSurface::Well | ChassisSurface::Raised => (shape.control_radius_px, 0.0),
        };
        let rounded = CornerShape::rounded(radius);
        match self.chamfer {
            Some(corner) if chamfer > 0.0 => {
                rounded.with_chamfer(corner, chamfer, CHAMFER_SOFTEN_PX)
            }
            _ => rounded,
        }
    }

    /// Whether `point`, relative to the node's upper-left corner in logical
    /// pixels, lands on the visible surface of a node of `size`.
    pub fn contains(&self, theme: &Theme, size: Vec2, point: Vec2) -> bool {
        self.shape(theme).contains(size, point)
    }
}

/// The lift shadow the design puts under floating chassis surfaces. Bevy
/// draws it as a rounded box, so it is a few pixels off under a chamfer.
pub fn chassis_drop_shadow() -> BoxShadow {
    let shadow = |alpha, y, blur| ShadowStyle {
        color: Color::srgba(0.0, 0.0, 0.0, alpha),
        x_offset: Val::Px(0.0),
        y_offset: Val::Px(y),
        spread_radius: Val::Px(0.0),
        blur_radius: Val::Px(blur),
    };
    BoxShadow(vec![shadow(0.5, 18.0, 26.0), shadow(0.55, 3.0, 4.0)])
}

/// Shader parameters for [`ChassisMaterial`]. Colors are sRGB with
/// straight alpha; lengths are logical pixels.
#[derive(ShaderType, Debug, Clone, Default, PartialEq)]
pub struct ChassisUniform {
    /// Upper gradient stop.
    pub fill_top: Vec4,
    /// Lower gradient stop.
    pub fill_bottom: Vec4,
    /// Inner line along the upper edge.
    pub top_line: Vec4,
    /// Inner line along the lower edge.
    pub bottom_line: Vec4,
    /// Hairline outline.
    pub outline: Vec4,
    /// Corner radii in [`Corner`] order.
    pub radii: Vec4,
    /// Corner cuts in [`Corner`] order.
    pub chamfers: Vec4,
    /// Cut softening, outline width, gradient end (0..1), scale factor.
    pub shape: Vec4,
    /// Inner shadow offset, blur and opacity, then grain strength.
    pub inset: Vec4,
    /// Grain tint.
    pub grain_tint: Vec4,
    /// Grille area: x, y, width, height (zero width disables it).
    pub grille_rect: Vec4,
    /// Grille pitch, hole radius, opacity and edge fade.
    pub grille: Vec4,
    /// Grille hole color.
    pub grille_recess: Vec4,
    /// Grille lower-lip color.
    pub grille_rim: Vec4,
    /// Chamfer glow start color.
    pub glow_start: Vec4,
    /// Chamfer glow end color.
    pub glow_end: Vec4,
    /// Glow corner index (negative: none), stroke width, halo blur and
    /// halo opacity.
    pub glow: Vec4,
}

/// UI material for [`Chassis`] surfaces.
#[derive(Asset, TypePath, AsBindGroup, Debug, Clone, PartialEq)]
pub struct ChassisMaterial {
    /// Shader parameters.
    #[uniform(0)]
    pub uniform: ChassisUniform,
}

impl UiMaterial for ChassisMaterial {
    fn fragment_shader() -> ShaderRef {
        "embedded://spatial_viewer_ui/hud_style/shaders/chassis.wgsl".into()
    }
}

impl HudMaterialSpec for Chassis {
    type Material = ChassisMaterial;

    fn material(&self, theme: &Theme, node: NodeMetrics) -> ChassisMaterial {
        ChassisMaterial {
            uniform: chassis_uniform(self, theme, node),
        }
    }
}

/// Fill, inner lines and inner shadow of one surface.
struct SurfaceLook {
    fill: Gradient,
    alpha: f32,
    gradient_end: f32,
    top_line: Vec4,
    bottom_line: Vec4,
    outline: Vec4,
    inset: Vec3,
    grain: f32,
}

fn surface_look(surface: ChassisSurface, theme: &Theme) -> SurfaceLook {
    let black = |alpha| Vec4::new(0.0, 0.0, 0.0, alpha);
    let specular = srgb(theme.border.specular);
    let subtle = srgb(theme.border.subtle);
    let grain = theme.surface.grain_strength;
    let chassis = |fill| SurfaceLook {
        fill,
        alpha: theme.surface.chassis_alpha,
        gradient_end: 0.8,
        top_line: specular,
        bottom_line: black(0.6),
        outline: subtle,
        inset: Vec3::ZERO,
        grain,
    };
    match surface {
        ChassisSurface::Panel | ChassisSurface::Dock => chassis(theme.surface.chassis),
        ChassisSurface::Raised => SurfaceLook {
            gradient_end: 1.0,
            bottom_line: black(0.5),
            ..chassis(theme.surface.raised)
        },
        ChassisSurface::Tray => SurfaceLook {
            fill: theme.surface.tray,
            alpha: 1.0,
            gradient_end: 1.0,
            top_line: Vec4::ZERO,
            bottom_line: subtle,
            outline: black(0.35),
            inset: Vec3::new(2.0, 6.0, 0.72),
            grain: 0.0,
        },
        ChassisSurface::Well => SurfaceLook {
            fill: theme.surface.sunken,
            alpha: 1.0,
            gradient_end: 1.0,
            top_line: Vec4::ZERO,
            bottom_line: subtle,
            outline: Vec4::ZERO,
            inset: Vec3::new(2.0, 5.0, 0.85),
            grain: 0.0,
        },
    }
}

/// Map a chassis spec and the theme onto shader parameters.
pub fn chassis_uniform(chassis: &Chassis, theme: &Theme, node: NodeMetrics) -> ChassisUniform {
    let look = surface_look(chassis.surface, theme);
    let shape = chassis.shape(theme);
    let glow_corner = chassis
        .chamfer
        .filter(|corner| chassis.glow && shape.chamfers[corner.index()] > 0.0);
    let grille = &theme.grille;
    let (grille_rect, edge_fade) = chassis.grille.map_or((Vec4::ZERO, 0.0), |region| {
        let rect = region.rect;
        (
            Vec4::new(rect.min.x, rect.min.y, rect.width(), rect.height()),
            region.edge_fade,
        )
    });
    ChassisUniform {
        fill_top: srgb_with_alpha(look.fill.top, look.alpha),
        fill_bottom: srgb_with_alpha(look.fill.bottom, look.alpha),
        top_line: look.top_line,
        bottom_line: look.bottom_line,
        outline: look.outline,
        radii: shape.radii_vec(),
        chamfers: shape.chamfers_vec(),
        shape: Vec4::new(
            shape.soften,
            theme.border.hairline_px,
            look.gradient_end,
            node.scale,
        ),
        inset: look.inset.extend(look.grain),
        grain_tint: srgb(theme.ink.primary),
        grille_rect,
        grille: Vec4::new(grille.pitch_px, grille.radius_px, grille.opacity, edge_fade),
        grille_recess: srgb(grille.recess),
        grille_rim: srgb(grille.rim),
        glow_start: srgb(theme.shape.chamfer_glow_start),
        glow_end: srgb(theme.shape.chamfer_glow_end),
        glow: Vec4::new(
            glow_corner.map_or(-1.0, |corner| corner.index() as f32),
            theme.border.chamfer_stroke_px,
            6.0,
            0.45,
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use spatial_theme::{Rgba, ThemeRegistry, CLASSIC_PRESET_ID};

    const NODE: NodeMetrics = NodeMetrics {
        size: Vec2::new(400.0, 200.0),
        scale: 2.0,
    };

    #[test]
    fn panel_maps_theme_tokens_to_srgb_uniforms() {
        let theme = Theme::default();
        let uniform = chassis_uniform(&Chassis::panel(), &theme, NODE);
        let top = theme.surface.chassis.top;
        assert_eq!(
            uniform.fill_top,
            srgb_with_alpha(top, theme.surface.chassis_alpha)
        );
        // Uniforms keep the token's sRGB channels; shaders encode on output.
        assert_eq!(
            uniform.fill_top.truncate(),
            Vec4::from_array(top.0).truncate()
        );
        assert_eq!(uniform.chamfers.y, theme.shape.chamfer_px);
        assert_eq!(uniform.radii.x, theme.shape.corner_radius_px);
        assert_eq!(uniform.glow.x, Corner::TopRight.index() as f32);
        assert_eq!(uniform.shape.w, 2.0);
        assert_eq!(uniform.inset.w, theme.surface.grain_strength);
    }

    #[test]
    fn classic_has_no_chamfer_or_glow() {
        let theme = ThemeRegistry::get(CLASSIC_PRESET_ID).expect("classic preset");
        let uniform = chassis_uniform(&Chassis::panel(), &theme, NODE);
        assert_eq!(uniform.chamfers, Vec4::ZERO);
        assert!(uniform.glow.x < 0.0);
        assert_eq!(uniform.grille.z, 0.0);
    }

    #[test]
    fn grille_rect_and_trays() {
        let theme = Theme::default();
        let rect = Rect::new(10.0, 4.0, 210.0, 18.0);
        let chassis = Chassis::tray().with_grille(rect, 0.15);
        let uniform = chassis_uniform(&chassis, &theme, NODE);
        assert_eq!(uniform.grille_rect, Vec4::new(10.0, 4.0, 200.0, 14.0));
        assert_eq!(uniform.grille.w, 0.15);
        assert_eq!(uniform.radii.x, theme.section.radius_px);
        assert!(uniform.inset.z > 0.0);
        assert_eq!(uniform.fill_top, srgb(theme.surface.tray.top));
    }

    #[test]
    fn hit_test_follows_the_theme_chamfer() {
        let theme = Theme::default();
        let size = Vec2::new(300.0, 120.0);
        let corner = Vec2::new(size.x - 6.0, 6.0);
        assert!(!Chassis::panel().contains(&theme, size, corner));
        let classic = ThemeRegistry::get(CLASSIC_PRESET_ID).expect("classic preset");
        // Classic rounds the corner by 15 px instead: the point is 12.7 px
        // from the arc's center, inside its radius.
        assert!(Chassis::panel().contains(&classic, size, corner));
        assert!(Chassis::panel().contains(&theme, size, Vec2::new(150.0, 60.0)));
    }

    #[test]
    fn chassis_alpha_scales_the_fill() {
        let mut theme = Theme::default();
        theme.surface.chassis_alpha = 0.5;
        theme.surface.chassis.top = Rgba::new(0.2, 0.2, 0.2, 0.8);
        let uniform = chassis_uniform(&Chassis::dock(), &theme, NODE);
        assert!((uniform.fill_top.w - 0.4).abs() < 1e-6);
        assert_eq!(uniform.radii.x, theme.shape.dock_radius_px);
    }
}
