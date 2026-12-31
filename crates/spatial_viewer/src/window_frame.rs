//! Shared floating surface frame. Windows pivot at the key. Cards and
//! screens pivot at the content centre so turning and docking stay stable.
mod resize;
use bevy::asset::RenderAssetUsages;
use bevy::prelude::*;
use bevy::render::render_resource::{Extent3d, TextureDimension, TextureFormat};
use bevy::transform::TransformSystems;
use desktop_windows::ResizeLimits;
pub(crate) use resize::FrameResize;
use spatial_viewer_ui::hud_style::{ui_color, HudTheme};

use crate::discovery_previews::discover_trilinear_sampler;
use crate::manual_spacing::{HeldFacing, Placeable, SelectionState};
use crate::media_decode::hero_mip_level_count;
use crate::scene_pointer::{
    PointerSurface, Region, RegionShape, ScenePointer, ScenePointerSystems,
};
use crate::BILLBOARD_WORLD_SIZE;

/// The original 1600-wide gallery occupies 1.75 billboard widths.
pub(crate) const FRAME_PIXEL: f32 = BILLBOARD_WORLD_SIZE * 1.75 / 1600.0;
const BAR_PIXELS: Vec2 = Vec2::new(320.0, 22.0);
const BAR_GAP: f32 = 10.0 * FRAME_PIXEL;
pub(crate) const OUTLINE_DEPTH: f32 = 0.004;
/// Drag bar texels per UI pixel, so its edge stays crisp when flown up to.
const BAR_TEXELS_PER_PIXEL: f32 = 4.0;
/// Rim thickness of the drag bar, in UI pixels.
const BAR_RIM_PIXELS: f32 = 1.5;
/// Dots of the drag bar's grip, their spacing and their radius in UI pixels.
const BAR_GRIP_DOTS: UVec2 = UVec2::new(9, 2);
const BAR_GRIP_PITCH: f32 = 6.0;
const BAR_GRIP_RADIUS: f32 = 1.4;

pub(crate) struct WindowFramePlugin;
impl Plugin for WindowFramePlugin {
    fn build(&self, app: &mut App) {
        app.add_message::<FrameResize>()
            .add_systems(
                PreUpdate,
                resize::route_input
                    .in_set(ScenePointerSystems::Deliver)
                    .run_if(resource_exists::<ScenePointer>),
            )
            .add_systems(
                PostUpdate,
                (refresh_regions, refresh_frame_assets, draw_frames)
                    .chain()
                    .before(TransformSystems::Propagate),
            );
    }
}

/// The frame owns the key and resize strips. Only the content's behaviour varies.
pub(crate) enum FrameContent {
    Client,
    Backdrop,
    Billboard(PointerSurface),
}

#[derive(Component)]
#[require(Transform, Visibility)]
pub(crate) struct WindowFrame {
    pub(crate) geometry: FramedSurfaceGeometry,
    pub(crate) limits: Option<ResizeLimits>,
    content: FrameContent,
    pub(crate) hovered: bool,
    pub(crate) focused: bool,
    pub(crate) resizing: bool,
    /// Outward normal of the hovered or held edge. Zero leaves the rim idle.
    pub(crate) resize_edge: IVec2,
}

#[derive(Component)]
#[require(Transform, Visibility)]
pub(crate) enum FramePart {
    Content,
    Bar,
    Solid,
    Side(IVec2),
}

impl WindowFrame {
    pub(crate) fn attach(
        commands: &mut Commands,
        root: Entity,
        quad: &Handle<Mesh>,
        geometry: FramedSurfaceGeometry,
        limits: Option<ResizeLimits>,
        content: FrameContent,
    ) {
        let mut placeable = geometry.placeable();
        if matches!(content, FrameContent::Billboard(_)) {
            placeable.facing = HeldFacing::Billboard;
        }
        let frame = Self {
            content,
            geometry,
            limits,
            hovered: false,
            focused: false,
            resizing: false,
            resize_edge: IVec2::ZERO,
        };
        commands
            .entity(root)
            .insert((placeable, frame.regions(), frame));
        let mut part = |part| {
            commands
                .spawn((
                    Mesh3d(quad.clone()),
                    MeshMaterial3d::<StandardMaterial>::default(),
                    Transform::IDENTITY,
                    Visibility::Inherited,
                    part,
                    ChildOf(root),
                ))
                .id()
        };
        let key = part(FramePart::Bar);
        part(FramePart::Solid);
        for side in [IVec2::X, IVec2::NEG_X, IVec2::Y, IVec2::NEG_Y] {
            part(FramePart::Side(side));
        }
        commands.entity(key).insert(Name::new("window drag key"));
    }

