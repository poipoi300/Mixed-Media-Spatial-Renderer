//! How much larger than its own size the picture under the pointer is drawn.
//!
//! It grows by [`MOST_GROWTH`], or by as much less as there is room for on
//! screen: it stops where it would reach past an edge of the view or under a
//! panel. The room is worked out every frame, so it holds while the camera
//! flies, and the growth of every picture is kept here by itself, so it is the
//! same whether an atlas tile, a loaded picture or a morph shows it.
//!
//! For the pointer a picture is as large as it is drawn while it is hovered,
//! and otherwise its own size ([`HoverGrowth::reach`]). One that shrinks away
//! from the pointer is therefore not hovered again by still being too large.

use bevy::ecs::system::SystemParam;
use bevy::prelude::*;
use bevy::ui::{CalculatedClip, ComputedNode, UiGlobalTransform};
use bevy::window::PrimaryWindow;
use spatial_viewer_ui::{
    drawn_rect, hud_gizmo_rect, Animation, AnimationSettings, BillboardFacingSettings, HudPanels,
    HudVisibility,
};

use crate::base_atlas::BaseBillboardAtlas;
use crate::folders::{animation_step_seconds, BillboardHover, BillboardMotion, Spring};
use crate::image_loading::{
    billboard_rotation, content_half_extents, BillboardWorldSize, ImageLoadingState, MediaBillboard,
};
use crate::image_morph::ImageMorph;
use crate::manual_spacing::ImagePointIndex;
use crate::scene_pointer::ScenePointer;
use crate::scenery::Simulation;
use crate::{ExplorerScene, FlyCamera};

/// What a hovered picture grows by where there is room for it.
const MOST_GROWTH: f32 = 1.15;
/// Damped just enough never to go past what it is drawn toward.
const GROWTH_SPRING: Spring = Spring {
    frequency: 17.0,
    damping_ratio: 1.0,
};
const SETTLED: f32 = 1e-3;

/// How much larger than the size its layout gives it a billboard is drawn
/// right now. Its scale is always its layout's times this.
#[derive(Component, Clone, Copy)]
pub(crate) struct BillboardGrowth(f32);

impl Default for BillboardGrowth {
    fn default() -> Self {
        Self(1.0)
    }
}

impl BillboardGrowth {
    pub(crate) fn factor(self) -> f32 {
        self.0
    }
}

/// The hovered picture and those still shrinking after the pointer left them.
#[derive(Resource, Default)]
pub(crate) struct HoverGrowth {
    hovered: Option<usize>,
    pictures: Vec<Growing>,
}

struct Growing {
    image_id: usize,
    factor: f32,
    velocity: f32,
}

impl HoverGrowth {
    /// How many times its own size the picture is drawn.
    pub(crate) fn factor(&self, image_id: usize) -> f32 {
        self.pictures
            .iter()
            .find(|picture| picture.image_id == image_id)
            .map_or(1.0, |picture| picture.factor)
    }

    /// How many times its own size the picture is for the pointer.
    pub(crate) fn reach(&self, image_id: usize) -> f32 {
        if self.hovered == Some(image_id) {
            self.factor(image_id)
        } else {
            1.0
        }
    }

    /// As [`Self::reach`], but of the size it is drawn.
    pub(crate) fn reach_of_drawn(&self, image_id: usize) -> f32 {
        if self.pictures.is_empty() {
            1.0
        } else {
            self.reach(image_id) / self.factor(image_id)
        }
    }

    /// Every picture that may not be drawn at its own size.
    pub(crate) fn pictures(&self) -> impl Iterator<Item = usize> + '_ {
        self.pictures.iter().map(|picture| picture.image_id)
    }

    #[cfg(test)]
    pub(crate) fn grown(image_id: usize, factor: f32, hovered: bool) -> Self {
        Self {
            hovered: hovered.then_some(image_id),
            pictures: vec![Growing {
                image_id,
                factor,
                velocity: 0.0,
            }],
        }
    }
}

