//! What the scene itself offers the pointer: every [`PointerSurface`], and
//! the catalog's pictures and folders.

use std::cmp::Ordering;

use bevy::prelude::*;

use super::{PointerHit, PointerLayer, PointerOffers, PointerSurface, PointerTarget, Region};
use crate::base_atlas::BasePickContext;
use crate::folder_labels::{FolderHandleKind, FolderHandles};
use crate::hover_growth::HoverGrowth;
use crate::image_loading::MediaBillboard;
use crate::image_morph::ImageMorph;
use crate::manual_spacing::ImagePointIndex;
use crate::video_controls::{ray_plane_hit, ray_rect_hit};
use crate::{ExplorerScene, FlyCamera};

pub(super) fn offer_surfaces(
    mut offers: ResMut<PointerOffers>,
    surfaces: Query<(
        Entity,
        &PointerSurface,
        &GlobalTransform,
        &InheritedVisibility,
    )>,
) {
    offers.keep_held(|held| match held {
        PointerTarget::Surface(entity) => surfaces
            .get(*entity)
            .is_ok_and(|(_, surface, _, visibility)| visibility.get() && !surface.is_empty()),
        _ => false,
    });
    let Some((origin, direction)) = offers.ray() else {
        return;
    };
    for (entity, surface, pose, visibility) in &surfaces {
        if !visibility.get() || surface.is_empty() {
            continue;
        }
        let Some(local) = ray_plane_hit(origin, direction, pose) else {
            continue;
        };
        let Some(region) = surface.region_at(local) else {
            continue;
        };
        let point = pose.transform_point(local.extend(0.0));
        offers.offer(
            PointerLayer::Scene,
            PointerHit {
                target: PointerTarget::Surface(entity),
                region,
                distance: point.distance(origin),
                point,
                local,
            },
        );
    }
}

/// Offers the nearest picture, whatever shows it, the nearest folder's tag or
/// close icon, and the closed cube there. (The first of a folder's own wins
/// where they touch.)
pub(crate) fn offer_catalog(
    mut offers: ResMut<PointerOffers>,
    scene: Option<Res<ExplorerScene>>,
    index: Option<Res<ImagePointIndex>>,
    morph: Option<Res<ImageMorph>>,
    handles: Option<Res<FolderHandles>>,
    simulation: Option<Res<crate::scenery::Simulation>>,
    pictures: BasePickContext,
    camera: Query<&GlobalTransform, With<FlyCamera>>,
    billboards: Query<(&MediaBillboard, &GlobalTransform, &Visibility)>,
) {
    let Some(scene) = scene else {
        return;
    };
    // Folders cannot be seen while a morph has their images.
    let shows_folders = !morph.as_ref().is_some_and(|morph| morph.is_displacing());
    offers.keep_held(|held| match held {
        PointerTarget::Picture(image_id) => {
            (index.as_ref()).is_some_and(|index| index.get(*image_id).is_some())
        }
        PointerTarget::Folder(key) => {
            shows_folders && scene.folders.get(key).is_some_and(|folder| folder.visible)
        }
        _ => false,
    });
    let (Some((origin, direction)), Ok(camera)) = (offers.ray(), camera.single()) else {
        return;
    };
    let mut offer = |target, region, distance: f32| {
        offers.offer(
            PointerLayer::Scene,
            PointerHit {
                target,
                region,
                distance,
                point: origin + direction * distance,
                local: Vec2::ZERO,
            },
        );
    };
    let picture = pictures.nearest_shown_picture(
        origin,
        direction,
        camera,
        scene.billboard_world_size,
        &billboards,
        morph.as_deref(),
    );
    if let Some(hit) = picture {
        offer(
            PointerTarget::Picture(hit.image_id),
            Region::Content,
            hit.distance,
        );
    }
    if let Some(handle) = handles.and_then(|handles| handles.hit(origin, direction)) {
        let region = match handle.kind {
            FolderHandleKind::Label => Region::Handle,
            FolderHandleKind::Close => Region::Control,
        };
        offer(PointerTarget::Folder(handle.key), region, handle.distance);
    }
    if !shows_folders {
        return;
    }
    let folder = scene.folders.pressed_folder_at(
        origin,
        direction,
        picture.map(|hit| (hit.image_id, hit.distance)),
        |folder| {
            simulation
                .as_deref()
                .and_then(|simulation| simulation.folder_position(&scene, &folder.key))
                .unwrap_or(folder.center)
        },
    );
    if let Some((key, distance)) = folder {
        offer(
            PointerTarget::Folder(key.clone()),
            Region::Content,
            distance,
        );
    }
}

/// A ray landing on a picture.
#[derive(Clone, Copy, Debug)]
pub(crate) struct BillboardHit {
    pub(crate) image_id: usize,
    /// World distance from the ray's origin.
    pub(crate) distance: f32,
}

impl BillboardHit {
    /// Nearest first, and at the same distance in the order of
    /// [`PointerTarget`].
    pub(crate) fn order(&self, other: &Self) -> Ordering {
        let by_distance = self.distance.total_cmp(&other.distance);
        by_distance.then(self.image_id.cmp(&other.image_id))
    }
}

/// Nearest visible billboard (image or video) whose picture is under the
/// ray. The see-through letterbox padding around a picture is not part of
/// it, so it neither takes the pointer nor shields what lies behind. With
/// `growth`, only the hovered one is as large as it is drawn.
fn nearest_billboard_hit(
    ray_origin: Vec3,
    ray_direction: Vec3,
    billboard_size: f32,
    billboards: &Query<(&MediaBillboard, &GlobalTransform, &Visibility)>,
    growth: Option<&HoverGrowth>,
) -> Option<BillboardHit> {
    billboards
        .iter()
        .filter(|(_, _, visibility)| **visibility != Visibility::Hidden)
        .filter_map(|(billboard, transform, _)| {
            let reach = growth.map_or(1.0, |growth| growth.reach_of_drawn(billboard.image_id));
            let half_extents = billboard.content_half_extents(billboard_size) * reach;
            let (distance, _) = ray_rect_hit(ray_origin, ray_direction, transform, half_extents)?;
            Some(BillboardHit {
                image_id: billboard.image_id,
                distance,
            })
        })
        .min_by(BillboardHit::order)
}

/// As [`nearest_billboard_hit`], but among all items while a morph shows them,
/// loaded or not.
pub(crate) fn nearest_picture_hit(
    ray_origin: Vec3,
    ray_direction: Vec3,
    billboard_size: f32,
    billboards: &Query<(&MediaBillboard, &GlobalTransform, &Visibility)>,
    morph: Option<&ImageMorph>,
    growth: Option<&HoverGrowth>,
) -> Option<BillboardHit> {
    let loaded = nearest_billboard_hit(
        ray_origin,
        ray_direction,
        billboard_size,
        billboards,
        growth,
    );
    let morphed = morph.and_then(|morph| morph.nearest_hit(ray_origin, ray_direction, growth));
    [loaded, morphed]
        .into_iter()
        .flatten()
        .min_by(BillboardHit::order)
}
