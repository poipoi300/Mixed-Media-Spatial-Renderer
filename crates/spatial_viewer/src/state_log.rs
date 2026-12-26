//! A read-only account of what the viewer shows, for scripted runs.
//!
//! `--state-log FILE` writes one JSON line per frame: its number, and every
//! section (camera, pointer, selection, ...) that changed since the line
//! before it. A reader keeps the last value of each section. Nothing is ever
//! read back, so a script acts on the viewer only the way a person does,
//! through its window. `docs/scene_driver.md` describes the sections.
//!
//! World things are reported under the names a scene file uses, with their
//! corners in logical window pixels, so a script aims at "the Discover
//! panel's bar" and not at a pixel.

use std::collections::BTreeMap;
use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::Path;

use anyhow::{Context, Result};
use bevy::diagnostic::FrameCount;
use bevy::ecs::system::SystemParam;
use bevy::prelude::*;
use bevy::ui::{CalculatedClip, ComputedUiTargetCamera, UiGlobalTransform};
use bevy::window::PrimaryWindow;
use serde_json::{json, Value};
use spatial_viewer_ui::discovery_panel::review::{ReviewTileSlot, ReviewTileThumbImage};
use spatial_viewer_ui::discovery_panel::{OriginalLoadStatus, PreviewTextureBank};
use spatial_viewer_ui::{
    BillboardFacingAxis, BillboardFacingSettings, BillboardStats, DiscoverInWorld, InterfaceScale,
    PauseMenuState, SearchControls, TextEntry, TextEntryTarget, UiInputCapture, ViewerUiButton,
    WindowKeyboardFocus,
};

use crate::base_atlas::BaseBillboardAtlas;
use crate::camera_look::LookAngles;
use crate::catalog_load::InitialPlayerPlacement;
use crate::discover_world::{DiscoverGalleryBillboard, DiscoverGallerySurface, DiscoverUiCamera};
use crate::fit_view::{billboard_view_corners, CameraFlight};
use crate::folder_labels::{FolderHandleKind, FolderHandles};
use crate::folders::FolderKey;
use crate::image_loading::{billboard_rotation, content_half_extents, MediaBillboard};
use crate::image_morph::ImageMorph;
use crate::live_windows::LiveWindow;
use crate::manual_spacing::{SelectionState, TranslateGizmoRoot};
use crate::scene_obstacles::box_faces;
use crate::scene_pointer::{PointerOwner, PointerSurface, PointerTarget, Region, ScenePointer};
use crate::video_controls::{VideoControlsOwner, VideoControlsState};
use crate::video_stream::VideoPlaybackState;
use crate::video_strip::VideoStripRoot;
use crate::video_strip_layout::StripLayout;
use crate::{ExplorerScene, FlyCamera};

/// Pictures and folders reported each frame: the nearest ones in view. The
/// rest are only counted, which keeps a large catalog's log readable.
const MAX_LISTED: usize = 64;

/// The open log and what it last said, by section.
#[derive(Resource)]
pub(crate) struct StateLog {
    file: BufWriter<File>,
    last: BTreeMap<&'static str, Value>,
}

impl StateLog {
    pub(crate) fn create(path: &Path) -> Result<Self> {
        let file = File::create(path)
            .with_context(|| format!("Failed to create the state log {}", path.display()))?;
        Ok(Self {
            file: BufWriter::new(file),
            last: BTreeMap::new(),
        })
    }

    /// Writes the frame's line: what of `sections` is not as last written.
    fn write(
        &mut self,
        frame: u32,
        seconds: f64,
        sections: impl IntoIterator<Item = (&'static str, Value)>,
    ) -> std::io::Result<()> {
        let mut line = serde_json::Map::new();
        line.insert("frame".into(), json!(frame));
        line.insert("time".into(), json!((seconds * 1e4).round() / 1e4));
        for (section, value) in sections {
            if self.last.get(section) != Some(&value) {
                line.insert(section.into(), value.clone());
                self.last.insert(section, value);
            }
        }
        serde_json::to_writer(&mut self.file, &line)?;
        self.file.write_all(b"\n")?;
        // A reader follows the file while the viewer runs.
        self.file.flush()
    }
}

/// Something in the world a script can aim at.
struct Thing {
    /// `picture`, `folder`, `window-bar`, ...
    kind: &'static str,
    /// Which one, or nothing when there is only one of its kind.
    of: String,
    /// The quads it is drawn as: one, or a box's six sides.
    faces: Vec<[Vec3; 4]>,
}

impl Thing {
    fn quad(kind: &'static str, of: impl Into<String>, corners: [Vec3; 4]) -> Self {
        Self {
            kind,
            of: of.into(),
            faces: vec![corners],
        }
    }

