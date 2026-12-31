//! Outlining in the scene what the search found (see `search`).
//!
//! Every match gets a thin frame, and the one last stepped to a heavier one
//! with corner marks that shows through whatever stands before it. A match
//! inside a closed folder is outlined by the folder's cube. The lines are a
//! fixed number of pixels wide, so they read from any distance, and lie
//! around a picture rather than on it.
//!
//! All of them are one draw call from one buffer, whatever shows the matches:
//! loaded pictures, atlas tiles, points or a morph. Only what moved is written
//! to it again, and without matches nothing of it exists.

use std::collections::HashMap;
use std::ops::Range;

use bevy::{
    asset::{embedded_asset, RenderAssetUsages},
    camera::visibility::NoFrustumCulling,
    ecs::system::SystemParam,
    light::{NotShadowCaster, NotShadowReceiver},
    mesh::{Indices, MeshVertexBufferLayoutRef, PrimitiveTopology},
    pbr::{MaterialPipeline, MaterialPipelineKey},
    prelude::*,
    render::{
        render_asset::RenderAssets,
        render_resource::{
            AsBindGroup, BufferUsages, CompareFunction, RenderPipelineDescriptor, ShaderType,
            SpecializedMeshPipelineError,
        },
        renderer::RenderQueue,
        storage::{GpuShaderStorageBuffer, ShaderStorageBuffer},
        ExtractSchedule, MainWorld, Render, RenderApp, RenderSystems,
    },
    shader::ShaderRef,
};
use spatial_viewer_ui::hud_style::{ui_color, HudTheme};
use spatial_viewer_ui::{BillboardFacingAxis, BillboardFacingSettings, ControlPanelState};

use crate::base_atlas::BaseBillboardAtlas;
use crate::change_log::ChangeLog;
use crate::folders::{FolderKey, FolderShell};
use crate::hover_growth::{resting_picture, HoverGrowth};
use crate::image_loading::MediaBillboard;
use crate::image_morph::ImageMorph;
use crate::manual_spacing::ImagePointIndex;
use crate::point_cloud::ViewBounds;
use crate::scenery::Simulation;
use crate::search::{Match, SearchState};
use crate::ExplorerScene;

/// How many times as wide as the others the current match's lines are.
const CURRENT_WEIGHT: f32 = 2.0;
/// How dark every line is edged, so it reads against a picture of its own
/// color.
const EDGE_OPACITY: f32 = 0.85;
/// Blended meshes draw back to front by their origin alone. This much sort
/// bias, in world units, draws the lines after everything else blended.
const OVERLAY_SORT_BIAS: f32 = 1.0e5;
/// Place 0 of the buffer is the current match's. Cubes follow, then pictures.
const CURRENT_PLACE: usize = 0;
/// Pictures get room in the buffer for this many at a time.
const PICTURE_ROOM_STEP: usize = 1024;
/// Places to be sent this close to one another go in one write, with those
/// between them.
const PLACES_JOINED: usize = 16;

pub(crate) struct SearchOutlinePlugin;

impl Plugin for SearchOutlinePlugin {
    fn build(&self, app: &mut App) {
        embedded_asset!(app, "search_outline.wgsl");
        app.add_plugins(MaterialPlugin::<OutlineMaterial>::default())
            .init_resource::<SearchOutlines>()
            // Once everything the frame moves has been moved.
            .add_systems(PostUpdate, sync_search_outlines);
        if let Some(render_app) = app.get_sub_app_mut(RenderApp) {
            render_app
                .init_resource::<PendingOutlineWrites>()
                .add_systems(ExtractSchedule, extract_writes)
                .add_systems(
                    Render,
                    write_outlines.in_set(RenderSystems::PrepareResources),
                );
        }
    }
}

/// One thing outlined, as the shader reads it.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, bytemuck::Pod, bytemuck::Zeroable)]
struct Outlined {
    center: [f32; 3],
    /// 0 for an unused place in the buffer.
    shown: f32,
    /// Without a depth for a picture.
    half_size: [f32; 3],
    is_cube: f32,
}

impl Outlined {
    fn picture(center: Vec3, half: Vec2) -> Self {
        Self {
            center: center.to_array(),
            shown: 1.0,
            half_size: half.extend(0.0).to_array(),
            is_cube: 0.0,
        }
    }

    fn cube(center: Vec3, size: Vec3) -> Self {
        Self {
            center: center.to_array(),
            shown: 1.0,
            half_size: (size * 0.5).to_array(),
            is_cube: 1.0,
        }
    }

    fn grown(self, factor: f32) -> Self {
        Self {
            half_size: self.half_size.map(|half| half * factor),
            ..self
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, ShaderType)]
struct OutlineSettings {
    accent: LinearRgba,
    edge: LinearRgba,
    axis: Vec3,
    cut_within: f32,
    bounds: f32,
    weight: f32,
}

#[derive(Asset, TypePath, AsBindGroup, Clone)]
#[bind_group_data(OutlineKey)]
struct OutlineMaterial {
    #[uniform(0)]
    settings: OutlineSettings,
    #[storage(1, read_only)]
    outlined: Handle<ShaderStorageBuffer>,
    /// Drawn over everything, however far behind it is.
    over_everything: bool,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct OutlineKey {
    over_everything: bool,
}

impl From<&OutlineMaterial> for OutlineKey {
    fn from(material: &OutlineMaterial) -> Self {
        Self {
            over_everything: material.over_everything,
        }
    }
}

impl Material for OutlineMaterial {
    fn vertex_shader() -> ShaderRef {
        "embedded://spatial_viewer/search_outline.wgsl".into()
    }

