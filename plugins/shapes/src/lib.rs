//! The bundled layout for geometric shapes and source folders.

mod folders;
mod geometry;
mod panel;

use std::collections::VecDeque;
use std::path::Path;
use std::sync::Mutex;

use anyhow::ensure;
use sha2::{Digest, Sha256};
use spatial_sdk::api::{PanelLayoutHint, StatLine};
use spatial_sdk::protocol::{
    LayoutPointOutput, LayoutProjectParams, LayoutProjectResult, ScoreAxisPolicy,
};
use spatial_sdk::{
    AttachmentMap, CancelToken, LayoutHandler, PluginContext, PluginLifecycle, Result,
};

use crate::geometry::{Layout, Rng, Shape};
use crate::panel::{Controls, RANDOMIZE};

const MAX_SHUFFLED_CATALOGS: usize = 32;

/// Keeps Randomize repeatable across pages and isolated by catalog membership.
#[derive(Default)]
pub struct Shapes {
    shuffles: Mutex<VecDeque<([u8; 32], u64)>>,
}

impl PluginLifecycle for Shapes {
    fn plugin_version(&self) -> &str {
        env!("CARGO_PKG_VERSION")
    }

    fn capabilities(&self) -> Vec<String> {
        vec!["layout".into()]
    }
}

impl LayoutHandler for Shapes {
    fn project(
        &self,
        _ctx: &PluginContext,
        cancel: &CancelToken,
        params: LayoutProjectParams,
        attachments: AttachmentMap,
    ) -> Result<LayoutProjectResult> {
        self.project_layout(&params, &attachments, cancel)
    }
}

impl Shapes {
    pub fn project_layout(
        &self,
        params: &LayoutProjectParams,
        attachments: &AttachmentMap,
        cancel: &CancelToken,
    ) -> Result<LayoutProjectResult> {
        ensure!(params.layout_id == "shapes", "unknown Shapes layout");
        cancel.check()?;
        let total = params.item_ids.len();
        let columns = &params.facet_columns;
        let paths = folders::facet(columns, attachments, "std.path", total)?;
        let from_urls = folders::facet(columns, attachments, "std.source_url", total)?
            .iter()
            .flatten()
            .count();
        let (controls, error) = Controls::read(&params.control_values, from_urls != 0);
        if let Some(activated) = params.activated.as_deref() {
            let error = error.or_else(|| {
                (!matches!(
                    activated,
                    "shape" | "fill" | "radius" | "jitter" | "debug_scores" | "seed" | RANDOMIZE
                ))
                .then(|| format!("Unknown Shapes control '{activated}'."))
            });
            if error.is_some() {
                return Ok(LayoutProjectResult {
                    error,
                    ..Default::default()
                });
            }
        }

        let hierarchical = controls.shape == Shape::Folders;
        let levels = if hierarchical {
            folders::hierarchy(columns, attachments, &paths)?
        } else {
            Vec::new()
        };
        let videos = paths.iter().flatten().filter(|path| is_video(path)).count();
        let mut hash = Sha256::new();
        for item_id in &params.item_ids {
            hash.update(item_id.to_le_bytes());
        }
        let catalog: [u8; 32] = hash.finalize_reset().into();
        let shuffle_round = self.shuffle_round(
            catalog,
            total != 0 && params.activated.as_deref() == Some(RANDOMIZE),
        );
        let seed = controls.seed_value();
        let mut order: Vec<_> = (0..total).collect();
        if shuffle_round > 0 {
            Rng::new(seed ^ shuffle_round.wrapping_mul(0x9E37_79B9)).shuffle(&mut order);
        }

        let points = if hierarchical {
            folders::project(
                &params.item_ids,
                &levels,
                &order,
                params.offset,
                params.limit,
            )
        } else {
            let layout = Layout {
                shape: controls.shape,
                fill: controls.fill,
                radius: controls.radius as f32,
                jitter: controls.jitter,
                seed,
            };
            order
                .iter()
                .zip(layout.positions(total))
                .skip(params.offset)
                .take(params.limit)
                .map(|(&row, position)| LayoutPointOutput {
                    item_id: params.item_ids[row],
                    position,
                    coordinate_labels: position.map(|axis| Some(format!("{axis:.1}"))),
                    group: None,
                    mutable_position: false,
                })
                .collect()
        };
        cancel.check()?;

        hash.update(catalog);
        hash.update(controls.shape.id());
        hash.update(shuffle_round.to_le_bytes());
        if shuffle_round != 0 || (!hierarchical && controls.jitter) {
            hash.update(seed.to_le_bytes());
        }
        if hierarchical {
            for row in &levels {
                for label in row {
                    hash.update((label.len() as u64).to_le_bytes());
                    hash.update(label);
                }
            }
        } else {
            hash.update((controls.radius as f32).to_le_bytes());
            hash.update([u8::from(controls.jitter)]);
            if controls.shape.has_fill() {
                hash.update(controls.fill.id());
            }
        }

        let description = controls.description();
        let shown = points.len();
        let stats = [
            ("shape", description.clone()),
            ("shown", format!("{shown} / {total}")),
            ("videos", videos.to_string()),
            ("radius", format!("{:.1}", controls.radius)),
            ("shuffles", shuffle_round.to_string()),
            ("from URLs", from_urls.to_string()),
        ]
        .map(|(label, value)| StatLine {
            label: label.into(),
            value,
        })
        .into();

        Ok(LayoutProjectResult {
            frame_id: format!("shapes:{}", hex::encode(hash.finalize())),
            axis_labels: controls.shape.axis_labels(),
            points,
            score_axis: if hierarchical {
                ScoreAxisPolicy::Unsupported
            } else {
                ScoreAxisPolicy::ZOverride
            },
            summary: format!("{description}  {shown} pts"),
            stats,
            layout_hint: PanelLayoutHint::Compact,
            sections: vec![serde_json::to_value(controls.section(total))?],
            clear_drafts: params.activated.is_some(),
            ..Default::default()
        })
    }

    fn shuffle_round(&self, catalog: [u8; 32], activate: bool) -> u64 {
        let mut shuffles = self.shuffles.lock().unwrap();
        let entry = shuffles.iter().position(|(key, _)| *key == catalog);
        if !activate {
            return entry.map_or(0, |index| shuffles[index].1);
        }
        let round = entry
            .and_then(|index| shuffles.remove(index))
            .map_or(1, |(_, round)| round + 1);
        if shuffles.len() == MAX_SHUFFLED_CATALOGS {
            shuffles.pop_front();
        }
        shuffles.push_back((catalog, round));
        round
    }
}

fn is_video(path: &str) -> bool {
    Path::new(path)
        .extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| {
            ["mp4", "webm", "mov", "mkv", "m4v", "avi", "ogv"]
                .iter()
                .any(|video| extension.eq_ignore_ascii_case(video))
        })
}
