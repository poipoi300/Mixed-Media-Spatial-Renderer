//! Laying files out as nested folders by where they came from.
//!
//! Every file names three levels: for a folder root, the root, its first
//! subfolder and the rest of the path below it; for a URL catalog, the
//! catalog, the start page and the page the file was found on. Each level is
//! one axis. Files sharing all three levels form a group, which the viewer
//! shows as a folder, and groups line up along each axis in the order their
//! value first appears, so pages and subfolders keep their order.

use std::collections::HashMap;

use serde::Serialize;

/// What a group-aware viewer needs to lay a point's folder out itself; see
/// the viewer API's `PointGroup`.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct PointGroup {
    pub key: String,
    pub index: [u32; 3],
    pub offset: [f32; 3],
}

/// Where one file goes.
#[derive(Debug, Clone, PartialEq)]
pub struct Placement {
    /// Cube center with every group laid out whole.
    pub position: [f32; 3],
    pub group: Option<PointGroup>,
}

/// Separates the levels of a group key; no label contains it.
const KEY_SEPARATOR: char = '\u{1f}';

/// A group's block of cubes: as close to a cube as its count allows,
/// filled along X, then Y, then Z.
struct Block {
    side: u32,
    extent: [u32; 3],
}

impl Block {
    fn holding(count: u32) -> Self {
        let mut side = (count as f64).cbrt().ceil() as u32;
        // Guards the floating-point root against landing one short.
        while side.pow(3) < count {
            side += 1;
        }
        let side = side.max(1);
        let rows = count.div_ceil(side);
        Self {
            side,
            extent: [side.min(count), side.min(rows), count.div_ceil(side * side)],
        }
    }

    /// Slot `slot`'s cube center relative to the block's center.
    fn offset(&self, slot: u32) -> [f32; 3] {
        let layer_size = self.side * self.side;
        let cell = [
            slot % layer_size % self.side,
            slot % layer_size / self.side,
            slot / layer_size,
        ];
        std::array::from_fn(|axis| cell[axis] as f32 - (self.extent[axis] as f32 - 1.0) * 0.5)
    }
}

/// Slot centers for slots of `widths` laid end to end, the first on 0.
fn touching_centers(widths: &[u32]) -> Vec<f32> {
    let mut centers = Vec::with_capacity(widths.len());
    let mut previous_edge = 0.0;
    for (index, width) in widths.iter().enumerate() {
        let half = *width as f32 * 0.5;
        let center = if index == 0 {
            0.0
        } else {
            previous_edge + half
        };
        previous_edge = center + half;
        centers.push(center);
    }
    centers
}