    fn fragment_shader() -> ShaderRef {
        "embedded://spatial_viewer/search_outline.wgsl".into()
    }

    fn alpha_mode(&self) -> AlphaMode {
        AlphaMode::Blend
    }

    fn depth_bias(&self) -> f32 {
        OVERLAY_SORT_BIAS * if self.over_everything { 2.0 } else { 1.0 }
    }

    fn enable_prepass() -> bool {
        false
    }

    fn enable_shadows() -> bool {
        false
    }

    fn specialize(
        _pipeline: &MaterialPipeline,
        descriptor: &mut RenderPipelineDescriptor,
        _layout: &MeshVertexBufferLayoutRef,
        key: MaterialPipelineKey<Self>,
    ) -> Result<(), SpecializedMeshPipelineError> {
        descriptor.primitive.cull_mode = None;
        if let Some(depth) = &mut descriptor.depth_stencil {
            depth.bias = default();
            if key.bind_group_data.over_everything {
                depth.depth_compare = CompareFunction::Always;
            }
        }
        Ok(())
    }
}

/// What the lines are drawn from while the search has matches.
struct Parts {
    /// Every match, then the current one.
    entities: [Entity; 2],
    meshes: [Handle<Mesh>; 2],
    materials: [Handle<OutlineMaterial>; 2],
    buffer: Handle<ShaderStorageBuffer>,
    settings: [OutlineSettings; 2],
}

#[derive(Resource, Default)]
struct SearchOutlines {
    parts: Option<Parts>,
    /// How many cubes and pictures the buffer has places for.
    room: Room,
    /// What the buffer holds.
    drawn: Vec<Outlined>,
    /// The same with every match where it rests, at its own size: what a place
    /// goes back to when nothing moves or grows its match any more.
    at_rest: Vec<Outlined>,
    /// Which places a picture, or a folder's cube, has.
    pictures: HashMap<usize, usize>,
    folders: HashMap<FolderKey, usize>,
    /// The place of the current match among the others.
    current: Option<usize>,
    /// Places that do not hold what is at rest there.
    moved: Vec<usize>,
    seen: Option<SeenScene>,
    /// How far each of [`Shown::changes`] was read.
    read: [u64; 3],
    /// The places the renderer has yet to be sent.
    unsent: Vec<usize>,
    /// How many times a match was looked up since a test last asked.
    #[cfg(test)]
    looked_up: usize,
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct Room {
    cubes: usize,
    pictures: usize,
}

impl Room {
    fn for_at_least(cubes: usize, pictures: usize) -> Self {
        Self {
            cubes: cubes.next_power_of_two(),
            pictures: pictures.next_multiple_of(PICTURE_ROOM_STEP),
        }
    }

    fn holds(self, cubes: usize, pictures: usize) -> bool {
        self.cubes >= cubes && self.pictures >= pictures
    }

    fn cube_places(self) -> Range<usize> {
        CURRENT_PLACE + 1..CURRENT_PLACE + 1 + self.cubes
    }

    fn picture_places(self) -> Range<usize> {
        let first = self.cube_places().end;
        first..first + self.pictures
    }

    fn len(self) -> usize {
        self.picture_places().end
    }
}

/// What has every match looked at again when it changes. What changes about
/// one picture at a time is in [`Shown::changes`].
#[derive(Clone, Copy, PartialEq)]
struct SeenScene {
    layout: u64,
    /// Every picture is on its way through a morph.
    morphing: bool,
    /// `None` while no morph shows the pictures.
    morphed_sizes: Option<(u64, u64)>,
}

/// Everything that decides where a match is drawn, and how large.
#[derive(SystemParam)]
struct Shown<'w, 's> {
    scene: Res<'w, ExplorerScene>,
    index: Res<'w, ImagePointIndex>,
    morph: Res<'w, ImageMorph>,
    simulation: Option<Res<'w, Simulation>>,
    atlas: Option<Res<'w, BaseBillboardAtlas>>,
    growth: Res<'w, HoverGrowth>,
    billboards: Query<'w, 's, (&'static MediaBillboard, &'static Transform)>,
    shells: Query<'w, 's, (&'static FolderShell, &'static Transform)>,
}

impl Shown<'_, '_> {
    fn seen(&self) -> SeenScene {
        SeenScene {
            layout: self.scene.folder_generation,
            morphing: self.morph.is_unsettled(&self.scene),
            morphed_sizes: self.morph.sizes_revision(),
        }
    }