    fn name(&self) -> String {
        if self.of.is_empty() {
            self.kind.to_owned()
        } else {
            format!("{}:{}", self.kind, self.of)
        }
    }

    fn center(&self) -> Vec3 {
        let corners = self.faces.iter().flatten();
        corners.sum::<Vec3>() / (self.faces.len() * 4) as f32
    }

    /// How far along the ray its nearest side is.
    fn hit(&self, origin: Vec3, direction: Vec3) -> Option<f32> {
        self.faces
            .iter()
            .filter_map(|face| quad_hit(face, origin, direction))
            .min_by(f32::total_cmp)
    }
}

/// How far along the ray a parallelogram is, given its corners in order.
fn quad_hit(corners: &[Vec3; 4], origin: Vec3, direction: Vec3) -> Option<f32> {
    let [corner, right, _, left] = *corners;
    let (across, up) = (right - corner, left - corner);
    let normal = across.cross(up);
    let toward = normal.dot(direction);
    if toward.abs() <= f32::EPSILON * normal.length() {
        return None;
    }
    let distance = normal.dot(corner - origin) / toward;
    let offset = origin + direction * distance - corner;
    let span = normal.length_squared();
    let along_across = offset.cross(up).dot(normal) / span;
    let along_up = across.cross(offset).dot(normal) / span;
    (distance > 0.0 && (0.0..=1.0).contains(&along_across) && (0.0..=1.0).contains(&along_up))
        .then_some(distance)
}

/// The corners of a rectangle in a pose's XY plane, from the top left
/// clockwise as its front is seen.
fn placed_rect(pose: &GlobalTransform, rect: Rect) -> [Vec3; 4] {
    let Rect { min, max } = rect;
    [
        (min.x, max.y),
        (max.x, max.y),
        (max.x, min.y),
        (min.x, min.y),
    ]
    .map(|(x, y)| pose.transform_point(Vec3::new(x, y, 0.0)))
}

/// Projects world points to the desktop's pixels in the window, which are what
/// a script points with, whatever the size of the interface.
#[derive(Clone, Copy)]
struct Lens<'a> {
    /// The window's size.
    size: Vec2,
    /// How many of those pixels an interface pixel is.
    ui: f32,
    camera: &'a Camera,
    pose: &'a GlobalTransform,
}

impl Lens<'_> {
    /// Nothing for a point behind the camera.
    fn pixel(&self, point: Vec3) -> Option<Vec2> {
        let viewport = self.camera.logical_viewport_size()?;
        let pixel = self.camera.world_to_viewport(self.pose, point).ok()?;
        Some(pixel / viewport * self.size)
    }

    /// The corners on screen: a quad's own, or the box around several sides.
    /// Nothing when any of it is behind the camera.
    fn outline(&self, thing: &Thing) -> Option<[Vec2; 4]> {
        let pixels = thing
            .faces
            .iter()
            .flatten()
            .map(|corner| self.pixel(*corner))
            .collect::<Option<Vec<_>>>()?;
        if let Ok(quad) = <[Vec2; 4]>::try_from(pixels.as_slice()) {
            return Some(quad);
        }
        let low = pixels.iter().copied().reduce(Vec2::min)?;
        let high = pixels.iter().copied().reduce(Vec2::max)?;
        Some([
            low,
            Vec2::new(high.x, low.y),
            high,
            Vec2::new(low.x, high.y),
        ])
    }

    /// Whether any part of the window may show it.
    fn shows(&self, outline: &[Vec2; 4]) -> bool {
        let low = outline
            .iter()
            .copied()
            .reduce(Vec2::min)
            .unwrap_or_default();
        let high = outline
            .iter()
            .copied()
            .reduce(Vec2::max)
            .unwrap_or_default();
        high.cmpgt(Vec2::ZERO).all() && low.cmplt(self.size).all()
    }
}

fn rounded(value: f32, steps: f64) -> f64 {
    // Adding zero turns -0 into 0, which would otherwise count as a change.
    (f64::from(value) * steps).round() / steps + 0.0
}

fn point(value: Vec3) -> Value {
    json!(value.to_array().map(|part| rounded(part, 1e4)))
}

fn pixel(value: Vec2) -> Value {
    json!(value.to_array().map(|part| rounded(part, 10.0)))
}

/// A file's own name, which is how a scene file names a picture.
fn file_name(path: &str) -> String {
    path.rsplit(['/', '\\']).next().unwrap_or(path).to_owned()
}

