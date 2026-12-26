//! A grab measures every sample in the original plane. Configure replies may
//! arrive late or at a character-cell boundary, so they never reset the grab.
use super::*;
use bevy::window::SystemCursorIcon;

const CONFIGURE_INTERVAL: std::time::Duration = std::time::Duration::from_millis(34);

/// World Y points up. Positive X and Y meet at the north-east corner.
pub(super) fn cursor(edge: IVec2) -> SystemCursorIcon {
    match (edge.x, edge.y) {
        (0, 0) => SystemCursorIcon::Default,
        (0, _) => SystemCursorIcon::NsResize,
        (_, 0) => SystemCursorIcon::EwResize,
        (x, y) if x == y => SystemCursorIcon::NeswResize,
        _ => SystemCursorIcon::NwseResize,
    }
}

#[derive(Message, Clone, Copy)]
pub(crate) struct FrameResize {
    pub(crate) root: Entity,
    pub(crate) edge: IVec2,
    pub(crate) size: UVec2,
    pub(crate) dragging: bool,
}

pub(super) struct ResizeDrag {
    edge: IVec2,
    origin: Vec3,
    inverse: Mat3,
    size: UVec2,
    sent: Option<(UVec2, std::time::Duration)>,
}

impl ResizeDrag {
    pub(super) fn begin(
        frame: &FramedSurfaceGeometry,
        pose: &Transform,
        edge: IVec2,
        point: Vec3,
    ) -> Self {
        Self {
            edge,
            origin: point,
            inverse: Mat3::from_diagonal(pose.scale.recip() / frame.pixel_world_size)
                * Mat3::from_quat(pose.rotation.inverse()),
            size: frame.pixels,
            sent: None,
        }
    }

    pub(super) fn sample(
        &mut self,
        point: Vec3,
        limits: ResizeLimits,
        now: std::time::Duration,
        dragging: bool,
    ) -> Option<UVec2> {
        let delta = (self.inverse * (point - self.origin)).truncate() * self.edge.as_vec2();
        let requested = (self.size.as_vec2() + delta).round().as_uvec2();
        let size = UVec2::from_array(limits.clamp(requested.to_array()));
        if self.sent.is_none() && size == self.size {
            return None;
        }
        if dragging
            && self.sent.is_some_and(|(last, at)| {
                last == size || now.saturating_sub(at) < CONFIGURE_INTERVAL
            })
        {
            return None;
        }
        self.sent = Some((size, now));
        Some(size)
    }
}

impl FramedSurfaceGeometry {
    /// The origin follows the key below the content. Move it by the exact
    /// change in the opposite side's offset, including any client rounding.
    pub(crate) fn resized_pose(&self, next: &Self, edge: IVec2, mut pose: Transform) -> Transform {
        let fixed = |g: &Self| g.content_center() - g.content * edge.as_vec2() * 0.5;
        pose.translation = pose.transform_point((fixed(self) - fixed(next)).extend(0.0));
        pose
    }

    /// Strips outside the client. Corners come first, so the resolver can
    /// give them priority without taking pixels away from the application.
    pub(super) fn edges(&self, limits: ResizeLimits) -> impl Iterator<Item = (IVec2, Rect)> {
        let min = UVec2::from_array(limits.min);
        let max = UVec2::from_array(limits.max);
        let band = 9.0 * FRAME_PIXEL;
        let center = self.content_center();
        let size = self.content;
        [
            IVec2::new(-1, -1),
            IVec2::new(1, -1),
            IVec2::new(-1, 1),
            IVec2::new(1, 1),
            IVec2::X,
            IVec2::NEG_X,
            IVec2::Y,
            IVec2::NEG_Y,
        ]
        .into_iter()
        .filter_map(move |edge| {
            if (edge.x != 0 && min.x == max.x) || (edge.y != 0 && min.y == max.y) {
                return None;
            }
            let offset = edge.as_vec2() * (size + band) * 0.5;
            let span = Vec2::new(
                if edge.x == 0 { size.x } else { band },
                if edge.y == 0 { size.y } else { band },
            );
            Some((edge, Rect::from_center_size(center + offset, span)))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn opposite_edges_show_the_same_cursor() {
        for (edge, expected) in [
            (IVec2::X, SystemCursorIcon::EwResize),
            (IVec2::Y, SystemCursorIcon::NsResize),
            (IVec2::ONE, SystemCursorIcon::NeswResize),
            (IVec2::new(-1, 1), SystemCursorIcon::NwseResize),
        ] {
            assert_eq!(cursor(edge), expected);
            assert_eq!(cursor(-edge), expected);
        }
    }

    #[test]
    fn every_edge_keeps_its_opposite_fixed_through_rounded_replies() {
        let original = FramedSurfaceGeometry::from_pixel_size(UVec2::new(600, 400), 0.01);
        let pose = Transform::from_xyz(5.0, -1.0, 12.0).with_rotation(Quat::from_euler(
            EulerRot::XYZ,
            0.7,
            -0.4,
            0.3,
        ));
        let limits = ResizeLimits::default();
        assert_eq!(original.edges(limits).count(), 8);
        for (edge, rect) in original.edges(limits) {
            let anchor = |g: &FramedSurfaceGeometry| {
                (g.content_center() - g.content * edge.as_vec2() * 0.5).extend(0.0)
            };
            let start = pose.transform_point(rect.center().extend(0.0));
            let mut drag = ResizeDrag::begin(&original, &pose, edge, start);
            let to = start + pose.rotation * (edge.as_vec2() * 1.03).extend(0.);
            let requested = drag.sample(to, limits, Duration::ZERO, true).unwrap();
            assert_eq!(requested, original.pixels + edge.abs().as_uvec2() * 103);
            let rounded = FramedSurfaceGeometry::from_pixel_size(requested / 8 * 8, 0.01);
            let after = original.resized_pose(&rounded, edge, pose);
            assert_eq!(pose.rotation, after.rotation);
            assert!(
                pose.transform_point(anchor(&original))
                    .distance(after.transform_point(anchor(&rounded)))
                    < 1e-4
            );
        }
    }

    #[test]
    fn coalesce_drag_samples_but_always_send_the_final_size() {
        let original = FramedSurfaceGeometry::from_pixel_size(UVec2::new(600, 400), 1.0);
        let limits = ResizeLimits {
            min: [320, 400],
            max: [900, 400],
        };
        assert_eq!(original.edges(limits).count(), 2);
        let mut drag = ResizeDrag::begin(&original, &Transform::IDENTITY, IVec2::X, Vec3::ZERO);
        let sample = |x: f32| Vec3::new(x, 300.0, 0.0);
        assert_eq!(
            drag.sample(sample(-800.), limits, Duration::ZERO, true),
            Some(UVec2::new(320, 400))
        );
        assert_eq!(
            drag.sample(sample(-10.), limits, Duration::from_millis(1), true),
            None
        );
        assert_eq!(
            drag.sample(sample(400.), limits, CONFIGURE_INTERVAL, true),
            Some(UVec2::new(900, 400))
        );
        assert_eq!(
            drag.sample(sample(400.), limits, CONFIGURE_INTERVAL * 2, true),
            None
        );
        assert_eq!(
            drag.sample(sample(400.), limits, CONFIGURE_INTERVAL * 2, false),
            Some(UVec2::new(900, 400))
        );
    }
}