    /// The pictures moved in the scene, moved by the simulation, and given
    /// another shape by their tiles.
    fn changes(&self) -> [Option<&ChangeLog>; 3] {
        [
            Some(&self.scene.changed_pictures),
            self.simulation.as_deref().map(Simulation::moved),
            self.atlas.as_deref().map(BaseBillboardAtlas::reshaped),
        ]
    }

    /// The picture where it rests, at its own size, if the scene shows it full
    /// size.
    fn picture(&self, image_id: usize) -> Option<Outlined> {
        let point = self.scene.image_points.get(self.index.get(image_id)?)?;
        if point.scale < 1.0 && !self.morph.is_displacing() {
            return None;
        }
        let (center, half) = resting_picture(
            image_id,
            &self.scene,
            &self.index,
            &self.morph,
            self.simulation.as_deref(),
            self.atlas.as_deref(),
        )?;
        Some(Outlined::picture(center, half))
    }

    /// The folder's cube where it rests, if the scene shows it.
    fn folder(&self, key: &FolderKey) -> Option<Outlined> {
        // A morph takes a folder's images away from it.
        let folder = self
            .scene
            .folders
            .get(key)
            .filter(|folder| folder.visible && !self.morph.is_displacing())?;
        let center = self
            .simulation
            .as_deref()
            .and_then(|simulation| simulation.folder_position(&self.scene, key))
            .unwrap_or(folder.center);
        Some(Outlined::cube(center, folder.size))
    }

    /// The folder that shows in place of the picture or folder.
    fn folder_around(&self, found: &Match) -> Option<FolderKey> {
        let folders = &self.scene.folders;
        let start = match found {
            Match::Folder(key) => folders.index_of(key)?,
            Match::Image { id, .. } => folders.index_of(&folders.folder_of(*id)?.key)?,
        };
        folders
            .ancestry_keys(start)
            .find(|key| folders.get(key).is_some_and(|folder| folder.visible))
            .cloned()
    }
}

impl SearchOutlines {
    /// Works out anew what is outlined, and gives it its place. Returns the
    /// room that takes.
    fn assign_places(&mut self, search: &SearchState, shown: &Shown) -> Room {
        self.pictures.clear();
        self.folders.clear();
        let mut current = None;
        for (at, found) in search.matches().iter().enumerate() {
            let picture = match found {
                Match::Image { id, .. } if shown.picture(*id).is_some() => Some(*id),
                _ => None,
            };
            if search.current() == Some(at) {
                current = Some((picture, found));
            }
            if let Some(id) = picture {
                let next = self.pictures.len();
                self.pictures.entry(id).or_insert(next);
            } else if let Some(key) = shown.folder_around(found) {
                let next = self.folders.len();
                self.folders.entry(key).or_insert(next);
            }
        }
        let room = if self.room.holds(self.folders.len(), self.pictures.len()) {
            self.room
        } else {
            Room::for_at_least(self.folders.len(), self.pictures.len())
        };
        for place in self.folders.values_mut() {
            *place += room.cube_places().start;
        }
        for place in self.pictures.values_mut() {
            *place += room.picture_places().start;
        }
        self.current = current.and_then(|(picture, found)| match picture {
            Some(id) => self.pictures.get(&id).copied(),
            None => self.folders.get(&shown.folder_around(found)?).copied(),
        });
        room
    }

    /// Works out where everything outlined rests.
    fn rest(&mut self, shown: &Shown) {
        self.at_rest.clear();
        self.at_rest.resize(self.room.len(), Outlined::default());
        for (&id, &place) in &self.pictures {
            self.at_rest[place] = shown.picture(id).unwrap_or_default();
        }
        for (key, &place) in &self.folders {
            self.at_rest[place] = shown.folder(key).unwrap_or_default();
        }
        self.moved = (CURRENT_PLACE + 1..self.room.len()).collect();
        #[cfg(test)]
        {
            self.looked_up += self.pictures.len() + self.folders.len();
        }
    }

    /// Works out again where the pictures that changed rest, or everything
    /// when it is not known which did.
    fn follow_changes(&mut self, shown: &Shown) {
        let changes = shown.changes();
        let read = std::mem::replace(
            &mut self.read,
            changes.map(|log| log.map_or(0, ChangeLog::end)),
        );
        for (log, read) in changes.into_iter().zip(read) {
            let Some(log) = log else {
                continue;
            };
            let Some(changed) = log.since(read) else {
                self.rest(shown);
                return;
            };
            for id in changed {
                if let Some(&place) = self.pictures.get(id) {
                    self.at_rest[place] = shown.picture(*id).unwrap_or_default();
                    self.moved.push(place);
                    #[cfg(test)]
                    {
                        self.looked_up += 1;
                    }
                }
            }
        }
    }

    /// Puts `outlined` in a place of the buffer.
    fn put(&mut self, place: usize, outlined: Outlined) {
        if self.drawn[place] != outlined {
            self.drawn[place] = outlined;
            self.unsent.push(place);
        }
    }