/// A picture where its layout, a morph or a simulation has it at rest, and
/// half the size it has there. `None` while the scene does not show it.
pub(crate) fn resting_picture(
    image_id: usize,
    scene: &ExplorerScene,
    index: &ImagePointIndex,
    morph: &ImageMorph,
    simulation: Option<&Simulation>,
    atlas: Option<&BaseBillboardAtlas>,
) -> Option<(Vec3, Vec2)> {
    let point = scene.image_points.get(index.get(image_id)?)?;
    let morphed = morph.half_extent_of(image_id);
    if morphed.is_none() && morph.is_displacing() {
        return None;
    }
    let center = simulation
        .and_then(|simulation| simulation.position(image_id))
        .unwrap_or_else(|| morph.place_of(point));
    let half = morphed.unwrap_or_else(|| {
        let cube = scene.billboard_world_size;
        // A tile knows the shape of a picture the catalog does not.
        let tile = atlas.and_then(|atlas| atlas.half_extents_of(image_id));
        tile.map_or_else(
            || content_half_extents(point.source_size, cube),
            |half| half * cube,
        ) * point.scale
    });
    Some((center, half))
}

/// The parts of the interface that take the pointer.
type PanelQuery<'w, 's> = Query<
    'w,
    's,
    (
        Entity,
        &'static ComputedNode,
        &'static UiGlobalTransform,
        &'static InheritedVisibility,
        Option<&'static CalculatedClip>,
    ),
    With<Interaction>,
>;

/// Where the interface covers the view.
#[derive(SystemParam)]
pub(crate) struct CoveredView<'w, 's> {
    window: Query<'w, 's, &'static Window, With<PrimaryWindow>>,
    hud: Res<'w, HudVisibility>,
    panels: PanelQuery<'w, 's>,
    parents: Query<'w, 's, &'static ChildOf>,
    roots: Query<'w, 's, (), With<HudPanels>>,
}

impl CoveredView<'_, '_> {
    /// What takes the pointer from the scene around the edge of the window,
    /// and the axis gizmo, from -1 to 1 across the view and up it.
    fn rects(&self) -> Vec<Rect> {
        let Ok(window) = self.window.single() else {
            return Vec::new();
        };
        if self.hud.hidden {
            return Vec::new();
        }
        let in_view = |rect: Rect, size: Vec2| {
            let place = |at: Vec2| (at / size * 2.0 - 1.0) * Vec2::new(1.0, -1.0);
            Rect::from_corners(place(rect.min), place(rect.max))
        };
        let gizmo = hud_gizmo_rect(window.size()).map(|rect| in_view(rect, window.size()));
        let physical = window.resolution.physical_size().as_vec2();
        self.panels
            .iter()
            .filter(|(entity, node, _, visibility, _)| {
                visibility.get()
                    && node.size().min_element() > 0.0
                    && self
                        .parents
                        .iter_ancestors(*entity)
                        .any(|ancestor| self.roots.contains(ancestor))
            })
            .filter_map(|(_, node, pose, _, clip)| {
                // In physical pixels, as the window's size here is.
                let drawn = drawn_rect(node, pose);
                let to_physical = node.inverse_scale_factor().recip();
                let mut drawn =
                    Rect::from_corners(drawn.min * to_physical, drawn.max * to_physical);
                if let Some(clip) = clip {
                    drawn = drawn.intersect(clip.clip);
                }
                (!drawn.is_empty()).then(|| in_view(drawn, physical))
            })
            .chain(gizmo)
            .collect()
    }
}

