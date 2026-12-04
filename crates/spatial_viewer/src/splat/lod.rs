//! Choosing how many gaussians a billboard is worth this frame.
//!
//! A gaussian encoding gives level of detail almost for free: splatting the
//! first K records of a file is a valid, cheaper render of the same image --
//! provided the file is ordered so that every prefix covers the whole frame.
//!
//! That ordering is [`spatial_splat::sort_by_contribution`], applied once by
//! the encoder and relied on here. It lives in the shared crate rather than in
//! this module precisely so the two cannot disagree: an ordering the renderer
//! assumed but the encoder never wrote would show up as holes in distant
//! billboards, not as a build error.
//!
//! What is left here is the budget: how long a prefix a billboard's size on
//! screen justifies.

use bevy::math::{Mat4, Vec3, Vec4};

/// How many gaussians to splat for a billboard covering `screen_pixels`.
///
/// The budget is proportional to the pixels the billboard actually occupies:
/// a gaussian that lands on a fraction of a pixel cannot improve the image, so
/// spending one there is pure cost.
///
/// `gaussians_per_pixel` is set by the caller (see
/// [`SplatSettings::gaussians_per_pixel`]) because it trades frame rate
/// against TEMPORAL STABILITY, and where that line falls is a judgement.
///
/// It was long fixed at 3.0, chosen from a COVERAGE argument -- enough
/// 3-sigma footprints to blanket the billboard -- and coverage it does
/// deliver. But coverage is not what binds at distance. A fitted gaussian at
/// 35 units has sigma ~0.21 screen pixels, so the shader's low-pass term
/// (`cov2d += 0.3 * ss^2`) dominates it: inflated 2.8x, emitting ~2 points
/// into a sub-pixel blob. Whether either lands in a given pixel is close to a
/// coin flip, re-flipped every frame by the stochastic sampler. Where two
/// billboards overlap, the pixel alternates between IMAGES -- the see-through
/// fizzle reported past 30 units.
///
/// Averaging more gaussians per pixel is what suppresses it. Measured on the
/// scene probe (150 billboards at 35 units, real fitted gaussians, a still
/// camera) by counting how often a pixel changes which billboard it resolves
/// to between frames, alongside the cost on the 270-image catalog:
///
///   per pixel   surface flips   temporal s.d.   catalog fps
///           1           7.33%          0.0275             -
///           3           2.93%          0.0111            76
///           6           0.87%          0.0034            63
///           8           0.43%          0.0017            58
///          12           0.25%          0.0010            56
///          48           0.24%          0.0010             -
///
/// It saturates at 12. The default sits at 8, which removes 85% of the
/// flipping for 18 fps; the knob exists because that trade is the user's.
pub fn prefix_for_screen_area(available: u32, screen_pixels: f32, gaussians_per_pixel: f32) -> u32 {
    /// Floor for anything still on screen. Below roughly this many, a
    /// billboard stops reading as a picture and starts reading as noise, and
    /// the saving over just drawing it is not worth that.
    const MIN_VISIBLE_GAUSSIANS: u32 = 64;

    if available == 0 || !screen_pixels.is_finite() || screen_pixels <= 0.0 {
        return 0;
    }
    let budget = (screen_pixels * gaussians_per_pixel).min(available as f32) as u32;
    budget.clamp(MIN_VISIBLE_GAUSSIANS.min(available), available)
}

