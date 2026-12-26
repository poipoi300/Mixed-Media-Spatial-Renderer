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
    pub(crate) before: (UVec2, Transform),
    pub(crate) root: Entity,
    pub(crate) edge: IVec2,
    pub(crate) size: UVec2,
    pub(crate) dragging: bool,
}

pub(super) struct ResizeDrag {
    edge: IVec2,
    origin: Vec3,
    pose: Transform,
    inverse: Mat3,
    size: UVec2,
    sent: Option<(UVec2, std::time::Duration)>,
}

/// The resolver holds the initial hit and follows the plane across other
/// surfaces. A modal or a disappearing target can end that hold early.
pub(super) fn route_input(
    pointer: Res<ScenePointer>,
    look: Option<Res<crate::scene_pointer::RightDragCursorState>>,
    mut ui_cursor: Option<ResMut<spatial_viewer_ui::UiCursor>>,
    clock: Option<Res<Time<Real>>>,
    mut frames: Query<(Entity, &mut WindowFrame, &Transform)>,
    mut held: Local<Option<(Entity, ResizeDrag)>>,
    mut requests: MessageWriter<FrameResize>,
) {
    let looking = look.is_some_and(|state| state.look_dragging());
    for (root, mut frame, pose) in &mut frames {
        let region = pointer.on(root).map(|hit| hit.region);
        let edge = match region {
            Some(Region::Edge(edge)) if frame.limits.is_some() => edge,
            _ => IVec2::ZERO,
        };
        if edge != IVec2::ZERO {
            if let Some(hit) = pointer.pressed().and_then(|owner| owner.on(root)) {
                *held = Some((
                    root,
                    ResizeDrag::begin(&frame.geometry, pose, edge, hit.point),
                ));
            }
        }
        // Its looks stay quiet while the view turns past it.
        let hovered = !looking && region == Some(Region::Handle);
        let edge = if looking { IVec2::ZERO } else { edge };
        if (frame.hovered, frame.resize_edge) != (hovered, edge) {
            frame.hovered = hovered;
            frame.resize_edge = edge;
        }
        if let Some(ui) = ui_cursor.as_deref_mut() {
            if hovered {
                ui.request(if pointer.holds() {
                    SystemCursorIcon::Grabbing
                } else {
                    SystemCursorIcon::Grab
                });
            } else if edge != IVec2::ZERO {
                ui.request(cursor(edge));
            }
        }
    }
    let Some((root, drag)) = held.as_mut() else {
        return;
    };
    let Ok((_, frame, _)) = frames.get(*root) else {
        *held = None;
        return;
    };
    let hit = pointer.on(*root);
    let dragging = pointer.holds() && hit.is_some() && frame.limits.is_some();
    let now = clock
        .as_deref()
        .map_or(std::time::Duration::ZERO, Time::elapsed);
    let size = match (hit, frame.limits) {
        (Some(hit), Some(limits)) if pointer.drags() || pointer.ended() => {
            drag.sample(hit.point, limits, now, dragging)
        }
        _ if !dragging => drag.sent.map(|(size, _)| size),
        _ => None,
    };
    if let Some(size) = size {
        requests.write(FrameResize {
            before: (drag.size, drag.pose),
            root: *root,
            edge: drag.edge,
            size,
            dragging,
        });
    }
    if !dragging {
        *held = None;
    }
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
            pose: *pose,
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
    pub(crate) fn opposite(&self, edge: IVec2) -> Vec3 {
        (self.content_center() - self.content * edge.as_vec2() * 0.5).extend(0.)
    }

    /// The origin follows the key below the content. Move it by the exact
    /// change in the opposite side's offset, including any client rounding.
    pub(crate) fn resized_pose(&self, next: &Self, edge: IVec2, mut pose: Transform) -> Transform {
        pose.translation = pose.transform_point(self.opposite(edge) - next.opposite(edge));
        pose
    }

    /// Strips outside the client. Corners come first, so the resolver can
    /// give them priority without taking pixels away from the application.
    pub(crate) fn edges(&self, limits: ResizeLimits) -> impl Iterator<Item = (IVec2, Rect)> {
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
    fn the_resolver_keeps_each_edge_on_its_plane_until_release_outside() {
        use crate::scene_pointer::ScenePointerPlugin;
        use crate::test_fixtures::{
            camera_at, mouse_button, scene_app, set_primary_cursor, spawn_primary_window,
        };
        use bevy::input::mouse::MouseMotion;
        use spatial_viewer_ui::{Action, UiCursor};
        let mut app = scene_app();
        app.add_plugins((ScenePointerPlugin, WindowFramePlugin))
            .init_resource::<UiCursor>()
            .init_resource::<HudTheme>();
        let viewport = UVec2::new(1280, 720);
        let eye = Transform::from_xyz(1., -18., 2.).with_rotation(Quat::from_euler(
            EulerRot::YXZ,
            0.37,
            1.31,
            0.,
        ));
        let view = camera_at(eye)
            .with_perspective(PerspectiveProjection {
                aspect_ratio: 1280. / 720.,
                ..default()
            })
            .with_viewport(viewport)
            .spawn(app.world_mut());
        spawn_primary_window(app.world_mut(), viewport, None);
        let geometry = FramedSurfaceGeometry::from_pixel_size(UVec2::new(720, 420), FRAME_PIXEL);
        let pose = eye * Transform::from_xyz(0., -geometry.bar_drop, -8.);
        let root = app
            .world_mut()
            .spawn((
                pose,
                GlobalTransform::from(pose),
                InheritedVisibility::VISIBLE,
            ))
            .id();
        let limits = ResizeLimits::default();
        WindowFrame::attach(
            &mut app.world_mut().commands(),
            root,
            &Handle::default(),
            geometry,
            Some(limits),
            FrameContent::Client,
        );
        app.world_mut().flush();
        let select = mouse_button(&app, Action::Select);
        let project = |app: &App, at: Vec2| {
            app.world()
                .get::<Camera>(view)
                .unwrap()
                .world_to_viewport(
                    &GlobalTransform::from(eye),
                    pose.transform_point(at.extend(0.)),
                )
                .unwrap()
        };
        let move_to = |app: &mut App, at: Vec2| {
            let screen = project(app, at);
            set_primary_cursor(app.world_mut(), Some(screen));
            app.update();
        };
        let mut events = bevy::ecs::message::MessageCursor::<FrameResize>::default();
        let key = geometry.bar_pose().translation.truncate();
        move_to(&mut app, key);
        assert!(app.world().get::<WindowFrame>(root).unwrap().hovered);
        assert_eq!(
            app.world().resource::<UiCursor>().requested(),
            Some(SystemCursorIcon::Grab)
        );
        for (edge, rect) in geometry.edges(limits) {
            move_to(&mut app, rect.center());
            assert_eq!(
                app.world().get::<WindowFrame>(root).unwrap().resize_edge,
                edge
            );
            assert_eq!(
                app.world().resource::<UiCursor>().requested(),
                Some(cursor(edge))
            );
            app.world_mut()
                .resource_mut::<ButtonInput<MouseButton>>()
                .press(select);
            app.update();
            app.world_mut()
                .resource_mut::<ButtonInput<MouseButton>>()
                .clear();
            app.world_mut()
                .write_message(bevy::window::WindowEvent::from(MouseMotion {
                    delta: Vec2::splat(60.),
                }));
            let offset = edge.as_vec2() * 80. * FRAME_PIXEL;
            move_to(&mut app, rect.center() + offset);
            let sample = events
                .read(app.world().resource::<Messages<FrameResize>>())
                .next()
                .unwrap();
            assert_eq!(sample.root, root);
            assert_eq!(sample.edge, edge);
            assert!(sample.dragging);
            assert_eq!(sample.size, geometry.pixels + edge.abs().as_uvec2() * 80);
            app.world_mut()
                .resource_mut::<ButtonInput<MouseButton>>()
                .release(select);
            move_to(&mut app, rect.center() + offset * 2.);
            let release = events
                .read(app.world().resource::<Messages<FrameResize>>())
                .next()
                .unwrap();
            assert!(!release.dragging);
            assert_eq!(release.size, geometry.pixels + edge.abs().as_uvec2() * 160);
            assert_eq!(*app.world().get::<Transform>(root).unwrap(), pose);
            app.world_mut()
                .resource_mut::<ButtonInput<MouseButton>>()
                .clear();
        }
        app.world_mut().get_mut::<WindowFrame>(root).unwrap().limits = None;
        app.update();
        let surface = app.world().get::<PointerSurface>(root).unwrap();
        for (_, rect) in geometry.edges(limits) {
            assert_eq!(surface.region_at(rect.center()), None, "fixed client");
        }
        assert_eq!(
            surface.region_at(geometry.content_center()),
            Some(Region::Content)
        );
    }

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
