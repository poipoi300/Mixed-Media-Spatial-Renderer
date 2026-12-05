//! Keeps each styled node's UI material in step with its spec component,
//! its layout size, the window scale factor and the theme.

use bevy::prelude::*;
use bevy::ui_render::prelude::{MaterialNode, UiMaterial};
use spatial_theme::Theme;

use super::theme::HudTheme;

/// Size and scale factor of the node a material draws.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct NodeMetrics {
    /// Node size in logical pixels.
    pub size: Vec2,
    /// Physical pixels per logical pixel.
    pub scale: f32,
}

impl NodeMetrics {
    /// Metrics of a laid-out node.
    pub fn of(node: &ComputedNode) -> Self {
        let inverse = node.inverse_scale_factor();
        let scale = if inverse > 0.0 { inverse.recip() } else { 1.0 };
        Self {
            size: node.size() * inverse,
            scale,
        }
    }
}

/// A component describing a themed UI node that one material draws.
pub trait HudMaterialSpec: Component {
    /// Material the spec renders with.
    type Material: UiMaterial + PartialEq;

    /// Material for this spec under `theme`, for a node with `node` metrics.
    fn material(&self, theme: &Theme, node: NodeMetrics) -> Self::Material;
}

/// A styled node: its spec, layout and current material, if any.
type StyledNode<S> = (
    Entity,
    Ref<'static, S>,
    Ref<'static, ComputedNode>,
    Option<&'static MaterialNode<<S as HudMaterialSpec>::Material>>,
);

/// Create or update the material of every spec whose inputs changed.
///
/// Runs after layout so a node's first material already has its size, and
/// writes an asset only when its parameters differ.
pub fn sync_hud_materials<S: HudMaterialSpec>(
    mut commands: Commands,
    theme: Res<HudTheme>,
    mut materials: ResMut<Assets<S::Material>>,
    nodes: Query<StyledNode<S>>,
) {
    let theme_changed = theme.is_changed();
    for (entity, spec, node, handle) in &nodes {
        let stale = theme_changed || spec.is_changed() || node.is_changed();
        if !stale && handle.is_some() {
            continue;
        }
        let material = spec.material(&theme, NodeMetrics::of(&node));
        let id = handle.map(|handle| handle.id());
        match id.and_then(|id| materials.get(id)) {
            Some(old) if *old == material => {}
            // Only `get_mut` marks the asset changed, so take it once the
            // parameters are known to differ.
            Some(_) => {
                if let Some(old) = id.and_then(|id| materials.get_mut(id)) {
                    *old = material;
                }
            }
            None => {
                commands
                    .entity(entity)
                    .insert(MaterialNode(materials.add(material)));
            }
        }
    }
}
