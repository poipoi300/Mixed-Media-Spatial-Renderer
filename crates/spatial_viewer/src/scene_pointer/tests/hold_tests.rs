//! What is held while the viewer's own controls turn and roll the view, and
//! the gestures on a window's frame.

use super::press_tests::{numbers, picture_pose, spawn_picture, view_with_draggers, Live, ASIDE};
use super::*;
use crate::catalog_load::CatalogLoadTask;
use crate::discover_world::{gallery_geometry, DISCOVER_UI_LOGICAL_SIZE};
use crate::hover_growth::HoverGrowth;
use crate::manual_spacing::{handle_selection_and_drag, ImagePointIndex, Placeable};
use crate::test_fixtures::{key, show_view_on};
use crate::window_frame::{
    FrameContent, FrameResize, FramedSurfaceGeometry, WindowFrame, WindowFramePlugin, FRAME_PIXEL,
};
use bevy::ecs::message::MessageCursor;
use bevy::input::mouse::MouseMotion;
use bevy::window::CursorMoved;
use desktop_windows::ResizeLimits;
use spatial_viewer_ui::hud_style::HudTheme;
use spatial_viewer_ui::{
    AxisGizmoState, BillboardFacingAxis, BillboardFacingSettings, CameraMode, Input,
};

/// A view from `pose`, turned and rolled by the viewer's own controls.
fn flown(pose: Transform) -> Live {
    let mut view = view_with_draggers();
    view.app
        .add_plugins((TransformPlugin, WindowFramePlugin))
        .init_resource::<HudTheme>()
        .init_resource::<AxisGizmoState>()
        .insert_resource(CameraMode::FreeLook)
        .add_systems(
            Update,
            crate::fly_camera_controls.before(handle_selection_and_drag),
        );
    let world = view.app.world_mut();
    let mut cameras = world.query_filtered::<&mut Transform, With<FlyCamera>>();
    *cameras.single_mut(world).unwrap() = pose;
    view.frame();
    Live::of(view)
}

fn camera(live: &mut Live) -> (Transform, Camera) {
    let world = live.view.app.world_mut();
    let mut cameras = world.query_filtered::<(&Transform, &Camera), With<FlyCamera>>();
    let (pose, camera) = cameras.single(world).unwrap();
    (*pose, camera.clone())
}

/// Where the view shows `point`.
fn on_screen(live: &mut Live, point: Vec3) -> Vec2 {
    let (pose, camera) = camera(live);
    camera.world_to_viewport(&pose.into(), point).unwrap()
}

/// A window's frame that fills in for a window or the Discover panel.
fn spawn_frame(live: &mut Live, geometry: FramedSurfaceGeometry, pose: Transform) -> Entity {
    let world = live.view.app.world_mut();
    let shown = (GlobalTransform::from(pose), InheritedVisibility::VISIBLE);
    let root = world.spawn((pose, shown)).id();
    let limits = Some(ResizeLimits::default());
    let (quad, content) = (Handle::default(), FrameContent::Client);
    WindowFrame::attach(
        &mut world.commands(),
        root,
        &quad,
        geometry,
        limits,
        content,
    );
    world.flush();
    root
}

