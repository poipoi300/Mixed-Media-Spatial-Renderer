//! The bundled layout for a grid over catalog facets and score channels.

mod facets;
mod panel;

use std::collections::BTreeMap;

use anyhow::ensure;
use sha2::{Digest, Sha256};
use spatial_geometry::SlotGrid;
use spatial_sdk::api::{PanelLayoutHint, PointGroup, StatLine};
use spatial_sdk::protocol::{
    LayoutPointOutput, LayoutProjectParams, LayoutProjectResult, ScoreAxisPolicy,
};
use spatial_sdk::{
    AttachmentMap, CancelToken, LayoutHandler, PluginContext, PluginLifecycle, Result,
};

use crate::facets::{missing_label, Facets, NONE};
use crate::panel::{Controls, Packing, AXIS_LABELS};

pub struct Dimensions;

impl PluginLifecycle for Dimensions {
    fn plugin_version(&self) -> &str {
        env!("CARGO_PKG_VERSION")
    }

    fn capabilities(&self) -> Vec<String> {
        vec!["layout".into()]
    }
}

impl LayoutHandler for Dimensions {
    fn project(
        &self,
        _ctx: &PluginContext,
        cancel: &CancelToken,
        params: LayoutProjectParams,
        attachments: AttachmentMap,
    ) -> Result<LayoutProjectResult> {
        project_layout(&params, &attachments, cancel)
    }
}

pub fn project_layout(
    params: &LayoutProjectParams,
    attachments: &AttachmentMap,
    cancel: &CancelToken,
) -> Result<LayoutProjectResult> {
    ensure!(
        params.layout_id == "dimensions",
        "unknown Dimensions layout"
    );
    cancel.check()?;
    let facets = Facets::new(&params.facet_columns, attachments, params.item_ids.len());
    let (controls, error) = Controls::read(&params.control_values, &facets);
    let error = if controls
        .axes
        .iter()
        .enumerate()
        .any(|(index, key)| key != NONE && controls.axes[..index].contains(key))
    {
        Some("Each axis needs its own dimension.".into())
    } else {
        params.activated.as_deref().and_then(|activated| {
            error.or_else(|| {
                (!Controls::accepts_activation(activated))
                    .then(|| format!("Unknown Dimensions control '{activated}'."))
            })
        })
    };
    if error.is_some() {
        return Ok(LayoutProjectResult {
            error,
            ..Default::default()
        });
    }
    let place_score = params.place_score_channel.as_deref();
    let mut keys = controls.axes.each_ref().map(String::as_str);
    if let Some(channel) = place_score {
        keys[2] = channel;
    }
    let axes = [
        facets.axis(keys[0], controls.bucket_count)?,
        facets.axis(keys[1], controls.bucket_count)?,
        facets.axis(keys[2], controls.bucket_count)?,
    ];
    let axis_labels = keys.map(|key| (key != NONE).then(|| facets.display_name(key)));

    let mut reasons = BTreeMap::new();
    let mut cells = BTreeMap::<[u32; 3], usize>::new();
    let mut items = Vec::with_capacity(params.item_ids.len());
    for (row, &id) in params.item_ids.iter().enumerate() {
        if row % 1024 == 0 {
            cancel.check()?;
        }
        let index = axes.each_ref().map(|axis| axis.ranks[row]);
        if controls.unmapped_missing {
            let missing =
                (0..3).find(|&axis| keys[axis] != NONE && axes[axis].label(index[axis]).is_none());
            if let Some(axis) = missing {
                reasons.insert(
                    id,
                    format!(
                        "Missing {}",
                        axis_labels[axis].as_deref().unwrap_or(keys[axis])
                    ),
                );
                continue;
            }
        }

        let size = cells.entry(index).or_default();
        items.push((id, index, *size));
        *size += 1;
    }
    let mut hash = Sha256::new();
    hash.update(serde_json::to_vec(&keys)?);
    hash.update(controls.packing.id());
    hash.update(controls.spacing.to_le_bytes());
    if keys.iter().any(|key| facets.uses_numeric_buckets(key)) {
        hash.update(controls.bucket_count.to_le_bytes());
    }
    hash.update([u8::from(controls.unmapped_missing)]);
    let cells = cells
        .into_iter()
        .map(|(index, size)| {
            let raw_labels = std::array::from_fn::<_, 3, _>(|axis| axes[axis].label(index[axis]));
            // The values, including null, identify a group across projected pages.
            let key = serde_json::to_string(&(keys, raw_labels))?;
            let labels = std::array::from_fn(|axis| {
                (keys[axis] != NONE).then(|| {
                    raw_labels[axis]
                        .unwrap_or_else(|| missing_label(keys[axis]))
                        .to_owned()
                })
            });
            let block = Block::holding(size, controls.packing);
            Ok((index, Cell { block, key, labels }))
        })
        .collect::<Result<BTreeMap<_, _>>>()?;
    let grid = SlotGrid::pack(cells.iter().map(|(&index, cell)| {
        (
            index,
            cell.block
                .extent
                .map(|span| 1.0 + (span - 1) as f32 * controls.spacing)
                .into(),
        )
    }));

    let points = items
        .iter()
        .skip(params.offset)
        .take(params.limit)
        .map(|&(item_id, index, slot)| {
            let cell = &cells[&index];
            let offset = cell.block.offset(slot).map(|axis| axis * controls.spacing);
            let center = grid.center(index);
            LayoutPointOutput {
                item_id,
                position: std::array::from_fn(|axis| center[axis] + offset[axis]),
                group: Some(PointGroup {
                    key: cell.key.clone(),
                    index,
                    offset,
                }),
                coordinate_labels: cell.labels.clone(),
                mutable_position: false,
            }
        })
        .collect::<Vec<_>>();
    cancel.check()?;

    let (options, total_coordinates) =
        facets.options(&controls.axes, place_score, controls.bucket_count);
    let counts = axes.each_ref().map(|axis| axis.coordinate_count());
    let cell_count = counts
        .map(|count| count.max(1) as f64)
        .into_iter()
        .product::<f64>();
    let total = params.item_ids.len();
    let mut stats: Vec<_> = AXIS_LABELS
        .into_iter()
        .enumerate()
        .map(|(index, label)| {
            let Some(axis) = &axis_labels[index] else {
                return StatLine {
                    label: label.into(),
                    value: "--".into(),
                };
            };
            let count = counts[index];
            let share = 100.0 * count as f64 / total_coordinates.max(1) as f64;
            StatLine {
                label: format!("{label} {axis}"),
                value: format!("{count} / {share:.1}%"),
            }
        })
        .collect();
    stats.extend([
        StatLine {
            label: "groups".into(),
            value: cells.len().to_string(),
        },
        StatLine {
            label: "items".into(),
            value: format!("{} / {total}", items.len()),
        },
        StatLine {
            label: "shown".into(),
            value: format!("{} / {total}", points.len()),
        },
        StatLine {
            label: "per cell".into(),
            value: format!("{:.4}", total as f64 / cell_count),
        },
    ]);
    Ok(LayoutProjectResult {
        frame_id: format!("dimensions:{}", hex::encode(hash.finalize())),
        axis_labels,
        points,
        unmapped_reasons: reasons,
        score_axis: ScoreAxisPolicy::Axis,
        summary: format!("{} groups · {} items", cells.len(), items.len()),
        stats,
        layout_hint: PanelLayoutHint::Compact,
        sections: vec![serde_json::to_value(
            controls.section(options, place_score.map(|key| facets.display_name(key))),
        )?],
        clear_drafts: params.activated.is_some(),
        ..Default::default()
    })
}

