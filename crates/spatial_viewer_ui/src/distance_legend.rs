//! The scale for the current distance fill and the separate grid-order readout.
use bevy::prelude::*;

use crate::hud_chrome::{spawn_hud_text, style_pill};
use crate::{display_if, pill_node, DebugSettings, LabelInk, TextRole, ViewerUiPanel};

/// Viridis sampled every sixteenth. The swatches and mesh share these sRGB stops.
pub const VIRIDIS: [[u8; 3]; 17] = [
    [68, 1, 84],
    [72, 24, 106],
    [71, 45, 123],
    [66, 64, 134],
    [59, 82, 139],
    [51, 99, 141],
    [44, 114, 142],
    [38, 130, 142],
    [33, 145, 140],
    [31, 160, 136],
    [40, 174, 128],
    [63, 188, 115],
    [94, 201, 98],
    [132, 212, 75],
    [173, 220, 48],
    [216, 226, 25],
    [253, 231, 37],
];

#[derive(Default, Clone, Copy, Debug, PartialEq, Eq)]
pub enum DistanceMetric {
    MapStep,
    MapNeighbor,
    #[default]
    WorldStep,
    WorldNeighbor,
}

#[derive(Default, Clone, Copy, Debug, PartialEq)]
pub enum DistanceScale {
    #[default]
    Empty,
    Uniform,
    Range {
        low: f32,
        high: f32,
    },
}

#[derive(Resource, Default)]
pub struct DistanceLegend {
    pub metric: DistanceMetric,
    pub scale: DistanceScale,
    pub selection_capped: bool,
    pub order: Option<String>,
}

impl DistanceLegend {
    fn readout(&self) -> String {
        let metric = match self.metric {
            DistanceMetric::MapStep => "Map distance per grid step",
            DistanceMetric::MapNeighbor => "Map neighbor distance",
            DistanceMetric::WorldStep => "World distance per grid step",
            DistanceMetric::WorldNeighbor => "World neighbor distance",
        };
        let scale = match self.scale {
            DistanceScale::Empty => "No connected neighbors.".into(),
            DistanceScale::Uniform => "Even spacing — no variation.".into(),
            DistanceScale::Range { low, high } => {
                let (left, right) = (format!("{low:.4}"), format!("{high:.4}"));
                if (low != high && left == right) || left.len() + right.len() > 20 {
                    format!("≤ {low:.5e} — ≥ {high:.5e}")
                } else {
                    format!("≤ {left} — ≥ {right}")
                }
            }
        };
        let mut text = format!("{metric}\n{scale}");
        if self.selection_capped {
            text.push_str("\nShowing diagonals for 64 selected images.");
        }
        if let Some(order) = &self.order {
            text.push('\n');
            text.push_str(order);
        }
        text
    }
}

#[derive(Component)]
pub struct DistanceReadout;

#[derive(Component)]
pub struct DistanceRamp;

/// The legend's own chip in the right column, there while the overlay is on.
pub(crate) fn spawn(parent: &mut ChildSpawnerCommands) {
    parent
        .spawn(pill_node(300.0, ViewerUiPanel::DistanceLegend))
        .insert(Node {
            display: Display::None,
            width: Val::Px(300.0),
            padding: UiRect::axes(Val::Px(14.0), Val::Px(10.0)),
            flex_direction: FlexDirection::Column,
            row_gap: Val::Px(6.0),
            ..default()
        })
        .with_children(|chip| {
            style_pill(chip, true);
            chip.spawn((
                DistanceRamp,
                Node {
                    display: Display::None,
                    width: Val::Percent(100.),
                    height: Val::Px(6.),
                    ..default()
                },
            ))
            .with_children(|ramp| {
                for [r, g, b] in VIRIDIS {
                    #[allow(clippy::disallowed_methods)] // Viridis perceptual distance colormap
                    let swatch = Color::srgb_u8(r, g, b);
                    ramp.spawn((
                        Node {
                            flex_grow: 1.,
                            ..default()
                        },
                        BackgroundColor(swatch),
                    ));
                }
            });
            spawn_hud_text(chip, DistanceReadout, TextRole::Label, LabelInk::Primary);
        });
}