    /// The places to send, as few writes of not much more than those.
    fn take_unsent(&mut self) -> Vec<Range<usize>> {
        let mut places = std::mem::take(&mut self.unsent);
        places.sort_unstable();
        let mut writes: Vec<Range<usize>> = Vec::new();
        for place in places {
            match writes.last_mut() {
                Some(write) if place < write.end + PLACES_JOINED => {
                    write.end = write.end.max(place + 1);
                }
                _ => writes.push(place..place + 1),
            }
        }
        writes
    }

    /// Follows what is drawn elsewhere than it rests, or at another size:
    /// loaded pictures and folder cubes on the move or grown.
    fn follow(&mut self, shown: &Shown) {
        let cube = shown.scene.billboard_world_size;
        let mut moved = HashMap::new();
        for (billboard, transform) in &shown.billboards {
            if let Some(&place) = self.pictures.get(&billboard.image_id) {
                let half = billboard.content_half_extents(cube) * transform.scale.x;
                moved.insert(place, Outlined::picture(transform.translation, half));
            }
        }
        // The hovered picture may be one that only an atlas tile shows.
        for id in shown.growth.pictures() {
            if let Some(&place) = self.pictures.get(&id) {
                let grown = self.at_rest[place].grown(shown.growth.factor(id));
                moved.entry(place).or_insert(grown);
            }
        }
        #[cfg(test)]
        {
            self.looked_up += moved.len();
        }
        for (shell, transform) in &shown.shells {
            if let Some(&place) = self.folders.get(shell.key()) {
                // What does not show has nothing at rest either.
                if self.at_rest[place].shown > 0.0 {
                    let drawn = Outlined::cube(transform.translation, transform.scale);
                    moved.insert(place, drawn);
                }
            }
        }
        // Changing what is at rest leaves every place to be looked at again.
        for place in std::mem::take(&mut self.moved) {
            if !moved.contains_key(&place) {
                self.put(place, self.at_rest[place]);
            }
        }
        for (&place, &outlined) in &moved {
            self.put(place, outlined);
        }
        self.moved = moved.into_keys().collect();
        let current = self
            .current
            .map_or_else(Outlined::default, |place| self.drawn[place]);
        self.put(CURRENT_PLACE, current);
    }
}

fn sync_search_outlines(
    mut outlines: ResMut<SearchOutlines>,
    search: Res<SearchState>,
    shown: Shown,
    facing: Res<BillboardFacingSettings>,
    controls: Res<ControlPanelState>,
    bounds: Res<ViewBounds>,
    theme: Res<HudTheme>,
    mut commands: Commands,
    mut meshes: ResMut<Assets<Mesh>>,
    mut materials: ResMut<Assets<OutlineMaterial>>,
    mut buffers: ResMut<Assets<ShaderStorageBuffer>>,
) {
    if search.matches().is_empty() {
        if outlines.parts.is_some() {
            outlines.remove(&mut commands, &mut meshes, &mut materials, &mut buffers);
        }
        return;
    }
    let outlines = &mut *outlines;
    let seen = shown.seen();
    let before = outlines.seen.replace(seen);
    let same_matches = !search.is_changed()
        && before.is_some_and(|before| {
            let is_morphed = |seen: SeenScene| seen.morphed_sizes.is_some();
            before.layout == seen.layout && is_morphed(before) == is_morphed(seen)
        });
    if !same_matches {
        let room = outlines.assign_places(&search, &shown);
        if outlines.parts.is_none() || room != outlines.room {
            outlines.make_room(
                room,
                &mut commands,
                &mut meshes,
                &mut materials,
                &mut buffers,
            );
        }
    }
    if !same_matches || before != Some(seen) || seen.morphing {
        outlines.rest(&shown);
        outlines.read = shown.changes().map(|log| log.map_or(0, ChangeLog::end));
    } else {
        outlines.follow_changes(&shown);
    }
    outlines.follow(&shown);

    let accent = ui_color(theme.search.domain.accent).to_linear();
    let settings = OutlineSettings {
        accent: accent.with_alpha(1.0),
        edge: LinearRgba::BLACK.with_alpha(EDGE_OPACITY),
        axis: match facing.axis {
            BillboardFacingAxis::All => Vec3::ZERO,
            BillboardFacingAxis::X => Vec3::X,
            BillboardFacingAxis::Y => Vec3::Y,
            BillboardFacingAxis::Z => Vec3::Z,
        },
        // Nothing is cut from the picture a morph makes, nor left out of it.
        cut_within: if shown.morph.is_displacing() {
            0.0
        } else {
            controls.slice_depth_cells() * shown.scene.billboard_world_size
        },
        bounds: if bounds.radius.is_finite() {
            bounds.radius
        } else {
            0.0
        },
        weight: 1.0,
    };
    let current = OutlineSettings {
        weight: CURRENT_WEIGHT,
        ..settings
    };
    let Some(parts) = &mut outlines.parts else {
        return;
    };
    for (which, settings) in [settings, current].into_iter().enumerate() {
        if parts.settings[which] != settings {
            parts.settings[which] = settings;
            if let Some(material) = materials.get_mut(&parts.materials[which]) {
                material.settings = settings;
            }
        }
    }
}

impl SearchOutlines {
    fn remove(
        &mut self,
        commands: &mut Commands,
        meshes: &mut Assets<Mesh>,
        materials: &mut Assets<OutlineMaterial>,
        buffers: &mut Assets<ShaderStorageBuffer>,
    ) {
        if let Some(parts) = self.parts.take() {
            for entity in parts.entities {
                commands.entity(entity).despawn();
            }
            for mesh in &parts.meshes {
                meshes.remove(mesh);
            }
            for material in &parts.materials {
                materials.remove(material);
            }
            buffers.remove(&parts.buffer);
        }
        *self = Self::default();
    }