/// Catalog items and what the pointer rests on.
#[derive(SystemParam)]
pub(crate) struct CatalogView<'w, 's> {
    scene: Res<'w, ExplorerScene>,
    morph: Res<'w, ImageMorph>,
    facing: Res<'w, BillboardFacingSettings>,
    placement: Res<'w, InitialPlayerPlacement>,
    flight: Res<'w, CameraFlight>,
    stats: Res<'w, BillboardStats>,
    handles: Res<'w, FolderHandles>,
    selection: Res<'w, SelectionState>,
    videos: Res<'w, VideoControlsState>,
    playback: Res<'w, VideoPlaybackState>,
    small_tiles: Res<'w, BaseBillboardAtlas>,
    loaded: Query<
        'w,
        's,
        (
            &'static MediaBillboard,
            &'static GlobalTransform,
            &'static Visibility,
        ),
    >,
}

impl CatalogView<'_, '_> {
    fn name_of(&self, image_id: usize) -> Option<String> {
        let mut points = self.scene.image_points.iter();
        points
            .find(|point| point.image_id == image_id)
            .map(|point| file_name(&point.path))
    }

    /// The pictures in view, nearest first, how many there are, and how many
    /// of them have no texture yet.
    ///
    /// The loader's own count is an estimate in a large catalog, too rough to
    /// wait on.
    fn pictures(&self, lens: Lens) -> (Vec<Thing>, usize, usize) {
        let cube = self.scene.billboard_world_size;
        let camera = lens.pose.compute_transform();
        let loaded: BTreeMap<usize, _> = self
            .loaded
            .iter()
            .filter(|(_, _, visibility)| **visibility != Visibility::Hidden)
            .map(|(picture, pose, _)| (picture.image_id, (picture, pose)))
            .collect();
        let mut missing = 0;
        let mut shown: Vec<(f32, Thing)> = self
            .scene
            .image_points
            .iter()
            .filter_map(|point| {
                let corners = match loaded.get(&point.image_id) {
                    Some((picture, pose)) => {
                        let half = picture.content_half_extents(cube);
                        placed_rect(pose, Rect::from_center_half_size(Vec2::ZERO, half))
                    }
                    None => {
                        let center = if self.morph.is_displacing() {
                            self.morph.place_of(point)
                        } else {
                            point.position
                        };
                        // Cheap, and most of a large catalog ends here.
                        let ahead = (center - camera.translation).dot(*camera.forward());
                        if ahead <= 0.0 {
                            return None;
                        }
                        let axis: BillboardFacingAxis = self.facing.axis;
                        let rotation = billboard_rotation(
                            (camera.translation - center).normalize_or(*camera.back()),
                            *camera.back(),
                            *camera.up(),
                            axis,
                        );
                        let half = content_half_extents(point.source_size, cube) * point.scale;
                        let [a, b, c, d] = billboard_view_corners(center, rotation, half);
                        [d, c, b, a]
                    }
                };
                let thing = Thing::quad("picture", file_name(&point.path), corners);
                let outline = lens.outline(&thing)?;
                if !lens.shows(&outline) {
                    return None;
                }
                let textured = loaded.contains_key(&point.image_id)
                    || self.small_tiles.has_any_tile(point.image_id);
                missing += usize::from(!textured);
                Some((thing.center().distance(camera.translation), thing))
            })
            .collect();
        let count = shown.len();
        shown.sort_by(|(left, _), (right, _)| left.total_cmp(right));
        shown.truncate(MAX_LISTED);
        let nearest = shown.into_iter().map(|(_, thing)| thing).collect();
        (nearest, count, missing)
    }