pub fn update_distance_legend(
    settings: Res<DebugSettings>,
    legend: Res<DistanceLegend>,
    mut chips: Query<(Ref<ViewerUiPanel>, &mut Node), Without<DistanceRamp>>,
    mut readout: Query<&mut Text, With<DistanceReadout>>,
    mut ramp: Query<&mut Node, With<DistanceRamp>>,
) {
    let added = chips
        .iter()
        .any(|(panel, _)| panel.is_added() && matches!(*panel, ViewerUiPanel::DistanceLegend));
    if !settings.is_changed() && !legend.is_changed() && !added {
        return;
    }
    let shown = settings.show_distance_indicator;
    for (panel, mut node) in &mut chips {
        if matches!(*panel, ViewerUiPanel::DistanceLegend) {
            crate::set_field(&mut node, |node| &mut node.display, display_if(shown));
        }
    }
    if shown {
        for mut text in &mut readout {
            crate::set_text_if_neq(&mut text, legend.readout());
        }
    }
    let ranged = matches!(legend.scale, DistanceScale::Range { .. });
    for mut node in &mut ramp {
        crate::set_field(&mut node, |node| &mut node.display, display_if(ranged));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_legend_shows_with_the_overlay_and_says_metric_range_and_order() {
        let mut app = crate::menu_layout_tests::layout_app(UVec2::new(600, 540));
        app.init_resource::<DebugSettings>()
            .init_resource::<DistanceLegend>()
            .add_systems(Update, update_distance_legend);
        app.world_mut()
            .commands()
            .spawn(Node {
                flex_direction: FlexDirection::Column,
                ..default()
            })
            .with_children(spawn);
        app.world_mut().flush();
        app.update();
        let chip = |app: &mut App| {
            let world = app.world_mut();
            world
                .query::<(&ViewerUiPanel, &Node)>()
                .iter(world)
                .find(|(panel, _)| matches!(panel, ViewerUiPanel::DistanceLegend))
                .map(|(_, node)| node.display)
                .expect("legend chip")
        };
        let mut readout = app
            .world_mut()
            .query_filtered::<&Text, With<DistanceReadout>>();
        let mut ramp = app
            .world_mut()
            .query_filtered::<(&Node, &Children), With<DistanceRamp>>();
        assert_eq!(chip(&mut app), Display::None);
        app.world_mut()
            .resource_mut::<DebugSettings>()
            .show_distance_indicator = true;
        app.update();
        assert_eq!(chip(&mut app), Display::Flex);
        assert_eq!(
            readout.single(app.world()).unwrap().0,
            "World distance per grid step\nNo connected neighbors."
        );
        assert_eq!(ramp.single(app.world()).unwrap().0.display, Display::None);
        app.world_mut().resource_mut::<DistanceLegend>().scale = DistanceScale::Uniform;
        app.update();
        let text = readout.single(app.world()).unwrap();
        assert!(text.0.contains("Even spacing — no variation."));
        app.insert_resource(DistanceLegend {
            metric: DistanceMetric::MapStep,
            scale: DistanceScale::Range { low: 0.1, high: 2. },
            order: Some(
                "Order optimizes embedding similarity · mean cosine distance 0.5200 → 0.4600"
                    .into(),
            ),
            selection_capped: true,
        });
        for _ in 0..4 {
            app.update();
        }
        let world = app.world_mut();
        let (layout, node) = world
            .query_filtered::<(&bevy::text::TextLayoutInfo, &ComputedNode), With<DistanceReadout>>()
            .single(world)
            .unwrap();
        assert!(layout.size.x > 0. && layout.size.x <= node.size().x + 0.5);
        assert!(node.size().x <= 300. && layout.size.y <= node.size().y + 0.5);
        assert_eq!(
            readout.single(app.world()).unwrap().0,
            concat!(
                "Map distance per grid step\n≤ 0.1000 — ≥ 2.0000\n",
                "Showing diagonals for 64 selected images.\n",
                "Order optimizes embedding similarity · mean cosine distance 0.5200 → 0.4600",
            )
        );
        let (node, swatches) = ramp.single(app.world()).unwrap();
        assert_eq!(node.display, Display::Flex);
        assert_eq!(swatches.len(), VIRIDIS.len());
        app.world_mut()
            .resource_mut::<DebugSettings>()
            .show_distance_indicator = false;
        app.update();
        assert_eq!(chip(&mut app), Display::None);
    }
}
