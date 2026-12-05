//! Silhouette of chamfered, rounded HUD surfaces.
//!
//! [`CornerShape::distance`] is the CPU twin of `corner_shape_distance` in
//! `shaders/hud_common.wgsl`: the shader draws with it and hit tests use it,
//! so a click inside a cut corner misses the surface it can see is not there.
//! Keep the two in step.
//!
//! Corners larger than half the node's shorter side are clamped. Uniforms
//! carry the [`CornerShape::fit`] shape, so the outline, the chamfer glow
//! ([`CornerShape::chamfer_line`]) and hit tests all use the same cut.

use bevy::math::{Vec2, Vec4};
use bevy::ui::{BorderRadius, Val};

/// Corners in the order shape arrays use.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Corner {
    /// Upper left.
    TopLeft = 0,
    /// Upper right.
    TopRight = 1,
    /// Lower right.
    BottomRight = 2,
    /// Lower left.
    BottomLeft = 3,
}

impl Corner {
    /// Index into per-corner arrays.
    pub const fn index(self) -> usize {
        self as usize
    }
}

/// Per-corner outline in logical pixels.
///
/// Each corner is either rounded by its radius or, when its chamfer is
/// positive, cut at 45° with the cut's two vertices rounded by `soften`.
/// Arrays are in [`Corner`] order.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct CornerShape {
    /// Corner radii.
    pub radii: [f32; 4],
    /// Corner cuts; a positive cut replaces that corner's radius.
    pub chamfers: [f32; 4],
    /// Radius that rounds the vertices of each cut.
    pub soften: f32,
}

impl CornerShape {
    /// Every corner rounded by `radius`.
    pub const fn rounded(radius: f32) -> Self {
        Self {
            radii: [radius; 4],
            chamfers: [0.0; 4],
            soften: 0.0,
        }
    }

    /// The same shape with `corner` cut by `size`, its vertices rounded by
    /// `soften`.
    pub const fn with_chamfer(mut self, corner: Corner, size: f32, soften: f32) -> Self {
        self.chamfers[corner.index()] = size;
        self.soften = soften;
        self
    }

    /// The shape a node of `size` draws: radii and cuts clamped to half its
    /// shorter side and the softening to half of each cut, as the shader
    /// does. Every derived measurement starts from this.
    pub fn fit(&self, size: Vec2) -> Self {
        let limit = (size.min_element() * 0.5).max(0.0);
        let chamfers = self.chamfers.map(|cut| cut.clamp(0.0, limit));
        let largest_cut = chamfers.into_iter().fold(0.0, f32::max);
        Self {
            radii: self.radii.map(|radius| radius.clamp(0.0, limit)),
            chamfers,
            soften: self.soften.clamp(0.0, largest_cut * 0.5),
        }
    }

    /// Signed distance from the outline of a node of `size`; negative inside.
    /// `point` is relative to the node's upper-left corner.
    pub fn distance(&self, size: Vec2, point: Vec2) -> f32 {
        let fitted = self.fit(size);
        let half = size * 0.5;
        let centered = point - half;
        let corner = corner_at(centered);
        let radius = fitted.radii[corner];
        let chamfer = fitted.chamfers[corner];
        let local = centered.abs();
        if chamfer <= 0.0 {
            return rounded_corner_distance(local, half, radius);
        }
        let soften = fitted.soften.min(chamfer * 0.5);
        let cut = (chamfer - soften * (2.0 - std::f32::consts::SQRT_2)).max(0.0);
        chamfered_corner_distance(local, half - soften, cut) - soften
    }

    /// End points of the 45° cut at `corner` of a node of `size`, in the
    /// order the shader's glow runs along it, or `None` when the corner is
    /// not cut. CPU twin of `chamfer_segment` in `hud_common.wgsl`, fed with
    /// the fitted cut.
    pub fn chamfer_line(&self, size: Vec2, corner: Corner) -> Option<(Vec2, Vec2)> {
        let cut = self.fit(size).chamfers[corner.index()];
        if cut <= 0.0 {
            return None;
        }
        Some(match corner {
            Corner::TopLeft => (Vec2::new(0.0, cut), Vec2::new(cut, 0.0)),
            Corner::TopRight => (Vec2::new(size.x - cut, 0.0), Vec2::new(size.x, cut)),
            Corner::BottomRight => (
                Vec2::new(size.x, size.y - cut),
                Vec2::new(size.x - cut, size.y),
            ),
            Corner::BottomLeft => (Vec2::new(cut, size.y), Vec2::new(0.0, size.y - cut)),
        })
    }