/// Is a billboard's bounding sphere at least partly inside the frustum?
///
/// The reference culls before generating any points -- frustum, a BVH over
/// gaussian blocks, and a depth mip chain -- and that is a large part of why
/// it renders hundreds of millions of gaussians interactively. This renderer
/// had none of it: an off-screen billboard still ran a full preprocess
/// dispatch and was discarded one gaussian at a time, each paying a binary
/// search over the instance list and a full projection first.
///
/// Testing the whole billboard once is the cheapest version of that. A sphere
/// rather than the quad's corners because a billboard rotates to face the
/// camera every frame, so its corners move but its bound does not.
///
/// `clip_from_world` is the view-projection; `radius` is in world units. The
/// test is conservative: a billboard that straddles a plane is kept, and the
/// per-gaussian checks in the shader still reject what actually falls outside.
/// Being wrong in the other direction would pop images out of view at the
/// screen edge, which is far worse than preprocessing a few extra.
pub fn is_billboard_visible(clip_from_world: &Mat4, center: Vec3, radius: f32) -> bool {
    // A point is inside when -w <= x,y,z <= w. For a sphere, allow the radius
    // scaled into clip space -- the row extraction below gives each plane's
    // gradient, whose length converts world units to the same clip units.
    let rows = clip_from_world.to_cols_array_2d();
    // Row i of a column-major matrix is element i of each column.
    let row = |i: usize| Vec4::new(rows[0][i], rows[1][i], rows[2][i], rows[3][i]);
    let row_w = row(3);
    let row_x = row(0);
    let row_y = row(1);

    // The four side planes as w +/- x and w +/- y, normalized by the gradient
    // length so `radius` can be compared in world units.
    let planes = [
        row_w + row_x,
        row_w - row_x,
        row_w + row_y,
        row_w - row_y,
        // Near plane: w > 0 under this projection.
        row_w,
    ];
    for plane in planes {
        let normal = plane.truncate();
        let length = normal.length();
        if length <= f32::EPSILON {
            // A degenerate plane constrains nothing; skip rather than divide.
            continue;
        }
        let distance = (normal.dot(center) + plane.w) / length;
        if distance < -radius {
            return false;
        }
    }
    true
}

/// A billboard's axis-aligned screen rectangle, in normalized device
/// coordinates, with the range of view depths its corners span.
///
/// This is how the LOD budget learns a billboard's TRUE on-screen size. The
/// budget used to come from `extent.max_element()` squared, which uses the
/// longer side for both dimensions and ignores foreshortening entirely: a
/// 1344x2048 image was over-budgeted 1.5x face-on and up to 17x when seen 85
/// degrees edge-on under axis-locked facing.
///
/// An occlusion-culling pass also consumed this and has been removed; see the
/// note in `update_splat_placements` for why.
#[derive(Clone, Copy, Debug)]
pub struct ScreenRect {
    pub min: bevy::math::Vec2,
    pub max: bevy::math::Vec2,
}