    fn folders(&self) -> impl Iterator<Item = Thing> + '_ {
        let boxes = self
            .scene
            .folders
            .folders
            .iter()
            .filter(|folder| folder.visible && !folder.open)
            .map(|folder| Thing {
                kind: "folder",
                of: folder.name(),
                faces: box_faces(folder.center, folder.size * 0.5).to_vec(),
            });
        let handles = self.handles.quads().filter_map(|(key, kind, corners)| {
            let kind = match kind {
                FolderHandleKind::Label => "folder-tag",
                FolderHandleKind::Close => "folder-close",
            };
            let folder = self.scene.folders.get(key)?;
            Some(Thing::quad(kind, folder.name(), corners))
        });
        boxes.chain(handles)
    }

    fn selection(&self) -> Value {
        let mut pictures: Vec<_> = self
            .selection
            .selected()
            .take(MAX_LISTED)
            .filter_map(|image_id| self.name_of(image_id))
            .collect();
        pictures.sort_unstable();
        let mut folders: Vec<_> = self
            .selection
            .selected_folders()
            .filter_map(|key| self.scene.folders.get(key))
            .map(|folder| folder.name())
            .collect();
        folders.sort_unstable();
        json!({
            "count": self.selection.selected().len(),
            "pictures": pictures,
            "folders": folders,
            "surfaces": self.selection.selected_placeables().count(),
            "dragging": self.selection.drag_active(),
        })
    }

    fn open_folders(&self) -> Vec<String> {
        let folders = self.scene.folders.folders.iter();
        folders
            .filter(|folder| folder.visible && folder.open)
            .map(|folder| folder.name())
            .collect()
    }

    /// `current` while a video's picture is the one for its clock: a jump
    /// moves the clock at once, and its picture has to be decoded first.
    fn playing(&self) -> Value {
        let mut videos: Vec<_> = self
            .loaded
            .iter()
            .filter(|(picture, _, _)| picture.is_video)
            .filter_map(|(picture, _, _)| {
                let clock = self.videos.clock(picture.image_id)?;
                Some((
                    file_name(&picture.path),
                    json!({
                        "seconds": rounded(clock.time_seconds(), 1e3),
                        "playing": self.videos.clock_advancing(picture.image_id),
                        "current": self
                            .playback
                            .shows_frame_at(picture.image_id, clock.time_seconds()),
                    }),
                ))
            })
            .collect();
        videos.sort_by(|left, right| left.0.cmp(&right.0));
        Value::Object(videos.into_iter().collect())
    }

    /// `missing` counts what is in view without its texture; `quiet` once none
    /// is and nothing more is on its way, also for what is out of view.
    fn loading(&self, in_view: usize, missing: usize) -> Value {
        let stats = &self.stats;
        let loader_quiet = crate::benchmark::loader_quiet(stats);
        json!({
            "items": self.scene.projection.total,
            "in_view": in_view,
            "placed": self.placement.settled(),
            "loaded": stats.loaded,
            "failed": stats.failed,
            "missing": missing,
            "quiet": loader_quiet
                && missing == 0
                && stats.schedulable_pending == 0
                && stats.visible_textured >= stats.visible_billboards,
        })
    }
}

type Surface<'a> = (
    Entity,
    &'a PointerSurface,
    &'a GlobalTransform,
    &'a InheritedVisibility,
    Option<&'a LiveWindow>,
    Has<DiscoverGalleryBillboard>,
    Option<(&'a VideoStripRoot, &'a StripLayout, &'a VideoControlsOwner)>,
    Option<&'a Name>,
);

/// Things in the world that are not catalog items: whatever the pointer can be
/// on by its [`PointerSurface`].
#[derive(SystemParam)]
pub(crate) struct WorldSurfaces<'w, 's> {
    surfaces: Query<'w, 's, Surface<'static>>,
    gallery: Query<'w, 's, &'static GlobalTransform, With<DiscoverGallerySurface>>,
    gizmo_root: Query<'w, 's, &'static GlobalTransform, With<TranslateGizmoRoot>>,
}

/// A region of a surface that has a name.
struct NamedRegion {
    surface: Entity,
    region: Region,
    /// In the surface's own plane.
    area: Rect,
    /// Its place among the surface's regions, topmost first.
    order: usize,
    thing: Thing,
}

/// `top-left`, `right` and so on.
fn side_name(side: IVec2) -> String {
    let up = [(1, "top"), (-1, "bottom")].map(|(y, name)| (side.y == y).then_some(name));
    let across = [(-1, "left"), (1, "right")].map(|(x, name)| (side.x == x).then_some(name));
    let parts: Vec<_> = up.into_iter().chain(across).flatten().collect();
    parts.join("-")
}

