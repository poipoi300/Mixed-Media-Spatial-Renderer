//! Silhouette of chamfered, rounded HUD surfaces.
//!
//! [`CornerShape::distance`] is the CPU twin of `corner_shape_distance` in
//! `shaders/hud_common.wgsl`: the shader draws with it and hit tests use it,
//! so a click inside a cut corner misses the surface it can see is not there.
//! Keep the two in step.

use bevy::math::Vec2;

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

    /// Signed distance from the outline of a node of `size`; negative inside.
    /// `point` is relative to the node's upper-left corner.
    pub fn distance(&self, size: Vec2, point: Vec2) -> f32 {
        let half = size * 0.5;
        let centered = point - half;
        let corner = corner_at(centered);
        let limit = half.min_element().max(0.0);
        let radius = self.radii[corner].clamp(0.0, limit);
        let chamfer = self.chamfers[corner].clamp(0.0, limit);
        let local = centered.abs();
        if chamfer <= 0.0 {
            return rounded_corner_distance(local, half, radius);
        }
        let soften = self.soften.clamp(0.0, chamfer * 0.5);
        let cut = (chamfer - soften * (2.0 - std::f32::consts::SQRT_2)).max(0.0);
        chamfered_corner_distance(local, half - soften, cut) - soften
    }

    /// Whether `point`, relative to the upper-left corner of a node of
    /// `size`, falls on the surface.
    pub fn contains(&self, size: Vec2, point: Vec2) -> bool {
        self.distance(size, point) <= 0.0
    }

    /// Per-corner arrays packed for a shader uniform.
    pub(crate) fn radii_vec(&self) -> bevy::math::Vec4 {
        self.radii.into()
    }

    /// Per-corner cuts packed for a shader uniform.
    pub(crate) fn chamfers_vec(&self) -> bevy::math::Vec4 {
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
    fn oversized_corners_clamp_to_the_node() {
        let pill = CornerShape::rounded(999.0);
        let size = Vec2::new(100.0, 20.0);
        assert!(pill.contains(size, Vec2::new(10.0, 10.0)));
        assert!(!pill.contains(size, Vec2::new(1.0, 1.0)));
        let cut = CornerShape::rounded(0.0).with_chamfer(Corner::BottomLeft, 500.0, 0.0);
        assert!(cut.distance(size, size * 0.5).is_finite());
    }
}