    /// Replaces what the lines are drawn from with places for `room`.
    fn make_room(
        &mut self,
        room: Room,
        commands: &mut Commands,
        meshes: &mut Assets<Mesh>,
        materials: &mut Assets<OutlineMaterial>,
        buffers: &mut Assets<ShaderStorageBuffer>,
    ) {
        let mut laid_out = std::mem::take(self);
        self.parts = laid_out.parts.take();
        self.remove(commands, meshes, materials, buffers);
        *self = Self {
            room,
            drawn: vec![Outlined::default(); room.len()],
            moved: Vec::new(),
            unsent: Vec::new(),
            ..laid_out
        };

        let mut buffer = ShaderStorageBuffer::new(
            bytemuck::cast_slice(&self.drawn),
            RenderAssetUsages::RENDER_WORLD,
        );
        buffer.buffer_description.usage |= BufferUsages::COPY_DST;
        let buffer = buffers.add(buffer);
        let current = CURRENT_PLACE..CURRENT_PLACE + 1;
        let meshes = [
            meshes.add(
                LineMesh::default()
                    .cubes(room.cube_places())
                    .frames(room.picture_places())
                    .build(),
            ),
            meshes.add(
                LineMesh::default()
                    .cubes(current.clone())
                    .frames(current.clone())
                    .corner_marks(current)
                    .build(),
            ),
        ];
        let materials = [false, true].map(|over_everything| {
            materials.add(OutlineMaterial {
                settings: OutlineSettings::default(),
                outlined: buffer.clone(),
                over_everything,
            })
        });
        let entities = [0, 1].map(|which| {
            commands
                .spawn((
                    Mesh3d(meshes[which].clone()),
                    MeshMaterial3d(materials[which].clone()),
                    Transform::IDENTITY,
                    NoFrustumCulling,
                    NotShadowCaster,
                    NotShadowReceiver,
                    Name::new(["search outlines", "current search match"][which]),
                ))
                .id()
        });
        self.parts = Some(Parts {
            entities,
            meshes,
            materials,
            buffer,
            settings: [OutlineSettings::default(); 2],
        });
    }
}

/// The parts of what is outlined, as the shader tells them apart.
const FRAME: f32 = 0.0;
const CORNER_MARK: f32 = 1.0;
const CUBE_EDGE: f32 = 2.0;

/// The corners of a picture, around it.
const CORNERS: [[f32; 2]; 4] = [[-1.0, -1.0], [1.0, -1.0], [1.0, 1.0], [-1.0, 1.0]];

/// The lines around places of the buffer. The shader drops those of a part
/// that what is in the place does not have.
///
/// `UV_1` is the place and the part. `UV_0.x` goes across a line from 0 to 1,
/// and `UV_0.y` along it. `POSITION` is a corner of the picture, with 1 as its
/// third coordinate where a corner mark goes up or down; for a cube it is the
/// corner a line starts at, and `NORMAL` the one it ends at.
#[derive(Default)]
struct LineMesh {
    positions: Vec<[f32; 3]>,
    normals: Vec<[f32; 3]>,
    uvs: Vec<[f32; 2]>,
    parts: Vec<[f32; 2]>,
    indices: Vec<u32>,
}

impl LineMesh {
    fn vertex(&mut self, start: [f32; 3], stop: [f32; 3], uv: [f32; 2], part: [f32; 2]) {
        self.positions.push(start);
        self.normals.push(stop);
        self.uvs.push(uv);
        self.parts.push(part);
    }

    fn line(&mut self, start: [f32; 3], stop: [f32; 3], part: [f32; 2]) {
        let first = self.positions.len() as u32;
        for uv in [[0.0, 0.0], [1.0, 0.0], [1.0, 1.0], [0.0, 1.0]] {
            self.vertex(start, stop, uv, part);
        }
        self.indices.extend([0, 1, 2, 0, 2, 3].map(|at| first + at));
    }

    fn frames(mut self, places: Range<usize>) -> Self {
        for place in places {
            let first = self.positions.len() as u32;
            for [x, y] in CORNERS {
                for across in [0.0, 1.0] {
                    self.vertex([x, y, 0.0], [0.0; 3], [across, 0.0], [place as f32, FRAME]);
                }
            }
            for side in 0..4 {
                let next = (side + 1) % 4;
                let [a, b, c, d] =
                    [side * 2, side * 2 + 1, next * 2 + 1, next * 2].map(|at| first + at);
                self.indices.extend([a, b, c, a, c, d]);
            }
        }
        self
    }