/// How many times its own size a picture can be before it reaches past an
/// edge of the view or under one of `covered`, in the units of
/// [`CoveredView::rects`]: less than 1 when it already does.
///
/// `center` is in the camera's space, and so are `across` and `up`, from the
/// center to the middle of a side. `tan_half` is how far the view reaches
/// sideways and up at a distance of one.
fn room_to_grow(center: Vec3, across: Vec3, up: Vec3, tan_half: Vec2, covered: &[Rect]) -> f32 {
    // How large it can be on the near side of a plane through the camera,
    // whose normal points away from that side.
    let within = |normal: Vec3| {
        let reach = normal.dot(across).abs() + normal.dot(up).abs();
        -normal.dot(center) / reach.max(f32::EPSILON)
    };
    let left_of = |x: f32| within(Vec3::new(1.0, 0.0, x * tan_half.x));
    let right_of = |x: f32| within(Vec3::new(-1.0, 0.0, -x * tan_half.x));
    let below = |y: f32| within(Vec3::new(0.0, 1.0, y * tan_half.y));
    let above = |y: f32| within(Vec3::new(0.0, -1.0, -y * tan_half.y));
    let view = left_of(1.0)
        .min(right_of(-1.0))
        .min(below(1.0))
        .min(above(-1.0));
    // How large it can be with all of `rect` beyond its side toward `out`,
    // which `along` runs along: further than beside it, for a picture turned
    // against the view. The plane through the camera and that side has the
    // picture on one side of it, and is to have the rect on the other.
    let beyond = |rect: &Rect, out: Vec3, along: Vec3| {
        let normal = out.cross(along);
        let inward = center.dot(normal).signum();
        let (mut least, mut most) = (0.0f32, f32::INFINITY);
        for corner in [
            rect.min,
            rect.max,
            Vec2::new(rect.min.x, rect.max.y),
            Vec2::new(rect.max.x, rect.min.y),
        ] {
            let ray = (corner * tan_half).extend(-1.0);
            let inside = ray.dot(center.cross(along)) * inward;
            let per_size = ray.dot(normal) * inward;
            if per_size > 0.0 {
                most = most.min(-inside / per_size);
            } else if per_size < 0.0 {
                least = least.max(-inside / per_size);
            } else if inside > 0.0 {
                return f32::NEG_INFINITY;
            }
        }
        if least <= 1.0 {
            most
        } else {
            f32::NEG_INFINITY
        }
    };
    covered.iter().fold(view, |room, rect| {
        // Beside it on whichever side leaves the most room.
        let beside = left_of(rect.min.x)
            .max(right_of(rect.max.x))
            .max(below(rect.min.y))
            .max(above(rect.max.y))
            .max(beyond(rect, across, up))
            .max(beyond(rect, -across, up))
            .max(beyond(rect, up, across))
            .max(beyond(rect, -up, across));
        room.min(beside)
    })
}

type ViewQuery<'w, 's> = Query<
    'w,
    's,
    (&'static Transform, &'static Projection),
    (With<FlyCamera>, Without<MediaBillboard>),
>;

/// The picture under the pointer.
#[derive(SystemParam)]
pub(crate) struct Hovered<'w> {
    hover: Res<'w, BillboardHover>,
    pointer: Option<Res<'w, ScenePointer>>,
}

impl Hovered<'_> {
    fn growing_picture(&self) -> Option<usize> {
        self.hover.image_id().filter(|_| self.hover.grows())
    }

    /// The button is down. What is pressed stays where it is under the
    /// pointer, like the moment on a video's timeline.
    fn is_pressed(&self) -> bool {
        self.pointer.as_ref().is_some_and(|pointer| pointer.holds())
    }
}