    fn regions(&self) -> PointerSurface {
        let geometry = self.geometry;
        let mut surface = match &self.content {
            FrameContent::Client => geometry.pointer_surface(),
            FrameContent::Backdrop => geometry.with_key(PointerSurface::default()),
            FrameContent::Billboard(content) => geometry.with_key(content.clone()),
        };
        if let Some(limits) = self.limits {
            for (edge, rect) in geometry.edges(limits) {
                surface = surface.with(Region::Edge(edge), RegionShape::Rect(rect));
            }
        }
        surface
    }
}

/// Keep the regions in step with the last frame drawn, including limits
/// announced by an application even if its buffer size did not change.
fn refresh_regions(mut frames: Query<(&WindowFrame, &mut PointerSurface), Changed<WindowFrame>>) {
    for (frame, mut regions) in &mut frames {
        regions.set_if_neq(frame.regions());
    }
}

#[derive(Resource)]
pub(crate) struct FrameAssets {
    idle: Handle<StandardMaterial>,
    hovered: Handle<StandardMaterial>,
    solid: Handle<StandardMaterial>,
    focus: Handle<StandardMaterial>,
    selected: Handle<StandardMaterial>,
    resize: Handle<StandardMaterial>,
}

fn refresh_frame_assets(
    mut commands: Commands,
    theme: Res<HudTheme>,
    mut images: ResMut<Assets<Image>>,
    mut materials: ResMut<Assets<StandardMaterial>>,
    assets: Option<Res<FrameAssets>>,
) {
    if assets.is_some() && !theme.is_changed() {
        return;
    }
    let [idle, hovered] = [false, true].map(|lit| images.add(bar_texture(&theme, lit)));
    let mut material = |texture, alpha_mode, base_color| {
        materials.add(StandardMaterial {
            base_color,
            base_color_texture: texture,
            alpha_mode,
            cull_mode: None,
            unlit: true,
            fog_enabled: false,
            ..default()
        })
    };
    commands.insert_resource(FrameAssets {
        // Opaque parts also write depth, keeping splats behind the key.
        solid: material(Some(idle.clone()), AlphaMode::Mask(0.99), Color::WHITE),
        idle: material(Some(idle), AlphaMode::Blend, Color::WHITE),
        hovered: material(Some(hovered), AlphaMode::Blend, Color::WHITE),
        focus: material(None, AlphaMode::Opaque, ui_color(theme.ink.primary)),
        selected: material(
            None,
            AlphaMode::Opaque,
            ui_color(theme.search.domain.accent),
        ),
        resize: material(
            None,
            AlphaMode::Opaque,
            ui_color(theme.search.domain.accent).mix(&ui_color(theme.ink.primary), 0.5),
        ),
    });
}

#[allow(clippy::type_complexity)]
pub(crate) fn draw_frames(
    assets: Res<FrameAssets>,
    selection: Option<Res<SelectionState>>,
    frames: Query<&WindowFrame>,
    mut parts: Query<(
        &ChildOf,
        &FramePart,
        &mut Transform,
        &mut Visibility,
        Option<&mut MeshMaterial3d<StandardMaterial>>,
    )>,
) {
    for (parent, part, mut pose, mut visibility, material) in &mut parts {
        let Ok(frame) = frames.get(parent.parent()) else {
            continue;
        };
        let geometry = frame.geometry;
        let (transform, handle) = match part {
            FramePart::Content => {
                pose.set_if_neq(geometry.content_pose());
                continue;
            }
            FramePart::Bar => (
                geometry.bar_pose(),
                if frame.hovered {
                    &assets.hovered
                } else {
                    &assets.idle
                },
            ),
            FramePart::Solid => (geometry.bar_pose(), &assets.solid),
            FramePart::Side(side) => {
                let selected = selection
                    .as_ref()
                    .is_some_and(|s| s.is_placeable_selected(parent.parent()));
                let lit = frame.resize_edge.dot(*side) > 0;
                visibility.set_if_neq(if lit || selected || frame.focused {
                    Visibility::Inherited
                } else {
                    Visibility::Hidden
                });
                (
                    geometry.side_pose(*side),
                    if lit {
                        &assets.resize
                    } else if selected {
                        &assets.selected
                    } else {
                        &assets.focus
                    },
                )
            }
        };
        pose.set_if_neq(transform);
        if let Some(mut material) = material {
            material.set_if_neq(MeshMaterial3d(handle.clone()));
        }
    }
}