impl WorldSurfaces<'_, '_> {
    fn regions(&self, catalog: &CatalogView) -> Vec<NamedRegion> {
        let mut named = Vec::new();
        for (entity, surface, pose, visibility, window, gallery, strip, name) in &self.surfaces {
            if !visibility.get() {
                continue;
            }
            // What it is, by the kinds of its content or button, its handles in
            // their order, and its edges.
            let (content, handles, edge, of) =
                if let Some(window) = window {
                    let title = window.title().to_owned();
                    ("window", ["window-bar"; 2], "window-edge", title)
                } else if gallery {
                    let bar = ["discover-bar"; 2];
                    ("discover", bar, "discover-edge", String::new())
                } else if let Some((strip, layout, owner)) = strip {
                    let video = match owner {
                        VideoControlsOwner::Billboard(image_id) => catalog.name_of(*image_id),
                        VideoControlsOwner::Morph => Some("morph".to_owned()),
                    };
                    let video = video.unwrap_or_default();
                    // Its one surface leaves its controls apart to the strip.
                    named.extend(strip.controls(layout).enumerate().map(
                        |(order, (part, area))| {
                            let of = format!("{video}/{part:?}");
                            NamedRegion {
                                surface: entity,
                                region: Region::Control,
                                area,
                                order,
                                thing: Thing::quad("strip", of, placed_rect(pose, area)),
                            }
                        },
                    ));
                    continue;
                } else if let Some(card) = name.and_then(|name| name.strip_prefix("discover card "))
                {
                    // Its picture moves it too.
                    let handles = ["card", "card-bar"];
                    ("card-return", handles, "card-edge", card.to_owned())
                } else {
                    continue;
                };
            let mut handles = handles.into_iter();
            named.extend(surface.boxes().enumerate().map(|(order, (region, area))| {
                let (kind, of) = match region {
                    Region::Handle => (handles.next().unwrap_or(content), of.clone()),
                    Region::Edge(side) if of.is_empty() => (edge, side_name(side)),
                    Region::Edge(side) => (edge, format!("{of}/{}", side_name(side))),
                    Region::Content | Region::Control => (content, of.clone()),
                };
                NamedRegion {
                    surface: entity,
                    region,
                    area,
                    order,
                    thing: Thing::quad(kind, of, placed_rect(pose, area)),
                }
            }));
        }
        // Query order is not stable.
        named.sort_by(|left, right| {
            let (left, right) = (&left.thing, &right.thing);
            let names = (left.kind, &left.of).cmp(&(right.kind, &right.of));
            let (a, b) = (left.center(), right.center());
            names
                .then(a.x.total_cmp(&b.x))
                .then(a.y.total_cmp(&b.y))
                .then(a.z.total_cmp(&b.z))
        });
        named
    }

    /// The gizmo's arrow tips, which stand in for its arrows.
    fn gizmo_tips(&self, lens: Lens) -> Value {
        let Ok(root) = self.gizmo_root.single() else {
            return Value::Null;
        };
        let tips = [("x", Vec3::X), ("y", Vec3::Y), ("z", Vec3::Z)]
            .into_iter()
            .filter_map(|(axis, along)| {
                let tip = lens.pixel(root.transform_point(along * GIZMO_AIM_LENGTH))?;
                Some((axis.to_owned(), pixel(tip)))
            });
        Value::Object(tips.collect())
    }
}

/// How far along an arrow, of length one, a script aims at it.
const GIZMO_AIM_LENGTH: f32 = 0.7;

/// The interface: who holds the pointer and the keys, and what can be pressed.
#[derive(SystemParam)]
pub(crate) struct Interface<'w, 's> {
    capture: Res<'w, UiInputCapture>,
    pause: Res<'w, PauseMenuState>,
    discover_camera: Query<'w, 's, Entity, With<DiscoverUiCamera>>,
    discover_world: Option<Res<'w, DiscoverInWorld>>,
    previews: Option<Res<'w, PreviewTextureBank>>,
    search: Res<'w, SearchControls>,
    text_entry: Res<'w, TextEntry>,
    keyboard: Res<'w, WindowKeyboardFocus>,
    nodes: Query<'w, 's, PressableNode<'static>>,
    tile_images: Query<'w, 's, (&'static ReviewTileThumbImage, PlacedNode<'static>)>,
    children: Query<'w, 's, &'static Children>,
    texts: Query<'w, 's, (&'static Text, &'static InheritedVisibility)>,
}

/// What says where an interface node is.
type PlacedNode<'a> = (
    &'a ComputedNode,
    &'a UiGlobalTransform,
    &'a InheritedVisibility,
    Option<&'a CalculatedClip>,
    Option<&'a ComputedUiTargetCamera>,
);

type PressableNode<'a> = (
    Entity,
    PlacedNode<'a>,
    &'a Interaction,
    Option<&'a ViewerUiButton>,
    Option<&'a ReviewTileSlot>,
);

/// Something in the interface that takes a press, or a picture in it.
struct Button {
    name: String,
    label: String,
    /// On screen, from the top left clockwise.
    corners: [Vec2; 4],
    in_discover: bool,
    /// The pointer is on it, and not on something drawn over it. A tile's
    /// picture never is: its tile takes the pointer.
    hovered: bool,
}

impl Interface<'_, '_> {
    fn label(&self, button: Entity) -> String {
        let texts = self.children.iter_descendants_depth_first(button);
        let words: Vec<_> = texts
            .filter_map(|node| self.texts.get(node).ok())
            .filter(|(_, visibility)| visibility.get())
            .map(|(text, _)| text.0.trim())
            .filter(|text| !text.is_empty())
            .collect();
        words.join(" ")
    }

    /// Whether a nameless node only holds other pressable ones, as a panel's
    /// background does.
    fn is_backdrop(&self, node: Entity) -> bool {
        self.children
            .iter_descendants(node)
            .any(|inner| self.nodes.contains(inner))
    }