/// Draws the hovered picture as large as there is room for, and those the
/// pointer left back at their own size, gradually while
/// [`Animation::HoverGrowth`] plays. None is ever drawn past the room it has,
/// and one that is pressed waits to grow until it is let go.
#[allow(clippy::too_many_arguments)]
pub(crate) fn grow_hovered_pictures(
    mut commands: Commands,
    mut growth: ResMut<HoverGrowth>,
    hover: Hovered,
    real_time: Res<Time<Real>>,
    animations: Res<AnimationSettings>,
    scene: Res<ExplorerScene>,
    index: Res<ImagePointIndex>,
    morph: Res<ImageMorph>,
    simulation: Option<Res<Simulation>>,
    loading: Res<ImageLoadingState>,
    facing: Res<BillboardFacingSettings>,
    cube_size: Res<BillboardWorldSize>,
    covered: CoveredView,
    camera: ViewQuery,
    mut atlas: Option<ResMut<BaseBillboardAtlas>>,
    mut billboards: Query<(
        &MediaBillboard,
        &mut Transform,
        &mut BillboardGrowth,
        Has<BillboardMotion>,
    )>,
) {
    let hovered = hover.growing_picture();
    if hovered.is_none() && growth.pictures.is_empty() {
        return;
    }
    let growth = &mut *growth;
    growth.hovered = hovered;
    if let Some(image_id) = hovered {
        if growth
            .pictures
            .iter()
            .all(|picture| picture.image_id != image_id)
        {
            growth.pictures.push(Growing {
                image_id,
                factor: 1.0,
                velocity: 0.0,
            });
        }
    }
    let view = match camera.single() {
        Ok((pose, Projection::Perspective(perspective))) => Some((pose, perspective)),
        _ => None,
    };
    let covered = covered.rects();
    let seconds = animation_step_seconds(&real_time, &animations);
    let gradually = animations.plays(Animation::HoverGrowth);
    let mut moving = false;
    growth.pictures.retain_mut(|picture| {
        let image_id = picture.image_id;
        let entity = loading.loaded_entity(image_id);
        let mut loaded = entity.and_then(|entity| {
            let (billboard, transform, drawn, is_moving) = billboards.get_mut(entity).ok()?;
            // Dividing a scale that is not animated again and again would
            // leave it a little off.
            let own_size = match loading.loaded_point(image_id) {
                Some(point) if !is_moving => point.scale,
                _ => transform.scale.x / drawn.0,
            };
            Some((billboard, transform, drawn, own_size))
        });
        let place = loaded
            .as_ref()
            .map(|(billboard, transform, _, own_size)| {
                let half = billboard.content_half_extents(cube_size.0) * *own_size;
                // Which keeps its turn through a small one of the camera's.
                (transform.translation, half, Some(transform.rotation))
            })
            .or_else(|| {
                resting_picture(
                    image_id,
                    &scene,
                    &index,
                    &morph,
                    simulation.as_deref(),
                    atlas.as_deref(),
                )
                .map(|(center, half)| (center, half, None))
            });
        let room = view
            .zip(place)
            .map_or(1.0, |((pose, perspective), (center, half, turned))| {
                let rotation = turned.unwrap_or_else(|| {
                    billboard_rotation(
                        (pose.translation - center).normalize_or(*pose.back()),
                        *pose.back(),
                        *pose.up(),
                        facing.axis,
                    )
                });
                let to_view = pose.rotation.inverse();
                let tan_half = (perspective.fov * 0.5).tan();
                room_to_grow(
                    to_view * (center - pose.translation),
                    to_view * (rotation * Vec3::X * half.x),
                    to_view * (rotation * Vec3::Y * half.y),
                    Vec2::new(tan_half * perspective.aspect_ratio, tan_half),
                    &covered,
                )
            });
        let most = room.clamp(1.0, MOST_GROWTH);
        let target = if hovered != Some(image_id) {
            1.0
        } else if hover.is_pressed() {
            picture.velocity = 0.0;
            picture.factor.min(most)
        } else {
            most
        };
        let (mut factor, mut velocity) = if gradually {
            GROWTH_SPRING.advance_scalar(picture.factor, picture.velocity, target, seconds)
        } else {
            (target, 0.0)
        };
        if !(1.0..=most).contains(&factor) {
            factor = factor.clamp(1.0, most);
            velocity = 0.0;
        }
        if (factor - target).abs() < SETTLED && velocity.abs() < SETTLED {
            (factor, velocity) = (target, 0.0);
        }
        moving |= picture.factor != factor;
        (picture.factor, picture.velocity) = (factor, velocity);
        if let Some((_, transform, drawn, own_size)) = &mut loaded {
            if drawn.0 != factor {
                transform.scale = Vec3::splat(*own_size * factor);
                drawn.0 = factor;
            }
        }
        if let Some(atlas) = atlas.as_deref_mut() {
            atlas.set_hover_growth(image_id, factor);
        }
        hovered == Some(image_id) || factor != 1.0
    });
    if moving {
        commands.trigger(crate::frame_pacing::Draw);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fit_view::billboard_view_corners;
    use crate::image_loading::make_test_resident;
    use crate::test_fixtures;
    use bevy::ecs::system::RunSystemOnce;
    use bevy::math::Affine2;
    use bevy::time::TimeUpdateStrategy;
    use spatial_viewer_ui::BillboardFacingAxis;
    use std::time::Duration;

    /// Numbers from 0 to 1 that are the same every run.
    struct Numbers(u64);

    impl Numbers {
        fn next(&mut self) -> f32 {
            self.0 = self
                .0
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1);
            (self.0 >> 40) as f32 / (1u64 << 24) as f32
        }

        fn between(&mut self, low: f32, high: f32) -> f32 {
            low + (high - low) * self.next()
        }
    }

    /// Where a picture grown by `factor` is drawn on the view, corner by
    /// corner; `None` when a corner is behind the camera.
    fn on_view(
        center: Vec3,
        [across, up]: [Vec3; 2],
        factor: f32,
        tan_half: Vec2,
    ) -> Option<[Vec2; 4]> {
        let corners = [(-1.0, -1.0), (1.0, -1.0), (1.0, 1.0), (-1.0, 1.0)]
            .map(|(x, y)| center + (across * x + up * y) * factor);
        corners
            .iter()
            .all(|corner| corner.z < 0.0)
            .then(|| corners.map(|corner| corner.truncate() / (-corner.z * tan_half)))
    }

    /// All of it is on the view, and all of it beside each covered part.
    fn is_clear(corners: Option<[Vec2; 4]>, covered: &[Rect], slack: f32) -> bool {
        let Some(corners) = corners else {
            return false;
        };
        let all = |on_side: &dyn Fn(Vec2) -> bool| corners.iter().all(|&corner| on_side(corner));
        let middle = corners.iter().sum::<Vec2>() / 4.0;
        let beyond_a_side = |rect: &Rect| {
            (0..4).any(|side| {
                let from = corners[side];
                let outward = (corners[(side + 1) % 4] - from).perp().normalize();
                let outward = outward * outward.dot(from - middle).signum();
                [
                    rect.min,
                    rect.max,
                    Vec2::new(rect.min.x, rect.max.y),
                    Vec2::new(rect.max.x, rect.min.y),
                ]
                .iter()
                .all(|corner| outward.dot(corner - from) >= -slack)
            })
        };
        all(&|corner| corner.abs().max_element() <= 1.0 + slack)
            && covered.iter().all(|rect| {
                all(&|corner| corner.x <= rect.min.x + slack)
                    || all(&|corner| corner.x >= rect.max.x - slack)
                    || all(&|corner| corner.y <= rect.min.y + slack)
                    || all(&|corner| corner.y >= rect.max.y - slack)
                    || beyond_a_side(rect)
            })
    }

    #[test]
    fn a_picture_grows_as_far_as_the_first_thing_in_its_way_and_no_further() {
        let mut numbers = Numbers(7);
        let (mut stopped, mut free, mut no_room) = (0, 0, 0);
        for _ in 0..20_000 {
            let aspect =
                [5120.0 / 1440.0, 16.0 / 9.0, 1.0, 9.0 / 16.0][(numbers.next() * 3.99) as usize];
            let tan_half = Vec2::new(aspect, 1.0) * (22.5f32).to_radians().tan();
            let away = numbers.between(2.0, 40.0);
            let center = Vec3::new(
                numbers.between(-1.1, 1.1) * tan_half.x * away,
                numbers.between(-1.1, 1.1) * tan_half.y * away,
                -away,
            );
            // Turned any way, as pictures facing an axis are, and the camera
            // rolled any way.
            let turned = Quat::from_euler(
                EulerRot::ZYX,
                numbers.between(-3.0, 3.0),
                numbers.between(-1.5, 1.5),
                numbers.between(-1.5, 1.5),
            );
            let sides = [
                turned * Vec3::X * numbers.between(0.3, 2.4),
                turned * Vec3::Y * numbers.between(0.3, 2.4),
            ];
            let covered: Vec<Rect> = (0..(numbers.next() * 4.0) as usize)
                .map(|_| {
                    let corner = Vec2::new(numbers.between(-1.0, 0.8), numbers.between(-1.0, 0.8));
                    Rect::from_corners(corner, corner + Vec2::splat(numbers.between(0.05, 0.5)))
                })
                .collect();
            let room = room_to_grow(center, sides[0], sides[1], tan_half, &covered);
            let clear =
                |factor, slack| is_clear(on_view(center, sides, factor, tan_half), &covered, slack);
            if room < 1.0 {
                assert!(!clear(1.0, -1e-3), "it had room: {room}");
                no_room += 1;
                continue;
            }
            let grown = room.min(MOST_GROWTH);
            assert!(clear(grown, 1e-3), "{grown} is past what is in the way");
            if room < MOST_GROWTH {
                assert!(!clear(grown * 1.01, -1e-4), "it stopped short at {grown}");
                stopped += 1;
            } else {
                free += 1;
            }
        }
        assert!(
            stopped > 300 && free > 1000 && no_room > 1000,
            "{stopped} {free} {no_room}"
        );
    }

    /// The atlas fixture's.
    const ID: usize = 1;

    /// A scene with one square picture, hovered, shown by a loaded billboard,
    /// an atlas tile or both, and a camera of a 16:9 view.
    fn growing_app(loaded: bool, atlas: bool) -> (App, Entity) {
        let point = test_fixtures::point_with(ID, Vec3::new(3.0, -2.0, 1.0), |point| {
            point.source_size = Some(UVec2::splat(1024));
        });
        let mut app =
            test_fixtures::scene_app_with(test_fixtures::scene_with_points(vec![point.clone()]));
        app.insert_resource(TimeUpdateStrategy::ManualDuration(Duration::from_micros(
            16_667,
        )))
        .insert_resource(BillboardWorldSize(crate::BILLBOARD_WORLD_SIZE))
        .add_systems(Update, grow_hovered_pictures);
        if atlas {
            app.insert_resource(BaseBillboardAtlas::showing_picture_at(
                point.position,
                crate::BILLBOARD_WORLD_SIZE,
                false,
            ));
        }
        if loaded {
            make_test_resident(app.world_mut(), point);
        }
        let camera = test_fixtures::camera_at(Transform::from_xyz(3.0, -2.0, 31.0))
            .with_perspective(PerspectiveProjection {
                aspect_ratio: 16.0 / 9.0,
                ..default()
            })
            .spawn(app.world_mut());
        hover(&mut app, Some(ID));
        // The first update takes no time.
        app.update();
        (app, camera)
    }

    fn hover(app: &mut App, image_id: Option<usize>) {
        app.world_mut()
            .resource_mut::<BillboardHover>()
            .hover_for_test(image_id);
    }

    fn drawn_factor(app: &App) -> f32 {
        app.world().resource::<HoverGrowth>().factor(ID)
    }

    /// How far from the middle of the view the picture reaches, at 1 as far as
    /// the edge.
    fn furthest_reach(app: &App, camera: Entity) -> f32 {
        let world = app.world();
        let center = world.resource::<ExplorerScene>().image_points[0].position;
        let pose = world.get::<Transform>(camera).unwrap();
        let half = Vec2::splat(crate::BILLBOARD_WORLD_SIZE * 0.5 * drawn_factor(app));
        let tan = (std::f32::consts::FRAC_PI_4 * 0.5).tan();
        billboard_view_corners(center, pose.rotation, half)
            .map(|corner| {
                let local = pose.rotation.inverse() * (corner - pose.translation);
                let reach = local.truncate().abs() / (-local.z * tan * Vec2::new(16.0 / 9.0, 1.0));
                reach.max_element()
            })
            .into_iter()
            .fold(0.0, f32::max)
    }

    #[test]
    fn growth_never_leaves_the_view_or_jumps_while_the_camera_flies_up_to_a_picture() {
        for (loaded, atlas) in [(true, false), (false, true), (true, true)] {
            let (mut app, camera) = growing_app(loaded, atlas);
            let mut factor = 1.0;
            let mut most = 1.0f32;
            // From far away until the picture alone is larger than the view.
            for step in 0..240 {
                app.world_mut()
                    .get_mut::<Transform>(camera)
                    .unwrap()
                    .translation
                    .z = 31.0 - step as f32 * 0.108;
                app.update();
                let next = drawn_factor(&app);
                assert!((1.0..=MOST_GROWTH).contains(&next), "{next}");
                assert!((next - factor).abs() < 0.03, "{factor} jumped to {next}");
                assert!(
                    next == 1.0 || furthest_reach(&app, camera) <= 1.0 + 1e-3,
                    "{next} reaches out of the view"
                );
                (factor, most) = (next, most.max(next));
                // Whatever shows it draws it that large.
                let world = app.world_mut();
                for (growth, transform) in
                    world.query::<(&BillboardGrowth, &Transform)>().iter(world)
                {
                    assert_eq!(growth.factor(), next);
                    assert!((transform.scale.x - next).abs() < 1e-5);
                }
                if let Some(atlas) = app.world().get_resource::<BaseBillboardAtlas>() {
                    assert!((atlas.drawn_scale_for_test(ID) - next).abs() < 1e-3);
                }
            }
            assert_eq!(most, MOST_GROWTH);
            assert_eq!(factor, 1.0, "a picture larger than the view does not grow");
        }
    }

    #[test]
    fn a_loaded_picture_takes_over_the_growth_of_its_tile() {
        let (mut app, _) = growing_app(false, true);
        for _ in 0..6 {
            app.update();
        }
        let before = drawn_factor(&app);
        assert!(before > 1.02 && before < MOST_GROWTH, "{before}");
        let point = app.world().resource::<ExplorerScene>().image_points[0].clone();
        let (loaded, _) = make_test_resident(app.world_mut(), point);
        app.update();
        let scale = app.world().get::<Transform>(loaded).unwrap().scale.x;
        assert_eq!(scale, drawn_factor(&app));
        assert!(
            scale >= before && scale - before < 0.03,
            "{before} to {scale}"
        );
    }

    #[test]
    fn a_picture_that_is_pressed_waits_to_grow_until_it_is_let_go() {
        use crate::scene_pointer::PointerTarget;

        let (mut app, _) = growing_app(true, false);
        test_fixtures::advance_frames(&mut app, 4);
        let pressed_at = drawn_factor(&app);
        assert!(pressed_at > 1.0 && pressed_at < MOST_GROWTH, "{pressed_at}");
        let mut pointer = ScenePointer::default();
        pointer.hold_for_test(PointerTarget::Picture(ID), false, None);
        app.insert_resource(pointer);
        test_fixtures::advance_frames(&mut app, 30);
        assert_eq!(drawn_factor(&app), pressed_at);
        app.insert_resource(ScenePointer::default());
        test_fixtures::advance_frames(&mut app, 60);
        assert_eq!(drawn_factor(&app), MOST_GROWTH);
    }

    #[test]
    fn a_picture_shrinks_back_and_is_then_forgotten() {
        let (mut app, _) = growing_app(true, false);
        for _ in 0..60 {
            app.update();
        }
        assert_eq!(drawn_factor(&app), MOST_GROWTH);
        hover(&mut app, None);
        app.update();
        let first = drawn_factor(&app);
        assert!(first < MOST_GROWTH && first > 1.0, "{first}");
        for _ in 0..60 {
            app.update();
            assert!(drawn_factor(&app) >= 1.0);
        }
        assert_eq!(app.world().resource::<HoverGrowth>().pictures().count(), 0);
        let world = app.world_mut();
        let transform = world
            .query_filtered::<&Transform, With<MediaBillboard>>()
            .single(world)
            .unwrap();
        assert_eq!(transform.scale, Vec3::ONE);
    }

    #[test]
    fn the_viewer_draws_at_full_rate_while_a_picture_grows_and_then_rests() {
        use bevy::winit::{UpdateMode, WinitSettings};

        let (mut app, _) = growing_app(true, true);
        app.add_plugins(crate::frame_pacing::schedule_frames);
        for hovered in [None, Some(ID), None] {
            hover(&mut app, hovered);
            app.update();
            let settings = app.world().resource::<WinitSettings>();
            assert_eq!(settings.focused_mode, UpdateMode::Continuous, "{hovered:?}");
            for _ in 0..90 {
                app.update();
            }
            let settings = app.world().resource::<WinitSettings>();
            assert!(
                matches!(settings.focused_mode, UpdateMode::Reactive { .. }),
                "{hovered:?}"
            );
        }
    }

    #[test]
    fn only_the_hovered_picture_is_as_large_for_the_pointer_as_it_is_drawn() {
        let size = crate::BILLBOARD_WORLD_SIZE;
        let grown_by = 1.1;
        // Between the picture's own edge and the one it is drawn with.
        let origin = Vec3::new(size * 0.5 * 1.05, 0.0, 10.0);
        let camera = GlobalTransform::from_xyz(0.0, 0.0, 10.0);

        let mut atlas = BaseBillboardAtlas::showing_picture_at(Vec3::ZERO, size, false);
        atlas.set_hover_growth(ID, grown_by);
        let mut app = test_fixtures::scene_app();
        let point = test_fixtures::point_with(ID, Vec3::ZERO, |point| {
            point.source_size = Some(UVec2::splat(1024));
        });
        let (loaded, _) = make_test_resident(app.world_mut(), point);
        app.world_mut().entity_mut(loaded).insert((
            Visibility::Inherited,
            GlobalTransform::from_scale(Vec3::splat(grown_by)),
        ));
        for (hovered, hit) in [(true, true), (false, false)] {
            let growth = HoverGrowth::grown(ID, grown_by, hovered);
            let on_tile = atlas.nearest_hit(
                origin,
                Vec3::NEG_Z,
                &camera,
                BillboardFacingAxis::All,
                0.0,
                &crate::point_cloud::ViewBounds::default(),
                Some(&growth),
            );
            assert_eq!(on_tile.is_some(), hit);
            let on_loaded = app
                .world_mut()
                .run_system_once(
                    move |billboards: Query<(&MediaBillboard, &GlobalTransform, &Visibility)>| {
                        let hit = crate::scene_pointer::nearest_picture_hit(
                            origin,
                            Vec3::NEG_Z,
                            size,
                            &billboards,
                            None,
                            Some(&growth),
                        );
                        hit.is_some()
                    },
                )
                .unwrap();
            assert_eq!(on_loaded, hit);
        }
    }

    #[test]
    fn a_loaded_picture_that_did_not_turn_with_the_camera_stays_on_the_view() {
        let (mut app, camera) = growing_app(true, false);
        // Room to grow by 7%, for one that is level with the view.
        let half = crate::BILLBOARD_WORLD_SIZE * 0.5;
        let tan = (std::f32::consts::FRAC_PI_4 * 0.5).tan();
        let away = half * 1.07 / tan;
        app.world_mut()
            .get_mut::<Transform>(camera)
            .unwrap()
            .translation
            .z = 1.0 + away;
        let world = app.world_mut();
        let mut pictures = world.query_filtered::<&mut Transform, With<MediaBillboard>>();
        // Too little for `face_billboards_to_camera` to turn it back.
        pictures.single_mut(world).unwrap().rotation = Quat::from_rotation_z(0.4f32.to_radians());
        test_fixtures::advance_frames(&mut app, 60);
        assert!(drawn_factor(&app) > 1.05, "{}", drawn_factor(&app));
        let world = app.world_mut();
        let drawn = *pictures.single(world).unwrap();
        let top = drawn.transform_point(Vec3::new(half, half, 0.0)) - drawn.translation;
        let reach = top.y / (away * tan);
        assert!((0.999..1.0001).contains(&reach), "{reach}");
    }

    #[test]
    fn a_panel_drawn_smaller_than_its_layout_covers_only_what_it_is_drawn_on() {
        let mut app = test_fixtures::scene_app();
        let window = UVec2::new(1000, 500);
        test_fixtures::spawn_primary_window(app.world_mut(), window, None);
        let drawer =
            Affine2::from_scale_angle_translation(Vec2::splat(0.5), 0.0, Vec2::new(100.0, 125.0));
        app.world_mut().spawn(HudPanels).with_child((
            Interaction::None,
            ComputedNode {
                size: Vec2::new(400.0, 500.0),
                ..default()
            },
            UiGlobalTransform::from(drawer),
            InheritedVisibility::VISIBLE,
        ));
        let covered = app
            .world_mut()
            .run_system_once(|covered: CoveredView| covered.rects())
            .unwrap();
        // The left fifth of the window, and the upper half of it.
        assert_eq!(covered[0], Rect::new(-1.0, 0.0, -0.6, 1.0));
    }

    #[test]
    fn what_a_list_has_scrolled_away_covers_nothing() {
        let mut app = test_fixtures::scene_app();
        let window = UVec2::new(1000, 500);
        test_fixtures::spawn_primary_window(app.world_mut(), window, None);
        // The list shows the left fifth of the window's upper half: half a
        // row at its end, and nothing of the next.
        let list = Rect::new(0.0, 0.0, 200.0, 250.0);
        app.world_mut().spawn(HudPanels).with_children(|rows| {
            for middle in [250.0, 350.0] {
                rows.spawn((
                    Interaction::None,
                    ComputedNode {
                        size: Vec2::new(200.0, 100.0),
                        ..default()
                    },
                    UiGlobalTransform::from(Affine2::from_translation(Vec2::new(100.0, middle))),
                    InheritedVisibility::VISIBLE,
                    CalculatedClip { clip: list },
                ));
            }
        });
        let covered = app
            .world_mut()
            .run_system_once(|covered: CoveredView| covered.rects())
            .unwrap();
        let gizmo = usize::from(hud_gizmo_rect(window.as_vec2()).is_some());
        assert_eq!(covered.len(), 1 + gizmo);
        let half_a_row = Rect::new(-1.0, 0.0, -0.6, 0.2);
        assert!(
            covered[0].min.abs_diff_eq(half_a_row.min, 1e-5),
            "{covered:?}"
        );
        assert!(
            covered[0].max.abs_diff_eq(half_a_row.max, 1e-5),
            "{covered:?}"
        );
    }
}