struct Cell {
    block: Block,
    key: String,
    labels: [Option<String>; 3],
}

struct Block {
    columns: usize,
    rows: usize,
    extent: [usize; 3],
}

impl Block {
    fn holding(count: usize, packing: Packing) -> Self {
        match packing {
            Packing::Compact => Self::compact(count),
            Packing::Flat => {
                let columns = (count as f64).sqrt().ceil() as usize;
                Self::new(count, columns, count.div_ceil(columns))
            }
        }
    }

    fn new(count: usize, columns: usize, rows: usize) -> Self {
        Self {
            columns,
            rows,
            extent: [
                columns.min(count),
                rows.min(count.div_ceil(columns)),
                count.div_ceil(columns * rows),
            ],
        }
    }

    fn compact(count: usize) -> Self {
        let mut best = Self::new(count, count, 1);
        let mut best_score = best.score(count);
        for columns in axis_candidates(count, (count as f64).cbrt()) {
            let remaining = count.div_ceil(columns);
            for rows in axis_candidates(remaining, (remaining as f64).sqrt()) {
                let layers = remaining.div_ceil(rows);
                for (columns, rows) in [
                    (columns, rows),
                    (columns, layers),
                    (rows, columns),
                    (rows, layers),
                    (layers, columns),
                    (layers, rows),
                ] {
                    let candidate = Self::new(count, columns, rows);
                    let score = candidate.score(count);
                    if score < best_score {
                        best = candidate;
                        best_score = score;
                    }
                }
            }
        }
        best
    }

    fn score(&self, count: usize) -> (f64, usize, usize, usize, usize, usize, usize) {
        let [width, height, depth] = self.extent;
        let largest = width.max(height).max(depth);
        let smallest = width.min(height).min(depth);
        (
            largest as f64 / smallest as f64,
            largest,
            width * height * depth,
            self.columns * self.rows * depth - count,
            depth,
            self.rows,
            self.columns,
        )
    }

    fn offset(&self, slot: usize) -> [f32; 3] {
        let cells_per_layer = self.rows * self.columns;
        let coordinate = [
            slot % self.columns,
            slot % cells_per_layer / self.columns,
            slot / cells_per_layer,
        ];
        std::array::from_fn(|axis| coordinate[axis] as f32 - (self.extent[axis] - 1) as f32 * 0.5)
    }
}

fn axis_candidates(limit: usize, ideal: f64) -> impl Iterator<Item = usize> {
    let scaled = [0.5, 0.75, 1.0, 1.25, 1.5, 2.0, 3.0]
        .map(|factor| (ideal * factor).round_ties_even() as usize);
    let rounded = ideal.round_ties_even() as usize;
    [1, limit]
        .into_iter()
        .chain(scaled)
        .chain((-4..=4).map(move |delta| rounded.saturating_add_signed(delta)))
        .filter(move |&axis| (1..=limit).contains(&axis))
        .collect::<std::collections::BTreeSet<_>>()
        .into_iter()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compact_packing_prefers_cube_aspect_ratio() {
        assert_eq!(Block::holding(9, Packing::Compact).extent, [3, 2, 2]);
        assert_eq!(Block::holding(9, Packing::Flat).extent, [3, 3, 1]);
        assert_eq!(Block::holding(25, Packing::Compact).extent, [3, 3, 3]);
    }
}