    /// Where a node shows on screen, and whether in the Discover panel, which
    /// may hang in the world. Nothing for one that is hidden or cut off.
    fn outline(
        &self,
        (node, pose, visibility, clip, target): PlacedNode,
        lens: Lens,
        gallery: Option<&GlobalTransform>,
    ) -> Option<([Vec2; 4], bool)> {
        if !visibility.get() || node.is_empty() {
            return None;
        }
        let mut area = Rect::from_center_half_size(pose.translation, node.size() * 0.5);
        if let Some(clip) = clip {
            area = area.intersect(clip.clip);
        }
        if area.is_empty() {
            return None;
        }
        let corners = [
            area.min,
            Vec2::new(area.max.x, area.min.y),
            area.max,
            Vec2::new(area.min.x, area.max.y),
        ]
        .map(|corner| corner * node.inverse_scale_factor());
        let discover = self.discover_camera.single().ok();
        if discover.is_none() || target.and_then(ComputedUiTargetCamera::get) != discover {
            return Some((corners.map(|corner| corner * lens.ui), false));
        }
        let (gallery, size) = (gallery?, self.discover_world.as_deref()?.size.as_vec2());
        let [Some(a), Some(b), Some(c), Some(d)] = corners.map(|corner| {
            let uv = corner / size;
            let local = Vec3::new(uv.x - 0.5, 0.5 - uv.y, 0.0);
            lens.pixel(gallery.transform_point(local))
        }) else {
            return None;
        };
        Some(([a, b, c, d], true))
    }

    /// The pictures Review's tiles show, by digest.
    fn tile_pictures(&self, lens: Lens, gallery: Option<&GlobalTransform>) -> Vec<Button> {
        let tiles: BTreeMap<_, _> = self
            .nodes
            .iter()
            .filter_map(|(.., tile)| tile)
            .map(|tile| ((tile.row, tile.col), &tile.digest))
            .collect();
        let pictures = self.tile_images.iter();
        pictures
            .filter_map(|(image, placed)| {
                let digest = tiles.get(&(image.0, image.1))?;
                let (corners, in_discover) = self.outline(placed, lens, gallery)?;
                Some(Button {
                    name: format!("tile-picture:{digest}"),
                    label: String::new(),
                    corners,
                    in_discover,
                    hovered: false,
                })
            })
            .collect()
    }

    /// Every pressable part of the interface that shows, and the pictures in
    /// Review's tiles.
    fn buttons(&self, lens: Lens, gallery: Option<&GlobalTransform>) -> Vec<Button> {
        let mut buttons: Vec<_> = self
            .nodes
            .iter()
            .filter_map(|(entity, placed, interaction, action, tile)| {
                let (corners, in_discover) = self.outline(placed, lens, gallery)?;
                let name = match (action, tile) {
                    (Some(action), _) => format!("{action:?}"),
                    (None, Some(tile)) => format!("tile:{}", tile.digest),
                    (None, None) if self.is_backdrop(entity) => return None,
                    (None, None) => String::new(),
                };
                Some(Button {
                    name,
                    label: self.label(entity),
                    corners,
                    in_discover,
                    hovered: *interaction != Interaction::None,
                })
            })
            .filter(|button| !(button.name.is_empty() && button.label.is_empty()))
            .collect();
        buttons.extend(self.tile_pictures(lens, gallery));
        // Query order is not stable from run to run.
        buttons.sort_by(|left, right| {
            let key = |button: &Button| (button.corners[0].y, button.corners[0].x);
            let ((left_y, left_x), (right_y, right_x)) = (key(left), key(right));
            left_y
                .total_cmp(&right_y)
                .then(left_x.total_cmp(&right_x))
                .then_with(|| left.name.cmp(&right.name))
        });
        buttons
    }

    /// Discover's pictures that are not as sharp as they will get: tiles
    /// without their previews and cards without their originals.
    fn previews_missing(&self) -> usize {
        let Some(previews) = self.previews.as_deref() else {
            return 0;
        };
        let originals = previews.original_status.values();
        let tiles = self
            .nodes
            .iter()
            .filter(|(_, (node, _, visibility, ..), ..)| visibility.get() && !node.is_empty())
            .filter_map(|(.., tile)| tile);
        let ready = |tile: &ReviewTileSlot| {
            let wanted = (tile.digest.clone(), tile.bucket);
            previews.has_at_least(&tile.digest, tile.bucket)
                || previews.failed_thumbnails.contains(&wanted)
        };
        originals
            .filter(|status| **status == OriginalLoadStatus::Loading)
            .count()
            + tiles.filter(|tile| !ready(tile)).count()
    }