/// World sizes and offsets of an interactive world surface and its drag bar
/// below it. A centred surface keeps its original pivot.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct FramedSurfaceGeometry {
    pub(crate) pixels: UVec2,
    pub(crate) pixel_world_size: f32,
    pub(crate) content: Vec2,
    pub(crate) bar: Vec2,
    /// Height of the content's center above the bar's center.
    pub(crate) bar_drop: f32,
    key: Vec2,
    /// Content and bar together, for laying surfaces out.
    pub(crate) footprint: Vec2,
}

impl FramedSurfaceGeometry {
    /// Builds framed surface geometry from a pixel size and world units per pixel.
    pub(crate) fn from_pixel_size(pixel_size: UVec2, pixel_world_size: f32) -> Self {
        Self::layout(
            pixel_size.as_vec2() * pixel_world_size,
            pixel_size,
            pixel_world_size,
        )
    }

    fn layout(content: Vec2, pixel_size: UVec2, pixel_world_size: f32) -> Self {
        let bar = BAR_PIXELS * FRAME_PIXEL;
        let bar_drop = content.y * 0.5 + BAR_GAP + bar.y * 0.5;
        Self {
            pixels: pixel_size,
            pixel_world_size,
            content,
            bar,
            bar_drop,
            key: Vec2::ZERO,
            footprint: Vec2::new(content.x.max(bar.x), content.y + BAR_GAP + bar.y),
        }
    }

    /// A screen or image already sized in world units has its own pivot.
    pub(crate) fn centered(content: Vec2) -> Self {
        let mut geometry = Self::layout(
            content,
            (content / FRAME_PIXEL).round().as_uvec2(),
            FRAME_PIXEL,
        );
        geometry.key.y = -geometry.bar_drop;
        geometry
    }

    /// The content centre in the root's local plane.
    pub(crate) fn content_center(&self) -> Vec2 {
        self.key + Vec2::new(0.0, self.bar_drop)
    }

    fn with_key(&self, surface: PointerSurface) -> PointerSurface {
        surface.with(
            Region::Handle,
            RegionShape::Rect(Rect::from_center_size(self.key, self.bar)),
        )
    }

    pub(crate) fn pointer_surface(&self) -> PointerSurface {
        self.with_key(PointerSurface::default()).with(
            Region::Content,
            RegionShape::Rect(Rect::from_center_size(self.content_center(), self.content)),
        )
    }

    /// The whole surface as selected, including its key.
    pub(crate) fn placeable(&self) -> Placeable {
        let half_width = self.content.x.max(self.bar.x) * 0.5;
        Placeable {
            facing: HeldFacing::Viewer,
            bounds: Rect::new(
                -half_width,
                self.key.y - self.bar.y * 0.5,
                half_width,
                self.content_center().y + self.content.y * 0.5,
            ),
        }
    }

    /// Root pose that puts the middle of the whole surface at
    /// `middle`'s place, turned and scaled as it is.
    pub(crate) fn pose_with_middle_at(&self, middle: Transform) -> Transform {
        let offset = self.placeable().bounds.center().extend(0.0);
        middle * Transform::from_translation(-offset)
    }

    pub(crate) fn content_pose(&self) -> Transform {
        Transform::from_translation(self.content_center().extend(0.0))
            .with_scale(self.content.extend(1.0))
    }

    fn side_pose(&self, side: IVec2) -> Transform {
        let thickness = 4.0 * FRAME_PIXEL;
        let normal = side.as_vec2();
        let center = self.content_center() + normal * (self.content + thickness) * 0.5;
        let span = if side.x != 0 {
            Vec2::new(thickness, self.content.y)
        } else {
            Vec2::new(self.content.x + 2.0 * thickness, thickness)
        };
        Transform::from_translation(center.extend(-OUTLINE_DEPTH)).with_scale(span.extend(1.0))
    }

    pub(crate) fn bar_pose(&self) -> Transform {
        Transform::from_translation(self.key.extend(0.)).with_scale(self.bar.extend(1.0))
    }
}