    /// Smallest rounded box holding the shape: each cut corner becomes a
    /// radius as long as the cut, which lies entirely outside the cut line.
    /// Give it to the node so Bevy's shadows, outlines and hit tests cover
    /// the visible surface; shape-aware hit tests then trim the corners.
    pub fn border_radius(&self) -> BorderRadius {
        let corner = |index: usize| {
            let cut = self.chamfers[index];
            Val::Px(if cut > 0.0 { cut } else { self.radii[index] })
        };
        BorderRadius {
            top_left: corner(Corner::TopLeft.index()),
            top_right: corner(Corner::TopRight.index()),
            bottom_right: corner(Corner::BottomRight.index()),
            bottom_left: corner(Corner::BottomLeft.index()),
        }
    }

    /// Whether `point`, relative to the upper-left corner of a node of
    /// `size`, falls on the surface.
    pub fn contains(&self, size: Vec2, point: Vec2) -> bool {
        self.distance(size, point) <= 0.0
    }

    /// Per-corner arrays packed for a shader uniform.
    pub(crate) fn radii_vec(&self) -> Vec4 {
        self.radii.into()
    }

    /// Per-corner cuts packed for a shader uniform.
    pub(crate) fn chamfers_vec(&self) -> Vec4 {
        self.chamfers.into()
    }
}

/// Corner index of the quadrant holding `centered` (y grows downward).
fn corner_at(centered: Vec2) -> usize {
    match (centered.x >= 0.0, centered.y >= 0.0) {
        (false, false) => Corner::TopLeft.index(),
        (true, false) => Corner::TopRight.index(),
        (true, true) => Corner::BottomRight.index(),
        (false, true) => Corner::BottomLeft.index(),
    }
}

/// Exact rounded-box distance for a point folded into the positive quadrant.
fn rounded_corner_distance(local: Vec2, half: Vec2, radius: f32) -> f32 {
    let q = local - half + Vec2::splat(radius);
    q.max(Vec2::ZERO).length() + q.x.max(q.y).min(0.0) - radius
}

/// Exact distance to a box quadrant whose corner is cut by `cut` at 45°.
fn chamfered_corner_distance(local: Vec2, half: Vec2, cut: f32) -> f32 {
    let top = Vec2::new(half.x - cut, half.y);
    let side = Vec2::new(half.x, half.y - cut);
    let distance = segment_distance(local, Vec2::new(0.0, half.y), top)
        .min(segment_distance(local, top, side))
        .min(segment_distance(local, side, Vec2::new(half.x, 0.0)));
    let inside =
        local.x <= half.x && local.y <= half.y && local.x + local.y <= half.x + half.y - cut;
    if inside {
        -distance
    } else {
        distance
    }
}

fn segment_distance(point: Vec2, start: Vec2, end: Vec2) -> f32 {
    let along = end - start;
    let length_squared = along.length_squared();
    if length_squared <= f32::EPSILON {
        return point.distance(start);
    }
    let t = ((point - start).dot(along) / length_squared).clamp(0.0, 1.0);
    point.distance(start + along * t)
}

#[cfg(test)]
mod tests {
    use super::*;

    const SIZE: Vec2 = Vec2::new(300.0, 120.0);

    fn panel() -> CornerShape {
        CornerShape::rounded(26.0).with_chamfer(Corner::TopRight, 22.0, 0.0)
    }

    #[test]
    fn clicks_inside_a_cut_corner_miss() {
        // 8 px in from the upper-right corner: inside a 26 px rounded corner,
        // but outside a 22 px cut.
        let point = Vec2::new(SIZE.x - 8.0, 8.0);
        assert!(!panel().contains(SIZE, point));
        assert!(CornerShape::rounded(26.0).contains(SIZE, point));
        // Just inside the cut line.
        assert!(panel().contains(SIZE, Vec2::new(SIZE.x - 12.0, 12.0)));
    }

    #[test]
    fn rounded_corners_miss_their_cut_off_area() {
        assert!(!panel().contains(SIZE, Vec2::new(2.0, 2.0)));
        assert!(!panel().contains(SIZE, Vec2::new(2.0, SIZE.y - 2.0)));
        assert!(panel().contains(SIZE, Vec2::new(26.0, 2.0)));
    }

    #[test]
    fn distance_is_signed_and_exact_on_edges() {
        let shape = panel();
        assert!((shape.distance(SIZE, SIZE * 0.5) + 60.0).abs() < 1e-4);
        assert!(shape.distance(SIZE, Vec2::new(150.0, 0.0)).abs() < 1e-4);
        assert!((shape.distance(SIZE, Vec2::new(150.0, -5.0)) - 5.0).abs() < 1e-4);
        // On the cut line, halfway along it.
        let on_cut = Vec2::new(SIZE.x - 11.0, 11.0);
        assert!(shape.distance(SIZE, on_cut).abs() < 1e-4);
        // Outward along the cut's normal.
        let outward = on_cut + Vec2::new(3.0, -3.0);
        assert!((shape.distance(SIZE, outward) - 3.0 * std::f32::consts::SQRT_2).abs() < 1e-3);
    }