/// Places files with the given levels. Groups rank along each axis in the
/// order their values first appear in `ranking`, which must hold every value
/// `levels` does; within a group, files fill its block in the order of
/// `levels`. Passing a shuffled `levels` with an unshuffled `ranking` thus
/// reorders files inside their folders while the folders stay in place.
pub fn hierarchy_placements(levels: &[&[String; 3]], ranking: &[&[String; 3]]) -> Vec<Placement> {
    let mut ranks: [HashMap<&str, u32>; 3] = Default::default();
    for labels in ranking {
        for (axis, axis_ranks) in ranks.iter_mut().enumerate() {
            let next = axis_ranks.len() as u32;
            axis_ranks.entry(labels[axis].as_str()).or_insert(next);
        }
    }
    let mut group_sizes: HashMap<[u32; 3], u32> = HashMap::new();
    let mut slots = Vec::with_capacity(levels.len());
    for labels in levels {
        let index: [u32; 3] = std::array::from_fn(|axis| {
            *ranks[axis]
                .get(labels[axis].as_str())
                .expect("the ranking holds every level value")
        });
        let size = group_sizes.entry(index).or_insert(0);
        slots.push((index, *size));
        *size += 1;
    }
    let blocks: HashMap<[u32; 3], Block> = group_sizes
        .iter()
        .map(|(index, count)| (*index, Block::holding(*count)))
        .collect();
    let centers: [Vec<f32>; 3] = std::array::from_fn(|axis| {
        let mut widths = vec![0; ranks[axis].len()];
        for (index, block) in &blocks {
            let width = &mut widths[index[axis] as usize];
            *width = (*width).max(block.extent[axis]);
        }
        touching_centers(&widths)
    });
    levels
        .iter()
        .zip(slots)
        .map(|(labels, (index, slot))| {
            let offset = blocks[&index].offset(slot);
            Placement {
                position: std::array::from_fn(|axis| {
                    centers[axis][index[axis] as usize] + offset[axis]
                }),
                group: Some(PointGroup {
                    key: labels.join(&KEY_SEPARATOR.to_string()),
                    index,
                    offset,
                }),
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn levels(values: &[[&str; 3]]) -> Vec<[String; 3]> {
        values
            .iter()
            .map(|labels| labels.map(str::to_owned))
            .collect()
    }

    fn place(values: &[[&str; 3]]) -> Vec<Placement> {
        let owned = levels(values);
        let levels = owned.iter().collect::<Vec<_>>();
        hierarchy_placements(&levels, &levels)
    }

    #[test]
    fn groups_rank_in_first_appearance_order_on_each_axis() {
        let placements = place(&[
            ["site", "page 2", "/a"],
            ["site", "page 10", "/b"],
            ["site", "page 2", "/a"],
        ]);
        let index = |at: usize| placements[at].group.as_ref().unwrap().index;
        assert_eq!(index(0), [0, 0, 0]);
        assert_eq!(index(1), [0, 1, 1]);
        assert_eq!(index(2), [0, 0, 0]);
        assert_eq!(
            placements[1].group.as_ref().unwrap().key,
            "site\u{1f}page 10\u{1f}/b"
        );
    }

    #[test]
    fn cubes_in_a_group_touch_and_groups_touch_each_other() {
        // Five files in one group need a 2x2x2 block, laid out around its
        // center; the next group's slot starts right after it.
        let mut values = vec![["s", "p", "one"]; 5];
        values.push(["s", "p", "two"]);
        let placements = place(&values);
        let offsets: Vec<[f32; 3]> = placements[..5]
            .iter()
            .map(|placement| placement.group.as_ref().unwrap().offset)
            .collect();
        assert_eq!(
            offsets,
            [
                [-0.5, -0.5, -0.5],
                [0.5, -0.5, -0.5],
                [-0.5, 0.5, -0.5],
                [0.5, 0.5, -0.5],
                [-0.5, -0.5, 0.5],
            ]
        );
        // The second group sits one slot along Z: half its 1-cube width plus
        // half the first group's 2-cube depth past the first center.
        assert_eq!(placements[5].position, [0.0, 0.0, 1.5]);
    }

    #[test]
    fn a_shuffled_order_moves_files_within_folders_not_the_folders() {
        let owned = levels(&[
            ["s", "page 1", "/"],
            ["s", "page 2", "/"],
            ["s", "page 1", "/"],
        ]);
        let ranking: Vec<&[String; 3]> = owned.iter().collect();
        let shuffled = vec![&owned[1], &owned[2], &owned[0]];
        let placements = hierarchy_placements(&shuffled, &ranking);
        let page = |at: usize| placements[at].group.as_ref().unwrap().index[1];
        // Page 2 keeps the second slot although its file now comes first.
        assert_eq!((page(0), page(1), page(2)), (1, 0, 0));
    }

    #[test]
    fn a_block_is_as_close_to_a_cube_as_its_count_allows() {
        assert_eq!(Block::holding(1).extent, [1, 1, 1]);
        assert_eq!(Block::holding(3).extent, [2, 2, 1]);
        assert_eq!(Block::holding(8).extent, [2, 2, 2]);
        assert_eq!(Block::holding(27).extent, [3, 3, 3]);
        assert_eq!(Block::holding(28).extent, [4, 4, 2]);
    }
}