/// Projects a billboard to its screen rectangle, using the quad's OWN axes.
///
/// `transform` is the billboard's object-to-world matrix -- the same one the
/// shader splats against -- so this works for every facing mode. An earlier
/// version swept the corners along the CAMERA's right and up instead, which is
/// correct only when the billboard faces the camera. Under axis-locked facing
/// the quad rotates about a fixed axis and its up IS that axis, so the two
/// disagree by up to 90 degrees; the rectangle came out far too large and
/// swallowed billboards that were plainly visible.
///
/// Returns `None` when the billboard is at or behind the eye, where the
/// perspective divide is meaningless.
pub fn screen_rect(
    clip_from_world: &Mat4,
    view_from_world: &Mat4,
    transform: &Mat4,
    center: Vec3,
    half_extent: bevy::math::Vec2,
) -> Option<ScreenRect> {
    let center_depth = -(*view_from_world * center.extend(1.0)).z;
    // `is_sign_positive` would accept NaN's sign bit and a zero depth, both of
    // which make the divide below meaningless; an explicit finite-and-positive
    // test rejects them.
    if !center_depth.is_finite() || center_depth <= 0.0 {
        return None;
    }
    // The quad's own axes, read out of its transform. Projecting all four
    // corners rather than scaling the centre keeps this exact under
    // perspective, and taking the axes from the transform keeps it correct for
    // every facing mode rather than only the camera-facing one.
    let right = transform.x_axis.truncate() * half_extent.x;
    let up = transform.y_axis.truncate() * half_extent.y;
    let mut min = bevy::math::Vec2::splat(f32::INFINITY);
    let mut max = bevy::math::Vec2::splat(f32::NEG_INFINITY);
    for (sx, sy) in [(-1.0, -1.0), (1.0, -1.0), (-1.0, 1.0), (1.0, 1.0)] {
        let corner = center + right * sx + up * sy;
        let clip = *clip_from_world * corner.extend(1.0);
        if clip.w <= 0.0 {
            // A corner behind the eye makes the rectangle meaningless, so the
            // caller falls back to the distance-based area estimate.
            return None;
        }
        let ndc = bevy::math::Vec2::new(clip.x / clip.w, clip.y / clip.w);
        min = min.min(ndc);
        max = max.max(ndc);
    }
    Some(ScreenRect { min, max })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A camera at the origin looking down -Z, as Bevy's convention has it.
    ///
    /// Built from a real `Mat4::perspective_rh` rather than by hand so the
    /// test cannot agree with a wrong convention that the renderer also uses.
    fn clip_from_world() -> Mat4 {
        let projection = Mat4::perspective_rh(std::f32::consts::FRAC_PI_4, 16.0 / 9.0, 0.1, 1000.0);
        let view = Mat4::look_at_rh(Vec3::ZERO, Vec3::NEG_Z, Vec3::Y);
        projection * view
    }

    #[test]
    fn the_screen_rect_shrinks_with_distance() {
        let clip = clip_from_world();
        let view = Mat4::look_at_rh(Vec3::ZERO, Vec3::NEG_Z, Vec3::Y);
        let half = bevy::math::Vec2::splat(1.0);
        let at = |z: f32| {
            let center = Vec3::new(0.0, 0.0, z);
            screen_rect(&clip, &view, &Mat4::from_translation(center), center, half)
        };
        let near = at(-5.0).expect("in front of the camera");
        let far = at(-50.0).expect("in front of the camera");
        assert!(
            (near.max.x - near.min.x) > (far.max.x - far.min.x) * 5.0,
            "10x the distance should be roughly 10x smaller on screen"
        );
        assert!(
            at(5.0).is_none(),
            "a billboard behind the eye has no meaningful rectangle"
        );
    }

    #[test]
    fn the_screen_rect_follows_the_billboards_own_axes() {
        // The bug behind "with facing axis z a ton of billboards vanished":
        // the rectangle used to be swept along the CAMERA's right/up, which is
        // correct only for camera-facing quads. A quad rotated 90 degrees in
        // its own plane must still produce a rectangle matching ITS axes.
        let clip = clip_from_world();
        let view = Mat4::look_at_rh(Vec3::ZERO, Vec3::NEG_Z, Vec3::Y);
        let center = Vec3::new(0.0, 0.0, -20.0);
        let half = bevy::math::Vec2::new(2.0, 0.5);

        let upright = Mat4::from_translation(center);
        let rolled = Mat4::from_rotation_translation(
            bevy::math::Quat::from_rotation_z(std::f32::consts::FRAC_PI_2),
            center,
        );

        let a = screen_rect(&clip, &view, &upright, center, half).expect("in front");
        let b = screen_rect(&clip, &view, &rolled, center, half).expect("in front");

        let wide = a.max.x - a.min.x;
        let tall = a.max.y - a.min.y;
        assert!(wide > tall, "a 2.0 x 0.5 quad is wider than it is tall");
        // Rolling it a quarter turn must SWAP the extents. Sweeping along the
        // camera's axes would return the same rectangle both times.
        assert!(
            (b.max.y - b.min.y) > (b.max.x - b.min.x),
            "a rolled quad must be taller than it is wide, got {:?}",
            b
        );
    }

    #[test]
    fn a_billboard_ahead_of_the_camera_is_visible() {
        let clip = clip_from_world();
        assert!(is_billboard_visible(&clip, Vec3::new(0.0, 0.0, -10.0), 1.0));
    }

    #[test]
    fn a_billboard_behind_the_camera_is_culled() {
        // The case that costs the most to get wrong: a perspective divide by a
        // negative w mirrors the point through the origin, so a naive NDC test
        // reports something directly behind the camera as centred on screen.
        let clip = clip_from_world();
        assert!(!is_billboard_visible(&clip, Vec3::new(0.0, 0.0, 10.0), 1.0));
    }

    #[test]
    fn a_billboard_far_off_to_the_side_is_culled() {
        let clip = clip_from_world();
        assert!(!is_billboard_visible(
            &clip,
            Vec3::new(500.0, 0.0, -10.0),
            1.0
        ));
        assert!(!is_billboard_visible(
            &clip,
            Vec3::new(0.0, 500.0, -10.0),
            1.0
        ));
    }

    #[test]
    fn a_billboard_straddling_the_edge_is_kept() {
        // Conservative on purpose. Culling something partly on screen pops an
        // image out of view at the frame edge, which is far worse than
        // preprocessing a few gaussians that turn out to be outside -- the
        // shader rejects those anyway.
        let clip = clip_from_world();
        let distance = 10.0f32;
        // Half-width of the frustum at this distance, so the centre sits
        // exactly on the right-hand plane.
        let half_width = distance * (std::f32::consts::FRAC_PI_4 * 0.5).tan() * (16.0 / 9.0);
        assert!(
            is_billboard_visible(&clip, Vec3::new(half_width, 0.0, -distance), 2.0),
            "a billboard centred on the edge plane is half on screen"
        );
    }

    #[test]
    fn the_radius_is_respected_rather_than_just_the_centre() {
        // A large billboard whose CENTRE is outside still covers the screen.
        // Testing the centre alone would cull exactly the images that fill the
        // view -- the most visible possible failure.
        let clip = clip_from_world();
        let distance = 10.0f32;
        let half_width = distance * (std::f32::consts::FRAC_PI_4 * 0.5).tan() * (16.0 / 9.0);
        let outside = Vec3::new(half_width * 2.0, 0.0, -distance);
        assert!(
            !is_billboard_visible(&clip, outside, 0.1),
            "a small billboard out there really is off screen"
        );
        assert!(
            is_billboard_visible(&clip, outside, half_width * 2.0),
            "a large one at the same centre still reaches into view"
        );
    }

    #[test]
    fn distant_billboards_get_fewer_gaussians_than_near_ones() {
        // A file large enough that neither case is clamped by it, or this
        // would compare two saturated budgets and pass for the wrong reason.
        let available = 10_000_000;
        let near = prefix_for_screen_area(available, 400.0 * 400.0, 8.0);
        let far = prefix_for_screen_area(available, 20.0 * 20.0, 8.0);

        // The budget is proportional to AREA, so a 20x linear shrink is a
        // 400x cost reduction whatever the per-pixel constant happens to be.
        // Asserting the ratio rather than a magnitude keeps this meaningful
        // when that constant is retuned -- it was raised from 3 to 12 to stop
        // distant billboards fizzling, which broke the old fixed bound.
        let ratio = near as f64 / far as f64;
        assert!(
            (ratio - 400.0).abs() < 1.0,
            "cost must track screen AREA: 400x expected, got {ratio:.1}x \
             ({near} vs {far})"
        );
        assert!(far >= 64, "but must stay above the noise floor, got {far}");
    }

    #[test]
    fn the_whole_file_is_used_once_the_budget_exceeds_it() {
        // The prefix can never run past what the file holds, however large the
        // billboard is on screen.
        let available = 20_000;
        assert_eq!(
            prefix_for_screen_area(available, 400.0 * 400.0, 8.0),
            available,
            "a large billboard should use the whole file"
        );
    }

    #[test]
    fn a_degenerate_screen_area_costs_nothing() {
        assert_eq!(prefix_for_screen_area(1_000, 0.0, 8.0), 0);
        assert_eq!(prefix_for_screen_area(1_000, -5.0, 8.0), 0);
        assert_eq!(prefix_for_screen_area(1_000, f32::NAN, 8.0), 0);
        assert_eq!(prefix_for_screen_area(0, 100.0, 8.0), 0);
    }

    #[test]
    fn the_prefix_never_exceeds_what_the_file_holds() {
        // A small image must not be asked for gaussians it does not have --
        // that would dispatch past its span and splat a neighbour's data.
        assert_eq!(prefix_for_screen_area(30, 1_000_000.0, 8.0), 30);
        assert_eq!(prefix_for_screen_area(10, 0.5, 8.0), 10);
    }
}