    #[test]
    fn continuous_across_quadrants() {
        let shape = panel();
        for y in [0.0, 30.0, 60.0, 119.0] {
            let left = shape.distance(SIZE, Vec2::new(149.999, y));
            let right = shape.distance(SIZE, Vec2::new(150.001, y));
            assert!((left - right).abs() < 1e-2, "y {y}: {left} vs {right}");
        }
    }

    #[test]
    fn soften_rounds_the_cut_vertices_only() {
        let sharp = panel();
        let soft = CornerShape::rounded(26.0).with_chamfer(Corner::TopRight, 22.0, 4.0);
        let vertex = Vec2::new(SIZE.x - 22.0, 0.0);
        assert!(sharp.distance(SIZE, vertex).abs() < 1e-4);
        // A 135° vertex rounded by s sits s (sec 22.5° - 1) inside the
        // sharp one: 0.33 px for s = 4.
        let inset = 4.0 * ((std::f32::consts::PI / 8.0).cos().recip() - 1.0);
        assert!((soft.distance(SIZE, vertex) - inset).abs() < 1e-3);
        // The middle of the cut and the straight edges stay put.
        let on_cut = Vec2::new(SIZE.x - 11.0, 11.0);
        assert!(soft.distance(SIZE, on_cut).abs() < 1e-3);
        assert!(soft.distance(SIZE, Vec2::new(150.0, 0.0)).abs() < 1e-4);
    }

    #[test]
    fn compact_panels_glow_along_the_clamped_cut() {
        // A 22 px cut on a 30 px tall panel clamps to 15 px. The glow line's
        // ends and middle must sit on the outline, not inside the face.
        let size = Vec2::new(220.0, 30.0);
        let shape = CornerShape::rounded(26.0).with_chamfer(Corner::TopRight, 22.0, 2.5);
        let fitted = shape.fit(size);
        assert_eq!(fitted.chamfers[Corner::TopRight.index()], 15.0);
        assert_eq!(fitted.radii[Corner::TopLeft.index()], 15.0);
        let (start, end) = shape
            .chamfer_line(size, Corner::TopRight)
            .expect("cut corner");
        assert_eq!(start, Vec2::new(205.0, 0.0));
        assert_eq!(end, Vec2::new(220.0, 15.0));
        let middle = (start + end) * 0.5;
        assert!(shape.distance(size, middle).abs() < 1e-3);
        assert!(shape.chamfer_line(size, Corner::TopLeft).is_none());
        // Fitting is idempotent, so a fitted uniform draws the same outline.
        assert_eq!(fitted.fit(size), fitted);
        for point in [middle, Vec2::new(210.0, 4.0), Vec2::new(110.0, 15.0)] {
            assert_eq!(shape.distance(size, point), fitted.distance(size, point));
        }
    }

    #[test]
    fn border_radius_holds_the_whole_surface() {
        let shape = CornerShape::rounded(26.0).with_chamfer(Corner::TopRight, 22.0, 2.5);
        let radius = shape.border_radius();
        assert_eq!(radius.top_right, Val::Px(22.0));
        assert_eq!(radius.top_left, Val::Px(26.0));
        let px = |value: Val| match value {
            Val::Px(px) => px,
            _ => f32::NAN,
        };
        let bevy_box = CornerShape {
            radii: [
                px(radius.top_left),
                px(radius.top_right),
                px(radius.bottom_right),
                px(radius.bottom_left),
            ],
            ..CornerShape::default()
        };
        // Every visible point is inside the rounded box Bevy hit-tests and
        // shadows with, so trimming Bevy's hits never loses surface.
        for x in 0..=60 {
            for y in 0..=24 {
                let point = Vec2::new(x as f32 * 5.0, y as f32 * 5.0);
                if shape.contains(SIZE, point) {
                    assert!(bevy_box.contains(SIZE, point), "{point}");
                }
            }
        }
        // And the cut corner itself is trimmed: Bevy's box holds it, the
        // surface does not.
        let corner = Vec2::new(SIZE.x - 8.0, 8.0);
        assert!(bevy_box.contains(SIZE, corner) && !shape.contains(SIZE, corner));
    }

    #[test]
    fn oversized_corners_clamp_to_the_node() {
        let pill = CornerShape::rounded(999.0);
        let size = Vec2::new(100.0, 20.0);
        assert!(pill.contains(size, Vec2::new(10.0, 10.0)));
        assert!(!pill.contains(size, Vec2::new(1.0, 1.0)));
        let cut = CornerShape::rounded(0.0).with_chamfer(Corner::BottomLeft, 500.0, 0.0);
        assert!(cut.distance(size, size * 0.5).is_finite());
    }
}