    fn corner_marks(mut self, places: Range<usize>) -> Self {
        for place in places {
            for [x, y] in CORNERS {
                for up in [0.0, 1.0] {
                    self.line([x, y, up], [0.0; 3], [place as f32, CORNER_MARK]);
                }
            }
        }
        self
    }

    fn cubes(mut self, places: Range<usize>) -> Self {
        for place in places {
            for axis in 0..3 {
                for [across, up] in CORNERS {
                    let [start, stop] = [-1.0, 1.0].map(|along| {
                        let mut corner = [along; 3];
                        corner[(axis + 1) % 3] = across;
                        corner[(axis + 2) % 3] = up;
                        corner
                    });
                    self.line(start, stop, [place as f32, CUBE_EDGE]);
                }
            }
        }
        self
    }

    fn build(self) -> Mesh {
        Mesh::new(
            PrimitiveTopology::TriangleList,
            RenderAssetUsages::RENDER_WORLD,
        )
        .with_inserted_attribute(Mesh::ATTRIBUTE_POSITION, self.positions)
        .with_inserted_attribute(Mesh::ATTRIBUTE_NORMAL, self.normals)
        .with_inserted_attribute(Mesh::ATTRIBUTE_UV_0, self.uvs)
        .with_inserted_attribute(Mesh::ATTRIBUTE_UV_1, self.parts)
        .with_inserted_indices(Indices::U32(self.indices))
    }
}

/// New contents for the buffer, written in place: replacing it would leave the
/// materials bound to the old one for a frame.
#[derive(Resource, Default)]
struct PendingOutlineWrites {
    buffer: Option<AssetId<ShaderStorageBuffer>>,
    writes: Vec<(usize, Vec<Outlined>)>,
}

fn extract_writes(mut main_world: ResMut<MainWorld>, mut pending: ResMut<PendingOutlineWrites>) {
    let mut outlines = main_world.resource_mut::<SearchOutlines>();
    let buffer = outlines.parts.as_ref().map(|parts| parts.buffer.id());
    if pending.buffer != buffer {
        *pending = PendingOutlineWrites {
            buffer,
            ..default()
        };
    }
    if outlines.unsent.is_empty() {
        return;
    }
    for places in outlines.take_unsent() {
        let contents = outlines.drawn[places.clone()].to_vec();
        pending.writes.push((places.start, contents));
    }
}

fn write_outlines(
    mut pending: ResMut<PendingOutlineWrites>,
    buffers: Res<RenderAssets<GpuShaderStorageBuffer>>,
    queue: Res<RenderQueue>,
) {
    if pending.writes.is_empty() {
        return;
    }
    let Some(buffer) = pending.buffer.and_then(|id| buffers.get(id)) else {
        return;
    };
    for (place, contents) in pending.writes.drain(..) {
        let offset = (place * size_of::<Outlined>()) as u64;
        queue.write_buffer(&buffer.buffer, offset, bytemuck::cast_slice(&contents));
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::folders::{lay_out_points, FolderScene, FolderViewState, ManualArrangement};
    use crate::image_loading::make_test_resident;
    use crate::manual_spacing::move_picture_for_test;
    use crate::test_fixtures;
    use bevy::ecs::system::RunSystemOnce;

    /// Everything the outlines need besides a scene.
    pub(crate) fn add_outlines(app: &mut App) {
        app.init_resource::<SearchState>()
            .init_resource::<SearchOutlines>()
            .init_resource::<HudTheme>()
            .init_resource::<Assets<OutlineMaterial>>()
            .init_resource::<Assets<ShaderStorageBuffer>>()
            .add_systems(PostUpdate, sync_search_outlines);
    }

    pub(crate) fn search_pictures(app: &mut App, ids: impl IntoIterator<Item = usize>) {
        let matches = ids.into_iter().map(|id| Match::Image {
            id,
            in_folder: None,
        });
        app.insert_resource(SearchState::found(matches.collect(), None));
    }

    /// Where the frame of each outlined picture is drawn, and half its size.
    pub(crate) fn framed(app: &App) -> HashMap<usize, (Vec3, Vec2)> {
        let outlines = app.world().resource::<SearchOutlines>();
        outlines
            .pictures
            .iter()
            .map(|(&id, &place)| {
                let drawn = outlines.drawn[place];
                assert_eq!((drawn.shown, drawn.is_cube), (1.0, 0.0));
                let half = Vec3::from_array(drawn.half_size).truncate();
                (id, (Vec3::from_array(drawn.center), half))
            })
            .collect()
    }

    /// The writes since this was last asked, by how many places each has.
    fn sent(app: &mut App) -> Vec<usize> {
        let mut outlines = app.world_mut().resource_mut::<SearchOutlines>();
        outlines.take_unsent().iter().map(Range::len).collect()
    }

    /// How many matches were looked up since this was last asked.
    fn looked_up(app: &mut App) -> usize {
        let mut outlines = app.world_mut().resource_mut::<SearchOutlines>();
        std::mem::take(&mut outlines.looked_up)
    }

    fn line_entities(app: &mut App) -> usize {
        let world = app.world_mut();
        world
            .query_filtered::<(), With<MeshMaterial3d<OutlineMaterial>>>()
            .iter(world)
            .count()
    }

    #[test]
    fn forty_thousand_matches_are_written_once_and_then_only_what_moves() {
        const PICTURES: usize = 40_000;
        let mut app =
            test_fixtures::scene_app_with(test_fixtures::scene_of(PICTURES, |index, point| {
                point.position = Vec3::new((index % 200) as f32, (index / 200) as f32, 0.0) * 5.0;
                point.source_size = Some(UVec2::new(1600, 900));
            }));
        add_outlines(&mut app);
        app.update();
        // Nothing of it exists before anything is found.
        assert_eq!(line_entities(&mut app), 0);
        assert!(app.world().resource::<SearchOutlines>().drawn.is_empty());
        assert!(app
            .world()
            .resource::<Assets<ShaderStorageBuffer>>()
            .is_empty());

        search_pictures(&mut app, 1..=PICTURES);
        app.update();
        assert_eq!(line_entities(&mut app), 2);
        assert!(sent(&mut app).iter().sum::<usize>() >= PICTURES);
        let framed_now = framed(&app);
        assert_eq!(framed_now.len(), PICTURES);
        let cube = crate::BILLBOARD_WORLD_SIZE;
        let (center, half) = framed_now[&202];
        assert_eq!(center, Vec3::new(5.0, 5.0, 0.0));
        assert!(
            half.distance(Vec2::new(0.5, 0.28125) * cube) < 1e-4,
            "{half}"
        );

        // A still scene sends nothing, and one picture on the move, or grown
        // under the pointer, only itself.
        test_fixtures::advance_frames(&mut app, 3);
        assert!(sent(&mut app).is_empty());
        let point = app.world().resource::<ExplorerScene>().image_points[201].clone();
        let (loaded, _) = make_test_resident(app.world_mut(), point);
        app.update();
        sent(&mut app);
        *app.world_mut().get_mut::<Transform>(loaded).unwrap() =
            Transform::from_xyz(7.0, 8.0, 9.0).with_scale(Vec3::splat(1.1));
        app.update();
        assert_eq!(sent(&mut app), [1]);
        let (center, half) = framed(&app)[&202];
        assert_eq!(center, Vec3::new(7.0, 8.0, 9.0));
        assert!(half.distance(Vec2::new(0.55, 0.309_375) * cube) < 1e-4);
        // Once it is dropped, the picture is back where it rests.
        app.world_mut().entity_mut(loaded).despawn();
        app.update();
        assert_eq!(framed(&app)[&202].0, Vec3::new(5.0, 5.0, 0.0));

        // Fewer matches keep the room there is, and none leave nothing.
        search_pictures(&mut app, [5]);
        app.update();
        assert_eq!(framed(&app).len(), 1);
        let shown = |app: &App| {
            let outlines = app.world().resource::<SearchOutlines>();
            outlines
                .drawn
                .iter()
                .filter(|drawn| drawn.shown > 0.0)
                .count()
        };
        assert_eq!(shown(&app), 1);
        search_pictures(&mut app, []);
        app.update();
        assert_eq!(line_entities(&mut app), 0);
        assert!(app.world().resource::<Assets<OutlineMaterial>>().is_empty());
        assert!(app
            .world()
            .resource::<Assets<ShaderStorageBuffer>>()
            .is_empty());
    }

    #[test]
    fn a_closed_folder_is_outlined_for_the_matches_in_it_and_an_open_one_is_not() {
        let mut scene = test_fixtures::empty_scene();
        scene.projection = crate::catalog_load::tests::test_snapshot(
            &[(1, [0.0; 3]), (2, [1.0; 3]), (3, [2.0; 3])],
            true,
        )
        .projection
        .into();
        for point in &mut std::sync::Arc::make_mut(&mut scene.projection).points[..2] {
            point.group = Some(spatial_api::PointGroup {
                key: "beach".to_owned(),
                index: [0; 3],
                offset: [0.0; 3],
            });
        }
        let key = FolderKey::group("beach");
        for open in [false, true] {
            let mut folders = FolderViewState::default();
            if open {
                folders.open_all([&key].into_iter().collect::<Vec<_>>(), 0.0);
            }
            let input = folders.layout_input(
                scene.billboard_world_size,
                &FolderScene::default(),
                &ManualArrangement::default(),
            );
            let laid_out = lay_out_points(&scene.projection, &input);
            scene.image_points = laid_out.points;
            scene.folders = laid_out.folders;
            let folder = scene.folders.get(&key).unwrap().clone();
            let mut app = test_fixtures::scene_app_with(test_fixtures::scene_with(|copy| {
                copy.projection = scene.projection.clone();
                copy.image_points = scene.image_points.clone();
                copy.folders = scene.folders.clone();
            }));
            add_outlines(&mut app);
            let image = |id| Match::Image {
                id,
                in_folder: None,
            };
            app.insert_resource(SearchState::found(
                vec![image(3), image(1), image(2)],
                Some(1),
            ));
            app.update();
            let outlines = app.world().resource::<SearchOutlines>();
            let current = outlines.drawn[CURRENT_PLACE];
            if open {
                assert_eq!((outlines.pictures.len(), outlines.folders.len()), (3, 0));
                assert_eq!(current.is_cube, 0.0);
            } else {
                assert_eq!((outlines.pictures.len(), outlines.folders.len()), (1, 1));
                // The current match is inside it.
                assert_eq!(current, Outlined::cube(folder.center, folder.size));
            }

            // A folder found by its own name is outlined either way.
            app.insert_resource(SearchState::found(vec![Match::Folder(key.clone())], None));
            app.update();
            let outlines = app.world().resource::<SearchOutlines>();
            let place = outlines.folders[&key];
            assert_eq!(
                outlines.drawn[place],
                Outlined::cube(folder.center, folder.size)
            );
            assert_eq!(outlines.drawn[CURRENT_PLACE], Outlined::default());
        }
    }

    #[test]
    fn with_forty_thousand_matches_only_those_that_change_are_looked_at_and_sent() {
        const PICTURES: usize = 40_000;
        let scene = test_fixtures::scene_of(PICTURES, |index, point| {
            point.position = Vec3::new((index % 200) as f32, (index / 200) as f32, 0.0) * 5.0;
        });
        let bodies = Simulation::at_rest_for_test(&scene.image_points);
        let mut app = test_fixtures::scene_app_with(scene);
        add_outlines(&mut app);
        app.insert_resource(bodies);
        let matches = (1..=PICTURES).map(|id| Match::Image {
            id,
            in_folder: None,
        });
        // The last match is the current one.
        app.insert_resource(SearchState::found(matches.collect(), Some(PICTURES - 1)));
        app.update();
        assert_eq!(looked_up(&mut app), PICTURES);
        sent(&mut app);

        // Bodies at rest.
        test_fixtures::advance_frames(&mut app, 3);
        assert_eq!((looked_up(&mut app), sent(&mut app)), (0, vec![]));

        // One picture dragged. A body stays where the simulation has it.
        app.insert_resource(Simulation::default());
        test_fixtures::advance_frames(&mut app, 2);
        looked_up(&mut app);
        sent(&mut app);
        for step in 1..=3 {
            let to = Vec3::new(1.0, 2.0, step as f32);
            app.world_mut()
                .run_system_once_with(move_picture_for_test, (202, to))
                .unwrap();
            app.update();
            assert_eq!((looked_up(&mut app), sent(&mut app)), (1, vec![1]));
            assert_eq!(framed(&app)[&202].0, to);
        }

        // The current match grows, at the far end of the buffer from the
        // place it has as the current one.
        for factor in [1.05, 1.1, 1.15] {
            app.insert_resource(HoverGrowth::grown(PICTURES, factor, true));
            app.update();
            assert_eq!((looked_up(&mut app), sent(&mut app)), (1, vec![1, 1]));
        }
    }

    #[test]
    fn a_match_found_while_it_is_grown_shrinks_back_to_its_own_size() {
        let mut app = test_fixtures::scene_app_with(test_fixtures::scene_of(1, |_, _| {}));
        add_outlines(&mut app);
        let own = app.world().resource::<ExplorerScene>().billboard_world_size * 0.5;
        app.insert_resource(HoverGrowth::grown(1, 1.15, true));
        search_pictures(&mut app, [1]);
        app.update();
        let grown = framed(&app)[&1].1;
        assert!((grown.max_element() / own - 1.15).abs() < 1e-5, "{grown}");
        app.insert_resource(HoverGrowth::default());
        app.update();
        assert_eq!(framed(&app)[&1].1.max_element(), own);
    }

    #[test]
    fn a_tile_that_replaces_another_gives_its_picture_its_own_shape() {
        let mut app = test_fixtures::scene_app_with(test_fixtures::scene_of(1, |_, _| {}));
        add_outlines(&mut app);
        let size = app.world().resource::<ExplorerScene>().billboard_world_size;
        app.insert_resource(BaseBillboardAtlas::showing_picture_at(
            Vec3::ZERO,
            size,
            false,
        ));
        let tile = |app: &mut App, source_size| {
            let mut atlas = app.world_mut().resource_mut::<BaseBillboardAtlas>();
            atlas.replace_tile_for_test(source_size);
            app.update();
            framed(app)[&1].1
        };
        search_pictures(&mut app, [1]);
        assert_eq!(tile(&mut app, UVec2::splat(1024)), Vec2::splat(size * 0.5));
        let wide = tile(&mut app, UVec2::new(1600, 800));
        assert_eq!(wide, Vec2::new(0.5, 0.25) * size);
    }

    #[test]
    fn writes_join_only_places_close_to_one_another() {
        let mut outlines = SearchOutlines {
            unsent: vec![900, 3, 0, 5, 3, 901],
            ..default()
        };
        assert_eq!(outlines.take_unsent(), [0..6, 900..902]);
        assert!(outlines.take_unsent().is_empty());
    }
}