/// The drag bar: a raised key like the panel's own, with a grip in the middle.
/// It is one picture on one quad, so no layer of it can fight another for
/// depth. Each mip level is drawn at its own size rather than filtered down.
fn bar_texture(theme: &HudTheme, hovered: bool) -> Image {
    let pixels = BAR_PIXELS;
    let size = (pixels * BAR_TEXELS_PER_PIXEL).round().as_uvec2();
    let mip_level_count = hero_mip_level_count(size.x, size.y);

    let opaque = |token| Vec3::from(ui_color(token).to_srgba().to_f32_array_no_alpha());
    let raised = &theme.surface.raised;
    let mark = opaque(if hovered {
        theme.ink.primary
    } else {
        theme.ink.secondary
    });
    // Hovering lights the whole bar a little, and its rim and grip fully.
    let lift = if hovered { 0.12 } else { 0.0 };
    let rim_strength = if hovered { 0.9 } else { 0.45 };
    let (top, bottom) = (opaque(raised.top), opaque(raised.bottom));

    let mut data = Vec::new();
    for mip in 0..mip_level_count {
        let level = UVec2::new((size.x >> mip).max(1), (size.y >> mip).max(1));
        let texel = pixels / level.as_vec2();
        let coverage = |distance: f32| (0.5 - distance / texel.max_element()).clamp(0.0, 1.0);
        for y in 0..level.y {
            for x in 0..level.x {
                let at = (UVec2::new(x, y).as_vec2() + 0.5) * texel - pixels * 0.5;
                let radius = pixels.y * 0.5;
                let along = (at.x.abs() - (pixels.x * 0.5 - radius)).max(0.0);
                let edge = Vec2::new(along, at.y).length() - radius;
                let grid = (BAR_GRIP_DOTS.as_vec2() - 1.0) * 0.5;
                let dot = ((at / BAR_GRIP_PITCH + grid).round())
                    .clamp(Vec2::ZERO, BAR_GRIP_DOTS.as_vec2() - 1.0);
                let grip = at.distance((dot - grid) * BAR_GRIP_PITCH) - BAR_GRIP_RADIUS;

                let color = top
                    .lerp(bottom, at.y / pixels.y + 0.5)
                    .lerp(mark, lift)
                    .lerp(mark, rim_strength * coverage(-(edge + BAR_RIM_PIXELS)))
                    .lerp(mark, coverage(grip));
                let [r, g, b, a] = color
                    .extend(coverage(edge))
                    .to_array()
                    .map(|channel| (channel.clamp(0.0, 1.0) * 255.0).round() as u8);
                data.extend_from_slice(&[r, g, b, a]);
            }
        }
    }
    let mut image = Image::new_uninit(
        Extent3d {
            width: size.x,
            height: size.y,
            depth_or_array_layers: 1,
        },
        TextureDimension::D2,
        TextureFormat::Rgba8UnormSrgb,
        RenderAssetUsages::default(),
    );
    image.texture_descriptor.mip_level_count = mip_level_count;
    image.data = Some(data);
    image.sampler = discover_trilinear_sampler();
    image
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn the_drag_bar_follows_a_theme_change() {
        let mut app = crate::test_fixtures::bare_app();
        app.init_resource::<HudTheme>()
            .init_resource::<Assets<Image>>()
            .init_resource::<Assets<StandardMaterial>>()
            .add_systems(Update, refresh_frame_assets);
        let mut drawn = |change: bool| {
            if change {
                let mut theme = app.world_mut().resource_mut::<HudTheme>();
                theme.0.ink.secondary = theme.0.ink.disabled;
            }
            app.update();
            let materials = app.world().resource::<Assets<StandardMaterial>>();
            let assets = app.world().resource::<FrameAssets>();
            let [texture, solid] = [&assets.idle, &assets.solid].map(|it| {
                materials
                    .get(it)
                    .unwrap()
                    .base_color_texture
                    .clone()
                    .unwrap()
            });
            assert_eq!(texture, solid);
            let images = app.world().resource::<Assets<Image>>();
            (texture.id(), images.get(&texture).unwrap().data.clone())
        };
        let before = drawn(false);
        assert_eq!(drawn(false).0, before.0, "nothing is redrawn while idle");
        assert_ne!(drawn(true).1, before.1);
    }

    #[test]
    fn only_the_hovered_frame_lights_its_grip() {
        let mut app = crate::test_fixtures::bare_app();
        app.init_resource::<HudTheme>()
            .init_resource::<Assets<Image>>()
            .init_resource::<Assets<StandardMaterial>>()
            .add_plugins(WindowFramePlugin);
        let geometry = FramedSurfaceGeometry::from_pixel_size(UVec2::splat(400), FRAME_PIXEL);
        let roots = [false, true].map(|hovered| {
            let root = app.world_mut().spawn_empty().id();
            WindowFrame::attach(
                &mut app.world_mut().commands(),
                root,
                &Handle::default(),
                geometry,
                None,
                FrameContent::Client,
            );
            app.world_mut().flush();
            assert!(app.world().get::<GlobalTransform>(root).is_some());
            assert!(app.world().get::<InheritedVisibility>(root).is_some());
            app.world_mut()
                .get_mut::<WindowFrame>(root)
                .unwrap()
                .hovered = hovered;
            root
        });
        app.update();
        let world = app.world_mut();
        let mut parts = world.query::<(&ChildOf, &FramePart, &MeshMaterial3d<StandardMaterial>)>();
        let assets = world.resource::<FrameAssets>();
        for (root, expected) in roots.into_iter().zip([&assets.idle, &assets.hovered]) {
            let (_, _, material) = parts
                .iter(world)
                .find(|(parent, part, _)| parent.parent() == root && matches!(part, FramePart::Bar))
                .unwrap();
            assert_eq!(&material.0, expected);
        }
        assert_ne!(assets.idle, assets.hovered);
    }

    #[test]
    fn a_corner_lights_just_its_two_sides() {
        let mut app = crate::test_fixtures::bare_app();
        app.init_resource::<HudTheme>()
            .init_resource::<Assets<Image>>()
            .init_resource::<Assets<StandardMaterial>>()
            .add_plugins(WindowFramePlugin);
        let root = app.world_mut().spawn_empty().id();
        WindowFrame::attach(
            &mut app.world_mut().commands(),
            root,
            &Handle::default(),
            FramedSurfaceGeometry::from_pixel_size(UVec2::splat(400), FRAME_PIXEL),
            Some(ResizeLimits::default()),
            FrameContent::Client,
        );
        app.world_mut().flush();
        app.world_mut()
            .get_mut::<WindowFrame>(root)
            .unwrap()
            .resize_edge = IVec2::new(-1, 1);
        app.update();
        let world = app.world_mut();
        let mut parts =
            world.query::<(&FramePart, &Visibility, &MeshMaterial3d<StandardMaterial>)>();
        let assets = world.resource::<FrameAssets>();
        let mut lit = 0;
        for (part, visibility, material) in parts.iter(world) {
            if let FramePart::Side(side) = part {
                if *side == IVec2::NEG_X || *side == IVec2::Y {
                    assert_eq!(*visibility, Visibility::Inherited);
                    assert_eq!(material.0, assets.resize);
                    lit += 1;
                } else {
                    assert_eq!(*visibility, Visibility::Hidden);
                }
            }
        }
        assert_eq!(lit, 2);
    }

    #[test]
    fn a_centered_frame_preserves_the_content_pivot_and_exact_extents() {
        let size = Vec2::new(2.53, 1.45);
        let geometry = FramedSurfaceGeometry::centered(size);
        assert_eq!(geometry.content, size);
        assert_eq!(geometry.content_center(), Vec2::ZERO);
        assert!(
            geometry
                .pointer_surface()
                .rect_of(Region::Handle)
                .unwrap()
                .max
                .y
                < -size.y * 0.5
        );
        assert!(geometry.bar_pose().translation.truncate().abs_diff_eq(
            geometry
                .pointer_surface()
                .rect_of(Region::Handle)
                .unwrap()
                .center(),
            1e-5
        ));
    }

    #[test]
    fn a_key_keeps_its_world_size_even_on_narrow_surfaces() {
        let small = FramedSurfaceGeometry::from_pixel_size(UVec2::splat(100), FRAME_PIXEL);
        let wide =
            FramedSurfaceGeometry::from_pixel_size(UVec2::new(1920, 1080), FRAME_PIXEL * 2.0);
        assert_eq!(small.bar, wide.bar);
        assert_eq!(small.footprint.x, small.bar.x);
        assert!(small.bar_drop > (small.content.y + small.bar.y) * 0.5);
    }
}