fn a_window() -> FramedSurfaceGeometry {
    FramedSurfaceGeometry::from_pixel_size(UVec2::new(720, 420), FRAME_PIXEL)
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Held {
    LoadedPicture,
    AtlasPicture,
    Window,
    DiscoverPanel,
}

impl Held {
    const ALL: [Self; 4] = [
        Self::LoadedPicture,
        Self::AtlasPicture,
        Self::Window,
        Self::DiscoverPanel,
    ];

    /// Puts it square to the view with a spot of it, beside its middle, at
    /// `at`. Gives that spot, in its own frame.
    fn place(self, live: &mut Live, at: Vec3) -> Vec3 {
        let (view, _) = camera(live);
        let geometry = match self {
            Self::Window => a_window(),
            Self::DiscoverPanel => gallery_geometry(DISCOVER_UI_LOGICAL_SIZE, BILLBOARD_WORLD_SIZE),
            Self::LoadedPicture | Self::AtlasPicture => {
                let spot = Vec3::new(0.4, -0.3, 0.0) * BILLBOARD_WORLD_SIZE;
                let is_loaded = self == Self::LoadedPicture;
                let middle = at - view.rotation * spot;
                spawn_picture(live.view.app.world_mut(), middle, is_loaded);
                return spot;
            }
        };
        let bar = geometry.bar_pose();
        let spot = bar.transform_point(Vec3::X * 0.3).with_z(0.0);
        let pose = view.with_translation(at - view.rotation * spot);
        spawn_frame(live, geometry, pose);
        spot
    }

    fn pose(self, live: &mut Live) -> Transform {
        let world = live.view.app.world_mut();
        match self {
            Self::LoadedPicture | Self::AtlasPicture => picture_pose(world),
            Self::Window | Self::DiscoverPanel => {
                let mut frames = world.query_filtered::<&Transform, With<WindowFrame>>();
                *frames.single(world).unwrap()
            }
        }
    }

    /// Its pose as the viewer sees it.
    fn seen(self, live: &mut Live) -> Transform {
        let (view, _) = camera(live);
        let pose = self.pose(live);
        let into_view = view.rotation.inverse();
        Transform {
            translation: into_view * (pose.translation - view.translation),
            rotation: into_view * pose.rotation,
            scale: pose.scale,
        }
    }
}

fn assert_unmoved(from: Transform, to: Transform, context: &str) {
    let turned = crate::camera_look::angle_between(from.rotation, to.rotation);
    let moved = from.translation.distance(to.translation);
    assert!(
        turned < 2e-3 && moved < 1e-2,
        "{context}: it turned by {turned} and moved by {moved}"
    );
}

#[test]
fn what_is_held_rolls_with_the_view() {
    for held in Held::ALL {
        let rolled = Quat::from_euler(EulerRot::YXZ, 0.5, 1.2, 0.8);
        let mut live = flown(Transform::from_xyz(3.0, -2.0, 5.0).with_rotation(rolled));
        let (origin, toward) = {
            let pointer = live.view.app.world().resource::<ScenePointer>();
            pointer.ray().unwrap()
        };
        let spot = held.place(&mut live, origin + toward * FAR);
        let (select, look) = (live.input(Action::Select), live.input(Action::Look));
        let [left, right] =
            [Action::RollLeft, Action::RollRight].map(|roll| Input::Key(key(&live.view.app, roll)));
        live.frames(|_| {});
        live.turn(select, true);
        live.frames(|_| {});
        let selection = live.view.app.world().resource::<SelectionState>();
        assert!(selection.holds_item(), "{held:?} is grabbed");
        live.move_to(ASIDE + Vec2::splat(20.0));
        for _ in 0..60 {
            live.frames(|_| {});
        }
        let assert_under_pointer = |live: &mut Live, context: &str| {
            let grabbed = held.pose(live).transform_point(spot);
            let beside = on_screen(live, grabbed).distance(live.cursor());
            assert!(beside < 1.0, "{held:?} is {beside} pixels off, {context}");
        };
        assert_under_pointer(&mut live, "at rest");

        // Rolled by its key, it stays as it is in the view.
        let before = held.seen(&mut live);
        let level = (before.rotation * Vec3::X).y.abs();
        assert!(level < 2e-3, "{held:?} is level with the view: {level}");
        let (from, _) = camera(&mut live);
        live.turn(left, true);
        for _ in 0..20 {
            live.frames(|_| {});
            assert_unmoved(before, held.seen(&mut live), &format!("{held:?} rolled"));
        }
        let (to, _) = camera(&mut live);
        let roll = crate::camera_look::angle_between(from.rotation, to.rotation);
        assert!(roll > 0.2, "the view rolled by {roll} only");

        // And the pointer still moves it.
        live.move_to(ASIDE + Vec2::new(-160.0, 70.0));
        live.frames(|_| {});
        assert_under_pointer(&mut live, "moved in a roll");
        for _ in 0..60 {
            live.frames(|_| {});
        }
        assert_under_pointer(&mut live, "moved before");

        // Looking around while the other key rolls the view back.
        let before = held.seen(&mut live);
        live.turn(left, false);
        live.turn(right, true);
        live.turn(look, true);
        live.frames(|_| {});
        for _ in 0..10 {
            live.send(MouseMotion {
                delta: Vec2::new(25.0, -15.0),
            });
            live.frames(|_| {});
            let context = format!("{held:?} in a look");
            assert_unmoved(before, held.seen(&mut live), &context);
        }
        live.turn(look, false);
        for _ in 0..3 {
            live.frames(|_| {});
            let context = format!("{held:?} after a look");
            assert_unmoved(before, held.seen(&mut live), &context);
        }

        // Let go of, it stays where it is, and the view rolls on.
        live.turn(select, false);
        live.frames(|_| {});
        let dropped = held.pose(&mut live);
        let (from, _) = camera(&mut live);
        for _ in 0..10 {
            live.frames(|_| {});
        }
        let (to, _) = camera(&mut live);
        assert!(crate::camera_look::angle_between(from.rotation, to.rotation) > 0.1);
        let now = held.pose(&mut live);
        assert_eq!(now.translation, dropped.translation, "{held:?}");
        if matches!(held, Held::Window | Held::DiscoverPanel) {
            assert_eq!(now.rotation, dropped.rotation, "{held:?}");
        }
    }
}

/// Something in the hand: how far away it was taken, and where the pointer is
/// that it must be under.
struct InHand {
    live: Live,
    held: Held,
    /// The grabbed spot of a placeable, in shares of its bounds, and of a
    /// picture in its own units.
    spot: Vec2,
    /// Of the grabbed spot, from the player.
    depth: f32,
    /// In logical pixels of the window.
    pointer: Vec2,
    /// Where the system has its cursor, whatever the viewer believes.
    cursor: Vec2,
    scale_factor: f32,
}

impl InHand {
    /// Pressed, with the mouse still, on a screen scaled by `scale_factor`.
    fn grab(held: Held, view: Transform, scale_factor: f32) -> Self {
        let mut live = flown(view);
        let world = live.view.app.world_mut();
        let mut windows = world.query_filtered::<&mut Window, With<PrimaryWindow>>();
        let mut window = windows.single_mut(world).unwrap();
        window.resolution.set_scale_factor(scale_factor);
        let pointer = Vec2::new(640.0, 230.0);
        live.move_to(pointer);
        live.frames(|_| {});
        let ray = live.view.app.world().resource::<ScenePointer>().ray();
        let (origin, toward) = ray.unwrap();
        let spot = held.place(&mut live, origin + toward * FAR).truncate();
        live.frames(|_| {});
        let select = live.input(Action::Select);
        live.turn(select, true);
        live.frames(|_| {});
        let selection = live.view.app.world().resource::<SelectionState>();
        assert!(selection.holds_item(), "{held:?} is grabbed");
        let mut hand = Self {
            live,
            held,
            spot,
            depth: 0.0,
            pointer,
            cursor: pointer,
            scale_factor,
        };
        if let Some(bounds) = hand.bounds() {
            hand.spot = (spot - bounds.min) / bounds.size();
        }
        hand.depth = hand.seen_spot().length();
        hand
    }

    fn world(&mut self) -> &mut World {
        self.live.view.app.world_mut()
    }

    /// Of a placeable.
    fn bounds(&mut self) -> Option<Rect> {
        let world = self.world();
        let mut placeables = world.query::<&Placeable>();
        placeables.single(world).ok().map(|it| it.bounds)
    }

    /// The grabbed spot, from the player.
    fn seen_spot(&mut self) -> Vec3 {
        let bounds = self.bounds();
        let spot = self.spot;
        let world = self.world();
        let mut loaded = world.query::<(&crate::image_loading::MediaBillboard, &Transform)>();
        let loaded = loaded.single(world).ok().map(|(_, pose)| pose.scale.x);
        let grown = || world.resource::<HoverGrowth>().factor(1);
        let spot = match bounds {
            Some(bounds) => bounds.min + spot * bounds.size(),
            None => spot * loaded.unwrap_or_else(grown),
        };
        let at = self
            .held
            .pose(&mut self.live)
            .transform_point(spot.extend(0.0));
        let (view, _) = camera(&mut self.live);
        view.rotation.inverse() * (at - view.translation)
    }

    fn fly(&mut self, step: impl FnOnce(&mut Transform)) {
        let world = self.world();
        let mut cameras = world.query_filtered::<&mut Transform, With<FlyCamera>>();
        step(&mut cameras.single_mut(world).unwrap());
    }

    /// Moves the mouse, and the cursor by `way`.
    fn point(&mut self, way: Vec2) {
        self.cursor += way;
        self.pointer += way;
        let (cursor, scale) = (self.cursor, self.scale_factor);
        self.live.view.point_at(cursor);
        self.live.send(CursorMoved {
            window: Entity::PLACEHOLDER,
            position: cursor,
            delta: Some(way),
        });
        // The mouse counts the screen's own pixels.
        self.live.send(MouseMotion { delta: way * scale });
    }

    /// Looks around for a while, once the cursor went by `way`. The system does
    /// what the viewer asks and puts the cursor back, or leaves it where the
    /// look began.
    fn look(&mut self, way: Vec2, is_put: bool) {
        let look = self.live.input(Action::Look);
        self.live.turn(look, true);
        self.live.frames(|_| {});
        let pointer = self.pointer;
        self.point(way);
        self.pointer = pointer;
        self.live.frames(|_| {});
        for delta in [Vec2::new(25.0, -15.0), Vec2::new(-9.0, 11.0)] {
            self.live.send(MouseMotion { delta });
            self.live.frames(|_| {});
        }
        self.live.turn(look, false);
        self.live.frames(|_| {});
        self.live.frames(|_| {});
        if is_put {
            self.cursor = self.live.cursor();
        }
    }

    fn assert_held(&mut self, context: &str) {
        self.live.frames(|_| {});
        let spot = self.seen_spot();
        let (view, camera) = camera(&mut self.live);
        let at = camera.world_to_viewport(&GlobalTransform::IDENTITY, spot);
        let beside = (at.unwrap() / self.scale_factor).distance(self.pointer);
        // As near as the coordinates of the world there can tell, each of the
        // poses and places on the way being rounded to them.
        let grain = view.translation.abs().max_element() * f32::EPSILON * 4.0;
        let held = self.held;
        assert!(
            beside < 0.5 + grain / spot.length() * 900.0,
            "{held:?} is {beside} pixels off, {context}"
        );
        let depth = spot.length();
        assert!(
            (depth - self.depth).abs() < self.depth * 1e-3 + grain,
            "{held:?} is {depth} away and not {}, {context}",
            self.depth
        );
    }

    /// Makes it as large as `factor` times its size at first.
    fn resize(&mut self, factor: f32) {
        let held = self.held;
        let world = self.world();
        match held {
            Held::LoadedPicture => {
                let pictures = &mut world
                    .query_filtered::<&mut Transform, With<crate::image_loading::MediaBillboard>>();
                pictures.single_mut(world).unwrap().scale = Vec3::splat(factor);
            }
            Held::AtlasPicture => world.insert_resource(HoverGrowth::grown(1, factor, false)),
            Held::Window | Held::DiscoverPanel => {
                let mut placeables = world.query::<&mut Placeable>();
                let bounds = &mut placeables.single_mut(world).unwrap().bounds;
                bounds.max.x = bounds.min.x + bounds.width() * factor;
            }
        }
    }

    /// Takes it out of what the pointer can be on.
    fn hide(&mut self) {
        let held = self.held;
        let world = self.world();
        match held {
            Held::LoadedPicture | Held::AtlasPicture => {
                world.insert_resource(ImagePointIndex::default());
            }
            Held::Window | Held::DiscoverPanel => {
                let mut shown = world.query_filtered::<&mut InheritedVisibility, With<Placeable>>();
                *shown.single_mut(world).unwrap() = InheritedVisibility::HIDDEN;
            }
        }
    }
}

/// 100 km from the origin a coordinate is told to 8 mm.
const FAR_OUT: Vec3 = Vec3::new(1.0e5, -1.0e5, 1.0e5);

#[test]
fn what_is_held_flies_along_from_the_press_on() {
    for held in Held::ALL {
        let mut hand = InHand::grab(held, Transform::from_xyz(3.0, 1.0, 2.0), 1.0);
        for frame in 0..40 {
            hand.fly(|view| view.translation += view.rotation * Vec3::new(0.05, 0.01, 0.0));
            hand.assert_held(&format!("{frame} frames after the press"));
        }
    }
}

#[test]
fn a_click_while_flying_leaves_what_it_is_on_where_it_was() {
    for held in Held::ALL {
        let mut hand = InHand::grab(held, Transform::from_xyz(3.0, 1.0, 2.0), 1.0);
        let home = held.pose(&mut hand.live);
        for _ in 0..4 {
            hand.fly(|view| view.translation.x += 0.05);
            hand.live.frames(|_| {});
        }
        assert_ne!(held.pose(&mut hand.live).translation, home.translation);
        let select = hand.live.input(Action::Select);
        hand.live.turn(select, false);
        hand.live.frames(|_| {});
        assert_eq!(
            held.pose(&mut hand.live).translation,
            home.translation,
            "{held:?}"
        );
        let world = hand.world();
        let task = world.resource::<CatalogLoadTask>();
        assert!(
            task.arrangement().placement(1).is_none(),
            "{held:?} is not arranged"
        );
        assert!(
            !world.resource::<SelectionState>().is_empty(),
            "{held:?} is selected"
        );
    }
}

#[test]
fn rolling_far_from_the_origin_keeps_what_is_held_at_its_distance() {
    for held in Held::ALL {
        let up = Quat::from_rotation_x(std::f32::consts::FRAC_PI_2);
        let view = Transform::from_translation(FAR_OUT).with_rotation(up);
        let mut hand = InHand::grab(held, view, 1.0);
        for _ in 0..720 {
            hand.fly(|view| view.rotate_local_z(0.01));
            hand.live.frames(|_| {});
        }
        hand.assert_held("rolled round and round");
    }
}

#[test]
fn after_a_look_the_pointer_goes_as_far_as_the_cursor() {
    for (scale_factor, is_put) in [1.0, 1.25, 1.5]
        .into_iter()
        .flat_map(|scale| [(scale, true), (scale, false)])
    {
        for held in Held::ALL {
            let mut hand = InHand::grab(held, Transform::IDENTITY, scale_factor);
            hand.point(Vec2::new(-70.0, 40.0));
            hand.assert_held("dragged");
            hand.look(Vec2::new(5.0, 9.0), is_put);
            hand.assert_held("after a look");
            let context = format!("at {scale_factor}, cursor put: {is_put}");
            for _ in 0..2 {
                hand.point(Vec2::new(40.0, 0.0));
                hand.assert_held(&context);
            }
        }
    }
}

#[test]
fn what_shrinks_in_the_hand_stays_under_the_pointer() {
    for held in Held::ALL {
        let mut hand = InHand::grab(held, Transform::IDENTITY, 1.0);
        hand.point(Vec2::new(-70.0, 40.0));
        hand.assert_held("dragged");
        for step in 1..=10 {
            hand.resize(1.0 - 0.02 * step as f32);
            hand.assert_held(&format!("{step} times smaller"));
        }
    }
}

#[test]
fn a_hold_ends_when_what_it_holds_is_hidden() {
    for held in Held::ALL {
        let mut hand = InHand::grab(held, Transform::IDENTITY, 1.0);
        hand.point(Vec2::new(-70.0, 40.0));
        hand.assert_held("dragged");
        hand.hide();
        hand.live.frames(|_| {});
        let pointer = hand.live.view.app.world().resource::<ScenePointer>();
        assert!(pointer.ended() && !pointer.clicked(), "{held:?}");
        let left = held.pose(&mut hand.live);
        for _ in 0..3 {
            hand.point(Vec2::new(40.0, 0.0));
            hand.fly(|view| view.translation.x += 0.3);
            hand.live.frames(|_| {});
        }
        assert_eq!(
            held.pose(&mut hand.live).translation,
            left.translation,
            "{held:?}"
        );
        let selection = hand.world().resource::<SelectionState>();
        assert!(!selection.holds_item(), "{held:?}");
    }
}

/// It is always drawn facing the viewer, about its axis. Near the poles of that
/// no place has the spot under the pointer, and it is as near as it can be.
#[test]
fn a_picture_that_turns_about_one_axis_stays_under_the_pointer() {
    let (far, size) = (FAR, BILLBOARD_WORLD_SIZE);
    for (axis, pole) in [
        (BillboardFacingAxis::X, Vec3::X),
        (BillboardFacingAxis::Y, Vec3::Y),
        (BillboardFacingAxis::Z, Vec3::Z),
    ] {
        for (pole, off, roll) in [(pole, 0.3_f32, 0.0), (-pole, 0.3, 0.9), (pole, 1.4, -0.4)] {
            // Looking at a picture that is `off` from straight along the axis.
            let away = pole.any_orthonormal_vector();
            let ahead = pole * off.cos() + away * off.sin();
            let mut view = Transform::from_xyz(1.0, 2.0, 3.0).looking_to(ahead, away);
            view.rotate_local_z(roll);
            let mut live = flown(view);
            let world = live.view.app.world_mut();
            world.insert_resource(BillboardFacingSettings { axis });
            spawn_picture(world, view.translation + ahead * far, true);
            let spot = Vec3::new(0.3, 0.2, 0.0) * size;
            let shown = |live: &mut Live| {
                let pose = picture_pose(live.view.app.world_mut());
                on_screen(live, pose.transform_point(spot))
            };
            let start = shown(&mut live);
            live.move_to(start);
            live.frames(|_| {});
            let select = live.input(Action::Select);
            live.turn(select, true);
            live.frames(|_| {});
            let selection = live.view.app.world().resource::<SelectionState>();
            assert!(selection.holds_item(), "{axis:?}, {off} off");
            let pose = picture_pose(live.view.app.world_mut());
            let depth = pose.transform_point(spot).distance(view.translation);

            // Toward the pole, over it, and back.
            let over = if off < 1.0 {
                on_screen(&mut live, view.translation + pole * far)
            } else {
                start + Vec2::new(200.0, 100.0)
            };
            for step in (0..=24).chain((0..24).rev()) {
                let to = start.lerp(over, step as f32 / 20.0);
                live.move_to(to);
                live.frames(|_| {});
                let beside = shown(&mut live).distance(to);
                let ray = live.view.app.world().resource::<ScenePointer>().ray();
                let across = ray.unwrap().1.reject_from(pole).length() * depth;
                let pixels =
                    View::SIZE.y as f32 * 0.5 / (std::f32::consts::FRAC_PI_8.tan() * depth);
                let lacks = (spot.x - across * 0.9).max(0.0) * pixels * 1.2;
                assert!(
                    beside < 0.5 + lacks,
                    "{axis:?}, {off} off, step {step}: {beside} pixels and not {lacks}"
                );
            }
        }
    }
}

#[test]
fn an_edge_is_grabbed_while_the_view_turns() {
    let geometry = a_window();
    let mut live = flown(Transform::IDENTITY);
    let (edge, strip) = geometry
        .edges(ResizeLimits::default())
        .find(|(edge, _)| *edge == IVec2::X)
        .unwrap();
    // Under the crosshair once the view has turned a little.
    let look = live.input(Action::Look);
    live.turn(look, true);
    live.send(MouseMotion {
        delta: Vec2::new(5.0, 0.0),
    });
    live.frames(|_| {});
    let (view, _) = camera(&mut live);
    let place = Vec3::NEG_Z * FAR - strip.center().extend(0.0);
    spawn_frame(
        &mut live,
        geometry,
        view * Transform::from_translation(place),
    );
    live.frames(|_| {});

    let mut asked = MessageCursor::default();
    let select = live.input(Action::Select);
    live.turn(select, true);
    live.frames(|_| {});
    live.turn(look, false);
    live.frames(|_| {});
    live.frames(|_| {});
    assert_eq!(asked_for(&live, &mut asked), [], "it is where it was");
    let pixels = View::SIZE.y as f32 * 0.5 / (std::f32::consts::FRAC_PI_8.tan() * FAR);
    let to = live.cursor() + Vec2::X * 80.0 * FRAME_PIXEL * pixels;
    live.move_to(to);
    live.turn(select, false);
    live.frames(|_| {});
    let size = geometry.pixels + UVec2::X * 80;
    let last = asked_for(&live, &mut asked);
    assert_eq!(last.last(), Some(&(edge, size, false)), "{last:?}");
}

#[test]
fn an_edge_that_is_hidden_is_let_go_of() {
    let geometry = a_window();
    let mut live = flown(Transform::IDENTITY);
    let (_, strip) = geometry.edges(ResizeLimits::default()).next().unwrap();
    let place = Vec3::NEG_Z * FAR - strip.center().extend(0.0);
    let root = spawn_frame(&mut live, geometry, Transform::from_translation(place));
    live.move_to(View::SIZE.as_vec2() * 0.5);
    live.frames(|_| {});
    let mut asked = MessageCursor::default();
    let select = live.input(Action::Select);
    live.turn(select, true);
    let to = live.cursor() + Vec2::splat(-40.0);
    live.move_to(to);
    live.frames(|_| {});
    let dragging = |asked: Vec<(IVec2, UVec2, bool)>| asked.iter().filter(|it| it.2).count();
    assert_eq!(dragging(asked_for(&live, &mut asked)), 1);
    let world = live.view.app.world_mut();
    world.entity_mut(root).insert(InheritedVisibility::HIDDEN);
    for _ in 0..6 {
        let to = live.cursor() + Vec2::splat(-20.0);
        live.move_to(to);
        live.frames(|_| {});
    }
    assert_eq!(dragging(asked_for(&live, &mut asked)), 0);
}

#[test]
fn a_window_that_shrinks_during_a_look_keeps_the_cursor_and_what_is_held() {
    for held in Held::ALL {
        let mut hand = InHand::grab(held, Transform::IDENTITY, 1.0);
        hand.point(Vec2::new(400.0, 300.0));
        hand.assert_held("dragged");
        let look = hand.live.input(Action::Look);
        hand.live.turn(look, true);
        hand.live.send(MouseMotion {
            delta: Vec2::new(20.0, 0.0),
        });
        hand.live.frames(|_| {});
        let before = hand.seen_spot();

        // Too narrow for what is held.
        let size = UVec2::new(320, 300);
        let world = hand.world();
        let mut windows = world.query_filtered::<&mut Window, With<PrimaryWindow>>();
        let mut window = windows.single_mut(world).unwrap();
        window.resolution.set_physical_resolution(size.x, size.y);
        let mut cameras = world.query_filtered::<&mut Camera, With<FlyCamera>>();
        let projection = Projection::Perspective(PerspectiveProjection {
            aspect_ratio: size.x as f32 / size.y as f32,
            ..default()
        });
        show_view_on(&mut cameras.single_mut(world).unwrap(), &projection, size);
        hand.live.frames(|_| {});
        hand.live.turn(look, false);
        hand.live.frames(|_| {});
        hand.live.frames(|_| {});

        let cursor = hand.live.cursor();
        assert!(cursor.cmplt(size.as_vec2()).all(), "{held:?}: {cursor}");
        let moved = hand.seen_spot().distance(before);
        assert!(moved < 0.01, "{held:?} moved by {moved} in the view");
    }
}

/// Windows puts the cursor back a frame after the look.
#[test]
fn the_cursor_does_not_return_into_a_menu() {
    let mut hand = InHand::grab(Held::LoadedPicture, Transform::IDENTITY, 1.0);
    let mut state = hand.world().resource_mut::<RightDragCursorState>();
    state.set_defer_cursor_restore_for_test(true);
    let look = hand.live.input(Action::Look);
    hand.live.turn(look, true);
    hand.live.send(MouseMotion {
        delta: Vec2::new(20.0, 0.0),
    });
    hand.live.frames(|_| {});
    hand.live.view.capture(|capture| capture.menu_open = true);
    hand.live.frames(|_| {});
    let in_menu = Vec2::new(100.0, 100.0);
    hand.live.view.point_at(in_menu);
    hand.live.frames(|_| {});
    assert_eq!(hand.live.cursor(), in_menu);
}

/// Anything that can happen while the button is down.
#[test]
fn whatever_happens_the_held_spot_stays_under_the_pointer() {
    for seed in 0..36_u64 {
        let mut random = numbers(seed);
        let held = Held::ALL[seed as usize % 4];
        let scale_factor = [1.0, 1.25, 1.5][seed as usize % 3];
        let from = if seed % 2 == 0 { Vec3::ZERO } else { FAR_OUT };
        let turn = Quat::from_euler(EulerRot::YXZ, seed as f32, 0.3 * seed as f32, 0.2);
        let view = Transform::from_translation(from).with_rotation(turn);
        let mut hand = InHand::grab(held, view, scale_factor);
        hand.point(Vec2::new(-20.0, 10.0));
        let mut came = format!("seed {seed}, at {scale_factor}:");
        for _ in 0..40 {
            let mut some = |most: f32| (random(2001) as f32 / 1000.0 - 1.0) * most;
            let (x, y, z) = (some(1.0), some(1.0), some(1.0));
            match random(8) {
                0 | 1 => {
                    hand.fly(|view| view.translation += Vec3::new(x, y, z) * 0.6);
                    came += " flew,";
                }
                2 => {
                    hand.fly(|view| {
                        view.rotate_local(Quat::from_scaled_axis(Vec3::new(x, y, z) * 0.2))
                    });
                    came += " turned,";
                }
                3 | 4 => {
                    let margin = Vec2::splat(60.0);
                    let most = Vec2::new(1280.0, 720.0) / scale_factor - margin;
                    let to = (hand.pointer + Vec2::new(x, y) * 90.0).clamp(margin, most);
                    let way = to - hand.pointer;
                    hand.point(way);
                    came += &format!(" pointed by {way},");
                }
                5 => {
                    let is_put = random(2) == 0;
                    hand.look(Vec2::ZERO, is_put);
                    came += &format!(" looked, cursor put: {is_put},");
                }
                6 => {
                    let notches = (x * 2.0).round();
                    let nearest = BILLBOARD_WORLD_SIZE.min(hand.depth);
                    hand.live.scroll(notches);
                    hand.depth = (hand.depth * 1.12_f32.powf(notches)).max(nearest);
                    came += &format!(" scrolled {notches},");
                }
                _ => {
                    // A picture grows by up to 15% and shrinks back.
                    hand.resize(1.075 + x * 0.075);
                    came += " resized,";
                }
            }
            hand.assert_held(&came);
        }
    }
}

/// The sizes asked for since the last call, and whether each is a drag's.
fn asked_for(live: &Live, asked: &mut MessageCursor<FrameResize>) -> Vec<(IVec2, UVec2, bool)> {
    let requests = live.view.app.world().resource::<Messages<FrameResize>>();
    asked
        .read(requests)
        .map(|request| (request.edge, request.size, request.dragging))
        .collect()
}

#[test]
fn a_frame_is_moved_and_resized_within_one_frame() {
    let geometry = a_window();
    let pose = Transform::from_xyz(0.0, -geometry.bar_drop, -FAR);
    let mut live = flown(Transform::IDENTITY);
    let root = spawn_frame(&mut live, geometry, pose);
    let select = live.input(Action::Select);
    let mut asked = MessageCursor::default();
    let mut drag = |live: &mut Live, from: Vec2, to: Vec2| {
        let [from, to] = [from, to].map(|at| {
            let at = pose.transform_point(at.extend(0.0));
            on_screen(live, at)
        });
        live.move_to(from);
        live.frames(|_| {});
        live.turn(select, true);
        live.move_to(to);
        live.turn(select, false);
        live.frames(|_| {});
        (to, asked_for(live, &mut asked))
    };
    for (edge, strip) in geometry.edges(ResizeLimits::default()) {
        let offset = edge.as_vec2() * 80.0 * FRAME_PIXEL;
        let (_, asked) = drag(&mut live, strip.center(), strip.center() + offset);
        let size = geometry.pixels + edge.abs().as_uvec2() * 80;
        assert_eq!(asked.last(), Some(&(edge, size, false)), "{asked:?}");
    }
    let bar = geometry.bar_pose().translation.truncate();
    let (to, asked) = drag(&mut live, bar, bar + Vec2::new(0.7, 0.4));
    assert_eq!(asked, [], "the bar moves it");
    let moved = *live.view.app.world().get::<Transform>(root).unwrap();
    let grabbed = moved.transform_point(bar.extend(0.0));
    let beside = on_screen(&mut live, grabbed).distance(to);
    assert!(beside < 1.0, "{beside} pixels off");
}

#[test]
fn a_held_edge_waits_while_the_user_looks_around() {
    let geometry = a_window();
    let pose = Transform::from_xyz(0.0, -geometry.bar_drop, -FAR);
    // After a look the cursor is where the viewer put it, or the system has
    // left it somewhere else.
    let edges = geometry.edges(ResizeLimits::default());
    for ((edge, strip), left_at) in
        edges.flat_map(|edge| [None, Some(Vec2::new(150.0, 600.0))].map(|left_at| (edge, left_at)))
    {
        let mut live = flown(Transform::IDENTITY);
        spawn_frame(&mut live, geometry, pose);
        let (select, look) = (live.input(Action::Select), live.input(Action::Look));
        let mut asked = MessageCursor::default();
        // Where the grabbed spot shows once the edge is `pixels` further out.
        let shown = |live: &mut Live, pixels: f32| {
            let at = strip.center() + edge.as_vec2() * pixels * FRAME_PIXEL;
            on_screen(live, pose.transform_point(at.extend(0.0)))
        };
        let size = |pixels| geometry.pixels + edge.abs().as_uvec2() * pixels;
        let at = shown(&mut live, 0.0);
        live.move_to(at);
        live.frames(|_| {});
        live.turn(select, true);
        let at = shown(&mut live, 40.0);
        live.move_to(at);
        live.frames(|_| {});
        assert_eq!(asked_for(&live, &mut asked), [(edge, size(40), true)]);

        let (from, _) = camera(&mut live);
        live.turn(look, true);
        for _ in 0..5 {
            live.send(MouseMotion {
                delta: Vec2::new(14.0, 9.0),
            });
            live.frames(|_| {});
        }
        live.turn(look, false);
        for _ in 0..5 {
            live.frames(|_| {});
        }
        let (to, _) = camera(&mut live);
        assert!(crate::camera_look::angle_between(from.rotation, to.rotation) > 0.02);
        assert_eq!(asked_for(&live, &mut asked), [], "{edge}: it waits");

        // From the spot it holds, wherever the look left the cursor.
        let on = shown(&mut live, 90.0) - shown(&mut live, 40.0);
        if let Some(left_at) = left_at {
            live.view.point_at(left_at);
        }
        let cursor = live.cursor();
        live.move_to(cursor + on);
        live.turn(select, false);
        live.frames(|_| {});
        let last = asked_for(&live, &mut asked);
        assert_eq!(last.last(), Some(&(edge, size(90), false)), "{last:?}");
    }
}