    fn panels(&self, open_folders: Vec<String>) -> Value {
        let typing = self.text_entry.editing();
        json!({
            "paused": self.pause.paused,
            "screen": format!("{:?}", self.pause.screen),
            "discover": self.pause.discovering(),
            "menu": self.capture.context_menu_open,
            "typing": typing.map(|target| format!("{target:?}")),
            "text": typing.and_then(|target| self.text_entry.text(target)),
            "window_keyboard": self.keyboard.holder,
            "open_folders": open_folders,
        })
    }

    fn search(&self) -> Value {
        json!({
            "query": self.search.query(),
            "typed": self.text_entry.text(TextEntryTarget::Search),
            "matches": self.search.match_count,
            "current": self.search.current,
        })
    }
}

/// Who has the pointer: what kind of thing, and which one.
fn owner(
    pointer: &ScenePointer,
    capture: &UiInputCapture,
    catalog: &CatalogView,
    regions: &[NamedRegion],
) -> (&'static str, Option<String>) {
    let hit = match pointer.owner() {
        PointerOwner::Nobody if capture.menu_open => return ("menu", None),
        PointerOwner::Interface if capture.context_menu_open => return ("menu", None),
        PointerOwner::Nobody => return ("nobody", None),
        PointerOwner::Interface => return ("ui", None),
        PointerOwner::Space => return ("scene", None),
        PointerOwner::Target(hit) => hit,
    };
    let folder = |kind: &'static str, key: &FolderKey| {
        let folder = catalog.scene.folders.get(key);
        (
            kind,
            folder.map(|folder| format!("{kind}:{}", folder.name())),
        )
    };
    match &hit.target {
        PointerTarget::AxisGizmo => ("axis-gizmo", None),
        PointerTarget::TranslateGizmo(axis) => {
            ("gizmo", Some(format!("gizmo:{}", ["x", "y", "z"][*axis])))
        }
        PointerTarget::Picture(image_id) => {
            let name = catalog.name_of(*image_id);
            ("picture", name.map(|name| format!("picture:{name}")))
        }
        PointerTarget::Folder(key) => match hit.region {
            Region::Handle => folder("folder-tag", key),
            Region::Control => folder("folder-close", key),
            _ => folder("folder", key),
        },
        PointerTarget::PluginPrimitive { .. } => ("plugin", None),
        PointerTarget::Surface(entity) => {
            let of_kind =
                |part: &&NamedRegion| part.surface == *entity && part.region == hit.region;
            // One surface may have two handles or several controls. A held one
            // keeps the pointer past its sides.
            regions
                .iter()
                .filter(of_kind)
                .min_by_key(|part| (!part.area.contains(hit.local), part.order))
                .map_or(("surface", None), |part| {
                    (part.thing.kind, Some(part.thing.name()))
                })
        }
    }
}

/// Writes this frame's line. Every parameter but the log is read-only.
pub(crate) fn write_state_log(
    mut log: ResMut<StateLog>,
    frame: Res<FrameCount>,
    time: Res<Time<Real>>,
    window: Query<&Window, With<PrimaryWindow>>,
    interface_scale: Res<InterfaceScale>,
    camera: Query<(&Camera, &GlobalTransform), With<FlyCamera>>,
    pointer: Res<ScenePointer>,
    buttons: Res<ButtonInput<MouseButton>>,
    catalog: CatalogView,
    surfaces: WorldSurfaces,
    interface: Interface,
) {
    let (Ok(window), Ok((camera, pose))) = (window.single(), camera.single()) else {
        return;
    };
    let lens = Lens {
        size: interface_scale.desktop_size(window),
        ui: interface_scale.ui(),
        camera,
        pose,
    };
    let (pictures, in_view, untextured) = catalog.pictures(lens);
    let regions = surfaces.regions(&catalog);
    let (owner, name) = owner(&pointer, &interface.capture, &catalog, &regions);
    let mut things: Vec<_> = regions.into_iter().map(|part| part.thing).collect();
    things.extend(catalog.folders());
    things.extend(pictures);

    let mut under: Vec<_> = pointer
        .ray()
        .into_iter()
        .flat_map(|(origin, along)| {
            let hits = things.iter();
            hits.filter_map(move |thing| Some((thing.hit(origin, along)?, thing)))
        })
        .collect();
    under.sort_by(|(left, _), (right, _)| left.total_cmp(right));
    let under: Vec<_> = under.iter().map(|(_, thing)| thing.name()).collect();

    let gallery = surfaces.gallery.single().ok();
    let shown_buttons = interface.buttons(lens, gallery);
    let (eye, look) = (pose.translation(), LookAngles::of(pose.rotation()));
    // The buttons themselves, not what they are bound to: a script presses
    // one and waits for it to arrive.
    let mut held: Vec<_> = buttons
        .get_pressed()
        .map(|button| format!("{button:?}"))
        .collect();
    held.sort();
    let sections = [
        (
            "window",
            json!({
                "size": pixel(lens.size),
                "focused": window.focused,
            }),
        ),
        (
            "camera",
            json!({
                "at": point(eye),
                "yaw": rounded(look.yaw, 1e4),
                "pitch": rounded(look.pitch, 1e4),
                "roll": rounded(look.roll, 1e4),
                "flying": catalog.flight.is_active(),
                "looking": interface.capture.look_dragging,
            }),
        ),
        (
            "pointer",
            json!({
                "at": pointer.cursor().map(|cursor| pixel(cursor * lens.ui)),
                "owner": owner,
                "name": name,
                "under": under,
                "held": held,
            }),
        ),
        ("selection", catalog.selection()),
        ("panels", interface.panels(catalog.open_folders())),
        ("search", interface.search()),
        ("videos", catalog.playing()),
        (
            "loading",
            catalog.loading(in_view, untextured + interface.previews_missing()),
        ),
        ("gizmo", surfaces.gizmo_tips(lens)),
        (
            "things",
            things
                .iter()
                .filter_map(|thing| {
                    let outline = lens.outline(thing)?;
                    Some(json!({
                        "name": thing.name(),
                        "corners": outline.map(pixel),
                        "at": point(thing.center()),
                        "distance": rounded(thing.center().distance(eye), 1e4),
                        "in_window": lens.shows(&outline),
                    }))
                })
                .collect(),
        ),
        (
            "buttons",
            shown_buttons
                .iter()
                .map(|button| {
                    json!({
                        "name": button.name,
                        "label": button.label,
                        "corners": button.corners.map(pixel),
                        "in_discover": button.in_discover,
                        "hovered": button.hovered,
                    })
                })
                .collect(),
        ),
    ];
    if let Err(error) = log.write(frame.0, time.elapsed_secs_f64(), sections) {
        // A script waits on this file, so it finds out by its own timeout.
        error_once!("The state log could not be written: {error}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_line_holds_only_the_sections_that_changed() {
        let path = std::env::temp_dir().join(format!("state-log-{}.jsonl", std::process::id()));
        let mut log = StateLog::create(&path).unwrap();
        let sections = |yaw: f32| [("camera", json!({"yaw": yaw})), ("search", json!({}))];
        log.write(1, 0.0, sections(0.5)).unwrap();
        log.write(2, 0.1, sections(0.5)).unwrap();
        log.write(3, 0.2, sections(0.75)).unwrap();
        let written = std::fs::read_to_string(&path).unwrap();
        std::fs::remove_file(&path).unwrap();
        let lines: Vec<Value> = written
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(
            lines,
            [
                json!({"frame": 1, "time": 0.0, "camera": {"yaw": 0.5}, "search": {}}),
                json!({"frame": 2, "time": 0.1}),
                json!({"frame": 3, "time": 0.2, "camera": {"yaw": 0.75}}),
            ]
        );
    }

    #[test]
    fn a_ray_hits_a_quad_only_inside_its_corners_and_ahead() {
        let pose = GlobalTransform::from_xyz(0.0, 0.0, -5.0);
        let quad = placed_rect(
            &pose,
            Rect::from_center_size(Vec2::ZERO, Vec2::new(2.0, 1.0)),
        );
        let hit = |x: f32, y: f32| quad_hit(&quad, Vec3::new(x, y, 0.0), Vec3::NEG_Z);
        assert_eq!(hit(0.9, 0.4), Some(5.0));
        assert_eq!(hit(1.1, 0.0), None);
        assert_eq!(hit(0.0, 0.6), None);
        assert_eq!(quad_hit(&quad, Vec3::ZERO, Vec3::Z), None);
        assert_eq!(quad_hit(&quad, Vec3::ZERO, Vec3::X), None);
    }

    #[test]
    fn a_box_is_hit_on_its_near_side() {
        let folder = Thing {
            kind: "folder",
            of: "trip".into(),
            faces: box_faces(Vec3::new(0.0, 0.0, -5.0), Vec3::ONE).to_vec(),
        };
        assert_eq!(folder.hit(Vec3::ZERO, Vec3::NEG_Z), Some(4.0));
        assert_eq!(folder.name(), "folder:trip");
        assert!(folder.center().distance(Vec3::new(0.0, 0.0, -5.0)) < 1e-5);
    }

    #[test]
    fn pictures_are_named_by_file_on_every_system() {
        assert_eq!(file_name("/data/trip/harbour.png"), "harbour.png");
        assert_eq!(file_name(r"C:\data\harbour.png"), "harbour.png");
        assert_eq!(file_name("harbour.png"), "harbour.png");
    }
}
