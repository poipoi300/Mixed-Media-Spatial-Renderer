//! Video control strips: play/pause, a timeline, the elapsed and total time
//! and a speaker button (mute, with a vertical volume slider popping up over
//! it) for one video, drawn in the world so nearer content occludes them, but
//! sized and positioned in screen space (see `video_strip_layout`). Which
//! strips exist and what pressing them does is decided in `video_controls`;
//! this module draws them and handles the pointer on them.
//!
//! A strip is three faces, each drawn in one piece by one shader: the strip
//! itself, its volume popup and the time shown while its timeline is dragged.
//! They look like the Discover panel's drag bar and take their colors from
//! the theme. The pointer meets the strip on the plane they are drawn on, and
//! the layout tells which control is there.

use std::collections::HashMap;

use ab_glyph::{Font as _, FontArc, ScaleFont};
use bevy::asset::{embedded_asset, RenderAssetUsages};
use bevy::ecs::system::SystemParam;
use bevy::math::primitives::Rectangle;
use bevy::mesh::MeshVertexBufferLayoutRef;
use bevy::pbr::{MaterialPipeline, MaterialPipelineKey};
use bevy::prelude::*;
use bevy::render::render_resource::{
    AsBindGroup, Extent3d, RenderPipelineDescriptor, ShaderType, SpecializedMeshPipelineError,
    TextureDimension, TextureFormat,
};
use bevy::shader::ShaderRef;
use bevy::window::PrimaryWindow;
use spatial_viewer_ui::hud_style::{
    srgb, HudFonts, HudIcon, HudInteraction, HudKey, HudTheme, TextRole, NOTO_SANS_MONO,
};
use spatial_viewer_ui::{
    Animation, AnimationSettings, ContextMenu, HudVisibility, InterfaceScale, PlaybackSettings,
};

use crate::discovery_previews::discover_trilinear_sampler;
use crate::folders::BillboardHover;
use crate::image_loading::MediaBillboard;
use crate::image_morph::{ImageMorph, MORPH_CHANNEL};
use crate::manual_spacing::SelectionState;
use crate::media_settings::{MediaSettings, VideoFileSettings};
use crate::scene_pointer::{PointerSurface, PointerTarget, Region, RegionShape, ScenePointer};
use crate::video_controls::{
    video_duration_seconds, ScrubGrab, StripSlider, VideoControlsOwner, VideoControlsState,
    VideoPlaybackControl, VideoStripStatus,
};
pub(crate) use crate::video_strip_layout::VideoStripPart;
use crate::video_strip_layout::{
    place_morph_strip, place_strip, place_strip_on_picture, SliderSpan, StripLayout,
    StripPlacement, CHARACTER_WIDTH, GROOVE_RADIUS, ICON_SIZE, KEY_RADIUS, KNOB_RADIUS,
};
use crate::{ExplorerScene, FlyCamera};

/// Thickness of a face's outline.
const RIM_THICKNESS: f32 = 1.5;
/// Growth of a knob under the pointer.
const KNOB_ENGAGED_GROWTH: f32 = 1.5;
/// Room around a drawn face for the edge its outline shares with the scene.
const FACE_MARGIN: f32 = 1.0;

/// Side of an atlas cell in strip-local pixels, and in texels at each mip
/// level. Every level is drawn at its own size rather than filtered down, and
/// the second one down is as large as the strip shows it.
const ATLAS_CELL: f32 = 16.0;
const ATLAS_CELL_TEXELS: [u32; 6] = [128, 64, 32, 16, 8, 4];
/// Characters in the atlas, in the order of their cells. The icons follow.
const ATLAS_CHARACTERS: &str = "0123456789:/";
const ATLAS_ICONS: [HudIcon; 4] = [
    HudIcon::Play,
    HudIcon::Pause,
    HudIcon::Volume,
    HudIcon::VolumeOff,
];
const ATLAS_CELLS: u32 = ATLAS_CHARACTERS.len() as u32 + ATLAS_ICONS.len() as u32;
/// Largest size of the time's font, for one with narrow digits.
const TIME_FONT_SIZE_MAX: f32 = 13.5;

/// How far in front of the strip the time over a dragged knob is, so it is
/// drawn over the volume popup.
const BUBBLE_Z: f32 = 4.0;

pub(crate) struct VideoStripPlugin;

impl Plugin for VideoStripPlugin {
    fn build(&self, app: &mut App) {
        embedded_asset!(app, "video_strip.wgsl");
        app.add_plugins(MaterialPlugin::<StripMaterial>::default());
    }
}

/// What one video's strip shows. Its `VideoControlsOwner`, its `StripLayout`
/// and what the pointer can be on sit alongside, on the root of its faces.
#[derive(Component)]
pub(crate) struct VideoStripRoot(VideoStripStatus);

impl VideoStripRoot {
    /// See [`VideoStripPart::pressable`].
    pub(crate) fn controls<'a>(
        &'a self,
        layout: &'a StripLayout,
    ) -> impl Iterator<Item = (VideoStripPart, Rect)> + 'a {
        VideoStripPart::pressable(layout, &self.0)
    }
}

impl VideoStripPart {
    /// The parts drawn apart, each with what is on it.
    const FACES: [Self; 3] = [Self::Panel, Self::VolumePopupPanel, Self::TimeBubble];

    /// The control at `point` of a strip laid out as `layout`. The panels are
    /// among them so a press between controls is still the strip's, never the
    /// video's behind it.
    fn at(point: Vec2, layout: &StripLayout, status: &VideoStripStatus) -> Option<Self> {
        Self::pressable(layout, status)
            .find(|(_, region)| region.contains(point))
            .map(|(part, _)| part)
    }

    /// The controls that are there and where. Where they overlap, the first
    /// is on top.
    fn pressable<'a>(
        layout: &'a StripLayout,
        status: &'a VideoStripStatus,
    ) -> impl Iterator<Item = (Self, Rect)> + 'a {
        [
            Self::VolumePopupPanel,
            Self::TimelineKnob,
            Self::TimelineTrack,
            Self::PlayPauseButton,
            Self::SpeakerButton,
            Self::Panel,
        ]
        .into_iter()
        .filter(|part| part.shown(status))
        .map(|part| (part, layout.region(part, status.normalized_time)))
    }

    /// Parts that open the volume popup, or keep it open, while hovered.
    fn opens_volume_popup(self) -> bool {
        matches!(self, Self::SpeakerButton | Self::VolumePopupPanel)
    }

    /// Whether the part is there, to see and to press, on a strip showing
    /// `status`.
    fn shown(self, status: &VideoStripStatus) -> bool {
        match self {
            Self::VolumePopupPanel => status.volume_popup_open,
            Self::TimeBubble => status.scrubbing,
            Self::TimelineTrack | Self::TimelineKnob => status.total.is_some(),
            Self::Panel | Self::PlayPauseButton | Self::SpeakerButton => true,
        }
    }

    /// Where a face is on its strip.
    fn transform(self, layout: &StripLayout, status: &VideoStripStatus) -> Transform {
        let region = layout.region(self, status.normalized_time);
        let z = if self == Self::TimeBubble {
            BUBBLE_Z
        } else {
            0.0
        };
        Transform::from_translation(region.center().extend(z))
            .with_scale((region.size() + 2.0 * FACE_MARGIN).extend(1.0))
    }
}

/// What every strip shares.
#[derive(Resource)]
pub(crate) struct VideoStripAssets {
    quad: Handle<Mesh>,
    /// The time's characters and the icons, drawn in `font`.
    atlas: Handle<Image>,
    font: Option<AssetId<Font>>,
}

impl VideoStripAssets {
    pub(crate) fn new(meshes: &mut Assets<Mesh>) -> Self {
        Self {
            quad: meshes.add(Rectangle::new(1.0, 1.0)),
            atlas: Handle::default(),
            font: None,
        }
    }
}

/// Draws one face of a strip, in two quads as the Discover panel is: a solid
/// one, in the opaque passes and the prepasses temporal upscaling reads, and
/// one that blends the edge the outline shares with the scene.
#[derive(Asset, TypePath, AsBindGroup, Clone, Debug, PartialEq)]
pub(crate) struct StripMaterial {
    #[uniform(0)]
    face: StripFace,
    #[texture(1)]
    #[sampler(2)]
    atlas: Handle<Image>,
}

impl Material for StripMaterial {
    fn fragment_shader() -> ShaderRef {
        "embedded://spatial_viewer/video_strip.wgsl".into()
    }

    fn prepass_fragment_shader() -> ShaderRef {
        Self::fragment_shader()
    }

    fn alpha_mode(&self) -> AlphaMode {
        if self.face.quad.w > 0.5 {
            AlphaMode::Premultiplied
        } else {
            // The shader decides what to discard.
            AlphaMode::Mask(0.5)
        }
    }

    fn enable_shadows() -> bool {
        false
    }

    fn specialize(
        _pipeline: &MaterialPipeline,
        descriptor: &mut RenderPipelineDescriptor,
        _layout: &MeshVertexBufferLayoutRef,
        _key: MaterialPipelineKey<Self>,
    ) -> Result<(), SpecializedMeshPipelineError> {
        descriptor.primitive.cull_mode = None;
        Ok(())
    }
}

/// An icon on a face; see `video_strip.wgsl`, as for the other two.
#[derive(ShaderType, Clone, Copy, Debug, Default, PartialEq)]
struct FaceIcon {
    place: Vec4,
    ink: Vec4,
    key: Vec4,
}

#[derive(ShaderType, Clone, Copy, Debug, Default, PartialEq)]
struct FaceLabel {
    place: Vec4,
    ink: Vec4,
    characters: UVec4,
}

#[derive(ShaderType, Clone, Copy, Debug, Default, PartialEq)]
struct StripFace {
    top: Vec4,
    bottom: Vec4,
    rim: Vec4,
    groove: Vec4,
    fill: Vec4,
    knob: Vec4,
    body: Vec4,
    slider: Vec4,
    reading: Vec4,
    icons: [FaceIcon; 2],
    labels: [FaceLabel; 3],
    quad: Vec4,
}

impl StripFace {
    /// The face `part` is drawn as.
    fn of(
        part: VideoStripPart,
        layout: &StripLayout,
        status: &VideoStripStatus,
        theme: &HudTheme,
    ) -> Self {
        let region = layout.region(part, status.normalized_time);
        let mut face = Self::blank(region.size(), status.engaged.is_some(), theme);
        match part {
            VideoStripPart::Panel => {
                face.set_slider(
                    layout.timeline(),
                    Vec2::ZERO,
                    status.total.is_some().then_some(status.normalized_time),
                    status.state_of(&[VideoStripPart::TimelineTrack, VideoStripPart::TimelineKnob]),
                );
                let play = if status.playing {
                    HudIcon::Pause
                } else {
                    HudIcon::Play
                };
                let speaker = if status.muted {
                    HudIcon::VolumeOff
                } else {
                    HudIcon::Volume
                };
                face.icons = [
                    (VideoStripPart::PlayPauseButton, play, HudKey::raised()),
                    (VideoStripPart::SpeakerButton, speaker, HudKey::flat()),
                ]
                .map(|(button, icon, key)| {
                    let center = layout.region(button, 0.0).center();
                    FaceIcon::new(center, icon, key, status.state_of(&[button]), theme)
                });
                let ink = srgb(theme.ink.primary);
                let faint = srgb(theme.ink.secondary).lerp(ink, 0.35);
                let padding = layout.time_characters.saturating_sub(status.elapsed.len());
                face.labels = [
                    layout.elapsed_time_x().map(|x| {
                        let x = x + padding as f32 * CHARACTER_WIDTH;
                        FaceLabel::new(x, &status.elapsed, ink)
                    }),
                    layout.separator_x().map(|x| FaceLabel::new(x, "/", faint)),
                    layout
                        .total_time_x()
                        .zip(status.total.as_deref())
                        .map(|(x, total)| FaceLabel::new(x, total, faint)),
                ]
                .map(Option::unwrap_or_default);
            }
            VideoStripPart::VolumePopupPanel => face.set_slider(
                layout.volume(),
                region.center(),
                Some(status.volume),
                status.state_of(&[part]),
            ),
            _ => {
                let width = status.elapsed.len() as f32 * CHARACTER_WIDTH;
                let ink = srgb(theme.ink.primary);
                face.labels[0] = FaceLabel::new(-width * 0.5, &status.elapsed, ink);
            }
        }
        face
    }

    /// A raised pill with an outline that lights up like that of the Discover
    /// panel's drag bar. The panel itself does not, unlike the bar's: that
    /// would take contrast from the time and the icons on it.
    fn blank(size: Vec2, engaged: bool, theme: &HudTheme) -> Self {
        let raised = &theme.surface.raised;
        let (mark, rim) = if engaged {
            (srgb(theme.ink.primary), 0.9)
        } else {
            (srgb(theme.ink.secondary), 0.45)
        };
        Self {
            top: srgb(raised.top),
            bottom: srgb(raised.bottom),
            rim: mark.truncate().extend(rim),
            groove: srgb(theme.surface.sunken.bottom),
            fill: srgb(theme.meter.matrix.lit),
            knob: srgb(theme.meter.matrix.core),
            body: size.extend(RIM_THICKNESS).extend(KEY_RADIUS),
            quad: Vec4::new(FACE_MARGIN, ATLAS_CELL, CHARACTER_WIDTH, 0.0),
            ..default()
        }
    }

    /// Draws `span`, in strip-local space, on a face centered on `center`:
    /// an empty groove without a reading.
    fn set_slider(
        &mut self,
        span: SliderSpan,
        center: Vec2,
        reading: Option<f32>,
        state: HudInteraction,
    ) {
        let [start, end] = [0.0, 1.0].map(|end| span.at(end) - center);
        self.slider = Vec4::new(start.x, start.y, end.x, end.y);
        let grown = if state.engaged() {
            KNOB_ENGAGED_GROWTH
        } else {
            0.0
        };
        self.reading = Vec4::new(
            reading.unwrap_or(0.0).clamp(0.0, 1.0),
            GROOVE_RADIUS,
            reading.map_or(0.0, |_| KNOB_RADIUS + grown),
            0.0,
        );
    }

    fn material(self, edge: bool, atlas: &Handle<Image>) -> StripMaterial {
        let mut face = self;
        face.quad.w = f32::from(u8::from(edge));
        StripMaterial {
            face,
            atlas: atlas.clone(),
        }
    }
}

impl FaceIcon {
    /// `icon` on `key`: a raised one always shows, a flat one under the
    /// pointer alone.
    fn new(
        center: Vec2,
        icon: HudIcon,
        key: HudKey,
        state: HudInteraction,
        theme: &HudTheme,
    ) -> Self {
        let raised = srgb(theme.surface.raised.top);
        let light = srgb(theme.ink.primary);
        let face = if state.pressed {
            srgb(theme.surface.sunken.top)
        } else if state.hovered {
            raised.lerp(light, 0.24)
        } else {
            raised.lerp(light, 0.1)
        };
        let shown = key == HudKey::raised() || state.engaged();
        let cell = ATLAS_ICONS.iter().position(|other| *other == icon);
        let cell = ATLAS_CHARACTERS.len() + cell.expect("the atlas has the strip's icons");
        Self {
            place: center.extend(ICON_SIZE).extend(cell as f32),
            ink: srgb(key.ink(theme, state)),
            key: face.truncate().extend(f32::from(u8::from(shown))),
        }
    }
}

impl FaceLabel {
    /// `text`, of the atlas's characters, from `x` rightward.
    fn new(x: f32, text: &str, ink: Vec4) -> Self {
        let mut characters = [0u32; 4];
        for (place, character) in text.chars().enumerate() {
            let cell = ATLAS_CHARACTERS.find(character).unwrap_or(0) as u32;
            if let Some(word) = characters.get_mut(place / 8) {
                *word |= cell << (place % 8 * 4);
            }
        }
        Self {
            place: Vec4::new(x, 0.0, text.len() as f32, 0.0),
            ink,
            characters: characters.into(),
        }
    }
}

/// Coverage of the time's characters and the icons, one square cell each in
/// one row, at every size they are shown.
fn strip_atlas(font: &FontArc) -> Image {
    let mut data = Vec::new();
    for texels in ATLAS_CELL_TEXELS {
        let row = (texels * ATLAS_CELLS) as usize;
        let mut level = vec![0u8; row * texels as usize];
        let mut put = |cell: usize, x: i32, y: i32, coverage: u8| {
            let side = texels as i32;
            if (0..side).contains(&x) && (0..side).contains(&y) {
                let at = y as usize * row + cell * texels as usize + x as usize;
                level[at] = level[at].max(coverage);
            }
        };

        let zoom = texels as f32 / ATLAS_CELL;
        // Digits as wide as the slot of a character, unless that is too tall.
        let unit = font.as_scaled(1.0);
        let em = font
            .units_per_em()
            .map_or(1.0, |units| font.height_unscaled() / units);
        let digit = unit.h_advance(font.glyph_id('0')) * em;
        let size = (CHARACTER_WIDTH / digit).min(TIME_FONT_SIZE_MAX) * em * zoom;
        let scaled = font.as_scaled(size);
        // Centered on the height of a digit.
        let zero = font.glyph_id('0').with_scale(size);
        let middle = font.outline_glyph(zero).map_or(0.0, |outline| {
            let bounds = outline.px_bounds();
            (bounds.min.y + bounds.max.y) * 0.5
        });
        for (cell, character) in ATLAS_CHARACTERS.chars().enumerate() {
            let id = font.glyph_id(character);
            let left = (texels as f32 - scaled.h_advance(id)) * 0.5;
            let at = ab_glyph::point(left, texels as f32 * 0.5 - middle);
            let Some(outline) = font.outline_glyph(id.with_scale_and_position(size, at)) else {
                continue;
            };
            let corner = outline.px_bounds().min;
            outline.draw(|x, y, coverage| {
                let x = corner.x as i32 + x as i32;
                let y = corner.y as i32 + y as i32;
                put(cell, x, y, (coverage.clamp(0.0, 1.0) * 255.0).round() as u8);
            });
        }
        for (place, icon) in ATLAS_ICONS.into_iter().enumerate() {
            let cell = ATLAS_CHARACTERS.len() + place;
            for (index, coverage) in icon.mask(texels).into_iter().enumerate() {
                let index = index as i32;
                put(cell, index % texels as i32, index / texels as i32, coverage);
            }
        }
        data.extend_from_slice(&level);
    }
    let mut image = Image::new_uninit(
        Extent3d {
            width: ATLAS_CELL_TEXELS[0] * ATLAS_CELLS,
            height: ATLAS_CELL_TEXELS[0],
            depth_or_array_layers: 1,
        },
        TextureDimension::D2,
        TextureFormat::R8Unorm,
        RenderAssetUsages::default(),
    );
    image.texture_descriptor.mip_level_count = ATLAS_CELL_TEXELS.len() as u32;
    image.data = Some(data);
    image.sampler = discover_trilinear_sampler();
    image
}

/// Draws the strips' characters in the font the HUD shows numbers in, and
/// again whenever that changes.
pub(crate) fn draw_strip_atlas(
    theme: Res<HudTheme>,
    hud_fonts: Res<HudFonts>,
    fonts: Res<Assets<Font>>,
    mut assets: ResMut<VideoStripAssets>,
    mut images: ResMut<Assets<Image>>,
) {
    if assets.font.is_some() && !theme.is_changed() && !hud_fonts.is_changed() {
        return;
    }
    let wanted = hud_fonts.text_font(&theme, TextRole::Mono).font;
    let Some((id, font)) = [wanted, NOTO_SANS_MONO].into_iter().find_map(|handle| {
        let font = fonts.get(&handle)?;
        let font = FontArc::try_from_vec(font.data.to_vec()).ok()?;
        Some((handle.id(), font))
    }) else {
        return;
    };
    if assets.font != Some(id) {
        assets.font = Some(id);
        assets.atlas = images.add(strip_atlas(&font));
    }
}

type StripCameraQuery<'w, 's> = Query<
    'w,
    's,
    (&'static Camera, &'static Transform, &'static Projection),
    (With<FlyCamera>, Without<VideoStripRoot>),
>;

type StripRootQuery<'w, 's> = Query<
    'w,
    's,
    (
        Entity,
        &'static VideoControlsOwner,
        &'static mut VideoStripRoot,
        &'static mut Transform,
        &'static mut Visibility,
        &'static mut StripLayout,
        &'static mut PointerSurface,
    ),
    (Without<FlyCamera>, Without<MediaBillboard>),
>;

type StripFaceQuery<'w, 's> = Query<
    'w,
    's,
    (
        &'static VideoStripPart,
        &'static ChildOf,
        &'static mut Transform,
        &'static mut Visibility,
        &'static StripFaceMaterials,
    ),
    Without<VideoStripRoot>,
>;

/// Materials of a face's solid quad and of its edge.
#[derive(Component)]
pub(crate) struct StripFaceMaterials([Handle<StripMaterial>; 2]);

/// What new strips are made from.
#[derive(SystemParam)]
pub(crate) struct StripSpawner<'w, 's> {
    commands: Commands<'w, 's>,
    assets: Res<'w, VideoStripAssets>,
    materials: ResMut<'w, Assets<StripMaterial>>,
}

/// Pointer input on strips: hovering one keeps it revealed, a press on a
/// control acts on its video, and a live slider drag follows the pointer
/// along that slider, even past its ends.
pub(crate) fn handle_video_strip_input(
    pointer: Res<ScenePointer>,
    strips: Query<(&VideoControlsOwner, &VideoStripRoot, &StripLayout)>,
    billboards: Query<&MediaBillboard>,
    mut playback: VideoPlaybackControl,
    mut morph: ResMut<ImageMorph>,
) {
    let mut was_on = None;
    if playback.state().pointed_at() {
        was_on = playback.state_and_settings().0.point_away();
    }
    if morph
        .video()
        .is_some_and(|video| video.controls.pointed_at())
    {
        if let Some(video) = morph.video_mut() {
            was_on = video.controls.point_away();
        }
    }
    let Some(hit) = pointer.target() else {
        return;
    };
    let PointerTarget::Surface(strip) = hit.target else {
        return;
    };
    let Ok((&owner, VideoStripRoot(status), layout)) = strips.get(strip) else {
        return;
    };
    let reading = |slider: StripSlider| {
        let span = match slider {
            StripSlider::Timeline => layout.timeline(),
            StripSlider::Volume => layout.volume(),
        };
        span.reading(hit.local)
    };

    if let Some(video) = morph.video_mut() {
        if let Some((_, slider)) = video.controls.dragged_slider() {
            let settings = playback.media_settings_mut();
            video.controls.drag_slider_to(reading(slider), settings);
            return;
        }
    }
    if let Some((_, slider)) = playback.state().dragged_slider() {
        let (controls, settings) = playback.state_and_settings();
        controls.drag_slider_to(reading(slider), settings);
        return;
    }

    // A right-drag look sweeps strips under the look crosshair, where the
    // pointer is parked: that hovers them too.
    let pressed = pointer.pressed().is_some();
    // A control held stays the one pressed, wherever the pointer went since.
    let part = if pointer.holds() && !pressed {
        was_on
    } else {
        VideoStripPart::at(hit.local, layout, status)
    };
    let Some(part) = part else {
        return;
    };
    let (controls, settings, key, id) = match owner {
        VideoControlsOwner::Morph => {
            let Some(video) = morph.video_mut() else {
                return;
            };
            (
                &mut video.controls,
                playback.media_settings_mut(),
                &video.clip.settings_key,
                MORPH_CHANNEL,
            )
        }
        VideoControlsOwner::Billboard(id) => {
            let Some(billboard) = billboards.iter().find(|b| b.image_id == id) else {
                return;
            };
            if pressed
                && matches!(
                    part,
                    VideoStripPart::PlayPauseButton
                        | VideoStripPart::TimelineKnob
                        | VideoStripPart::TimelineTrack
                )
            {
                if playback.lacks_ffmpeg() {
                    return;
                }
                playback.started(billboard);
            }
            let (controls, settings) = playback.state_and_settings();
            (controls, settings, &billboard.settings_key, id)
        }
    };
    controls.reveal(id);
    controls.point_at(id, part, pointer.holds());
    if part.opens_volume_popup() {
        controls.hover_volume(id);
    }
    if !pressed {
        return;
    }
    match part {
        VideoStripPart::PlayPauseButton => controls.toggle_playing(id),
        VideoStripPart::TimelineTrack => {
            controls.begin_scrub(id, ScrubGrab::Track(reading(StripSlider::Timeline)));
        }
        VideoStripPart::TimelineKnob => {
            controls.begin_scrub(id, ScrubGrab::Knob(reading(StripSlider::Timeline)));
        }
        VideoStripPart::SpeakerButton => settings.update(key, VideoFileSettings::toggle_mute),
        VideoStripPart::VolumePopupPanel => {
            controls.begin_volume_drag(id, key, reading(StripSlider::Volume), settings);
        }
        _ => {}
    }
}

/// Spawns a strip for every video that should show one, despawns the rest,
/// and places each against its video: following the part of it on screen
/// while [`Animation::VideoStripFollowing`] plays, fixed on it otherwise.
/// Runs after billboards are faced and hidden for the frame and uses the
/// camera's fresh `Transform`, so strips never trail a moving view or a
/// dragged video.
#[allow(clippy::too_many_arguments)]
pub(crate) fn sync_video_strips(
    mut spawner: StripSpawner,
    animations: Res<AnimationSettings>,
    controls_state: Res<VideoControlsState>,
    media_settings: Res<MediaSettings>,
    playback_settings: Res<PlaybackSettings>,
    selection: Res<SelectionState>,
    scene: Res<ExplorerScene>,
    menu: Res<ContextMenu<crate::billboard_menu::BillboardMenuCommand>>,
    window_query: Query<&Window, With<PrimaryWindow>>,
    interface_scale: Res<InterfaceScale>,
    camera_query: StripCameraQuery,
    billboards: Query<(&MediaBillboard, &Transform, &Visibility), Without<VideoStripRoot>>,
    mut roots: StripRootQuery,
    hud: Res<HudVisibility>,
    morph: Res<ImageMorph>,
    hover: Res<BillboardHover>,
) {
    let (Ok(window), Ok((camera, camera_transform, projection))) =
        (window_query.single(), camera_query.single())
    else {
        return;
    };
    let window_size = interface_scale.desktop_size(window);
    let near = match projection {
        Projection::Perspective(perspective) => perspective.near,
        Projection::Orthographic(orthographic) => orthographic.near,
        Projection::Custom(_) => 0.1,
    };
    let mut shown: Vec<_> = billboards
        .iter()
        // None while the interface is hidden.
        .filter(|(billboard, _, visibility)| {
            let id = billboard.image_id;
            // Hidden ones are sliced away or behind the camera.
            !hud.hidden
                && billboard.is_video
                && **visibility != Visibility::Hidden
                && (selection.is_selected(id) || controls_state.strip_revealed(id))
        })
        .collect();
    // The strip under the pointer is in front of any it overlaps.
    shown.sort_by_key(|(billboard, ..)| {
        let id = billboard.image_id;
        (controls_state.engaged_part(id).is_some(), id)
    });
    let strips = shown.len() as f32;
    let mut wanted: HashMap<VideoControlsOwner, _> = shown
        .into_iter()
        .enumerate()
        .filter_map(|(place, (billboard, transform, _))| {
            let id = billboard.image_id;
            let half_extents = billboard.content_half_extents(scene.billboard_world_size);
            let placement = if animations.plays(Animation::VideoStripFollowing) {
                place_strip(
                    camera,
                    camera_transform,
                    near,
                    transform,
                    half_extents,
                    window_size,
                    place as f32 / strips,
                )
            } else {
                Some(place_strip_on_picture(transform, half_extents))
            };
            let in_use = controls_state.strip_revealed(id)
                || hover.image_id() == Some(id)
                || selection.only_image() == Some(id);
            if !in_use && placement.is_some_and(|placement| !placement.fits_picture) {
                return None;
            }
            let status = controls_state.strip_status(
                id,
                video_duration_seconds(billboard),
                playback_settings.remember_position,
                &media_settings.video(&billboard.settings_key),
            );
            Some((VideoControlsOwner::Billboard(id), (placement, status)))
        })
        .collect();

    if let Some(video) = morph.video().filter(|video| {
        !hud.hidden && !menu.is_open() && video.controls.strip_revealed(MORPH_CHANNEL)
    }) {
        let placement = place_morph_strip(
            camera,
            camera_transform,
            near,
            window_size,
            interface_scale.ui(),
        );
        let status = video.controls.strip_status(
            MORPH_CHANNEL,
            None,
            false,
            &media_settings.video(&video.clip.settings_key),
        );
        wanted.insert(VideoControlsOwner::Morph, (placement, status));
    }

    for (entity, owner, mut root, mut transform, mut visibility, mut layout, mut surface) in
        &mut roots
    {
        let Some((placement, status)) = wanted.remove(owner) else {
            spawner.commands.entity(entity).despawn();
            continue;
        };
        match placement {
            Some(placement) => {
                transform.set_if_neq(placement.transform);
                visibility.set_if_neq(Visibility::Inherited);
                layout.set_if_neq(strip_layout(&placement, &status));
                surface.set_if_neq(pointer_surface(&layout, &status));
            }
            None => {
                visibility.set_if_neq(Visibility::Hidden);
            }
        }
        root.0 = status;
    }
    for (owner, (placement, status)) in wanted {
        // One out of sight is made once it comes into view.
        if let Some(placement) = placement {
            spawner.spawn(owner, &placement, status);
        }
    }
}

fn strip_layout(placement: &StripPlacement, status: &VideoStripStatus) -> StripLayout {
    StripLayout {
        width: placement.width,
        time_characters: (status.elapsed.len()).max(status.total.as_ref().map_or(0, String::len)),
        has_total: status.total.is_some(),
        popups_upward: placement.popups_upward,
    }
}

/// The faces of a strip, on the plane they are drawn on, for the pointer to be
/// on. The speaker button reaches the popup standing over it, so the pointer
/// can go from one to the other without leaving the strip.
fn pointer_surface(layout: &StripLayout, status: &VideoStripStatus) -> PointerSurface {
    let popup = [
        VideoStripPart::VolumePopupPanel,
        VideoStripPart::SpeakerButton,
    ];
    let popup = popup.into_iter().filter(|_| status.volume_popup_open);
    [VideoStripPart::Panel]
        .into_iter()
        .chain(popup)
        .map(|part| layout.region(part, status.normalized_time))
        .fold(PointerSurface::default(), |surface, region| {
            surface.with(Region::Control, RegionShape::Rect(region))
        })
}

/// Lays out every strip's faces for its current width and its video's clock
/// and volume, and draws them in the theme's colors.
pub(crate) fn layout_video_strip_parts(
    theme: Res<HudTheme>,
    assets: Res<VideoStripAssets>,
    mut materials: ResMut<Assets<StripMaterial>>,
    roots: Query<(&VideoStripRoot, &StripLayout)>,
    mut faces: StripFaceQuery,
) {
    for (part, strip, mut transform, mut visibility, StripFaceMaterials(handles)) in &mut faces {
        let Ok((VideoStripRoot(status), layout)) = roots.get(strip.parent()) else {
            continue;
        };
        if !part.shown(status) {
            visibility.set_if_neq(Visibility::Hidden);
            continue;
        }
        visibility.set_if_neq(Visibility::Inherited);
        transform.set_if_neq(part.transform(layout, status));
        let face = StripFace::of(*part, layout, status, &theme);
        for (handle, edge) in handles.iter().zip([false, true]) {
            let wanted = face.material(edge, &assets.atlas);
            // Only a change is sent to the GPU.
            if materials.get(handle).is_some_and(|shown| *shown != wanted) {
                if let Some(material) = materials.get_mut(handle) {
                    *material = wanted;
                }
            }
        }
    }
}

impl StripSpawner<'_, '_> {
    /// Makes a strip. `layout_video_strip_parts` lays it out this same frame.
    fn spawn(
        &mut self,
        owner: VideoControlsOwner,
        placement: &StripPlacement,
        status: VideoStripStatus,
    ) {
        let layout = strip_layout(placement, &status);
        let root = self
            .commands
            .spawn((
                placement.transform,
                Visibility::Inherited,
                layout,
                pointer_surface(&layout, &status),
                owner,
                VideoStripRoot(status),
                Name::new(format!("video controls {owner:?}")),
            ))
            .id();
        for part in VideoStripPart::FACES {
            let [solid, edge] = [false, true].map(|edge| {
                let face = StripFace::default();
                self.materials.add(face.material(edge, &self.assets.atlas))
            });
            let quad = Mesh3d(self.assets.quad.clone());
            self.commands
                .spawn((
                    Transform::default(),
                    Visibility::Hidden,
                    part,
                    quad.clone(),
                    MeshMaterial3d(solid.clone()),
                    StripFaceMaterials([solid, edge.clone()]),
                    ChildOf(root),
                ))
                .with_child((quad, MeshMaterial3d(edge)));
        }
    }
}

/// The strip of a video that has not begun, and where its timeline is.
#[cfg(test)]
pub(crate) fn strip_for_test(id: usize) -> (impl Bundle, SliderSpan) {
    let layout = tests::layout();
    let status = VideoStripStatus {
        volume_popup_open: false,
        ..tests::status(0.0, 1.0)
    };
    let surface = pointer_surface(&layout, &status);
    let owner = VideoControlsOwner::Billboard(id);
    let timeline = layout.timeline();
    ((owner, VideoStripRoot(status), layout, surface), timeline)
}

#[cfg(test)]
mod tests {
    use super::*;

    pub(super) fn status(normalized_time: f32, volume: f32) -> VideoStripStatus {
        VideoStripStatus {
            normalized_time,
            playing: false,
            elapsed: "0:15".into(),
            total: Some("1:00".into()),
            volume,
            muted: false,
            volume_popup_open: true,
            scrubbing: false,
            engaged: None,
        }
    }

    pub(super) fn layout() -> StripLayout {
        StripLayout {
            width: 500.0,
            time_characters: 4,
            has_total: true,
            popups_upward: true,
        }
    }

    fn themes() -> [HudTheme; 2] {
        spatial_theme::ThemeRegistry::IDS
            .map(|id| HudTheme(spatial_theme::ThemeRegistry::get(id).unwrap()))
    }

    fn icon_cell(icon: HudIcon) -> f32 {
        let place = ATLAS_ICONS.iter().position(|other| *other == icon);
        (ATLAS_CHARACTERS.len() + place.unwrap()) as f32
    }

    /// WCAG contrast of two sRGB colors.
    fn contrast(a: Vec4, b: Vec4) -> f32 {
        let luminance = |color: Vec4| {
            let linear = color.truncate().to_array().map(|channel| {
                if channel <= 0.04045 {
                    channel / 12.92
                } else {
                    ((channel + 0.055) / 1.055).powf(2.4)
                }
            });
            Vec3::from(linear).dot(Vec3::new(0.2126, 0.7152, 0.0722)) + 0.05
        };
        let (a, b) = (luminance(a), luminance(b));
        a.max(b) / a.min(b)
    }

    #[test]
    fn a_face_shows_the_time_the_volume_and_the_state() {
        let (layout, theme) = (layout(), HudTheme::default());
        let mut status = status(0.25, 0.75);
        let face = |status: &_, part| StripFace::of(part, &layout, status, &theme);
        let panel = face(&status, VideoStripPart::Panel);
        assert_eq!(panel.reading.x, 0.25);
        let [start, end] = [0.0, 1.0].map(|end| layout.timeline().at(end));
        assert_eq!(panel.slider, Vec4::new(start.x, start.y, end.x, end.y));
        assert_eq!(panel.icons[0].place.w, icon_cell(HudIcon::Play));
        assert_eq!(panel.icons[1].place.w, icon_cell(HudIcon::Volume));

        // The volume slider is vertical, centered on its popup.
        let popup = face(&status, VideoStripPart::VolumePopupPanel);
        assert_eq!(popup.reading.x, 0.75);
        assert_eq!(popup.slider.x, 0.0);
        assert!((popup.slider.y + popup.slider.w).abs() < 1e-3 && popup.slider.w > 0.0);

        status.playing = true;
        status.muted = true;
        let panel = face(&status, VideoStripPart::Panel);
        assert_eq!(panel.icons[0].place.w, icon_cell(HudIcon::Pause));
        assert_eq!(panel.icons[1].place.w, icon_cell(HudIcon::VolumeOff));
    }

    #[test]
    fn the_part_under_the_pointer_lights_up() {
        let (layout, theme) = (layout(), HudTheme::default());
        let panel = |engaged| {
            let status = VideoStripStatus {
                engaged,
                ..status(0.5, 0.5)
            };
            StripFace::of(VideoStripPart::Panel, &layout, &status, &theme)
        };
        let idle = panel(None);
        let hover = |part| panel(Some((part, false)));
        assert_eq!(idle.icons[1].key.w, 0.0, "a flat key");
        let speaker = hover(VideoStripPart::SpeakerButton);
        assert_eq!(speaker.icons[1].key.w, 1.0);
        assert_eq!(speaker.icons[0], idle.icons[0]);
        assert!(speaker.rim.w > idle.rim.w, "the outline lights up");
        let play = hover(VideoStripPart::PlayPauseButton);
        assert_ne!(play.icons[0].key, idle.icons[0].key);
        let pressed = panel(Some((VideoStripPart::PlayPauseButton, true)));
        assert_ne!(pressed.icons[0].key, play.icons[0].key);
        assert!(hover(VideoStripPart::TimelineTrack).reading.z > idle.reading.z);
        assert_eq!(play.reading.z, idle.reading.z);
    }

    #[test]
    fn the_volume_popup_and_the_time_under_the_pointer_come_and_go() {
        let mut status = status(0.0, 0.5);
        assert!(VideoStripPart::VolumePopupPanel.shown(&status));
        assert!(!VideoStripPart::TimeBubble.shown(&status));
        status.volume_popup_open = false;
        status.scrubbing = true;
        assert!(!VideoStripPart::VolumePopupPanel.shown(&status));
        assert!(VideoStripPart::SpeakerButton.shown(&status));
        assert!(VideoStripPart::TimeBubble.shown(&status));
        let theme = HudTheme::default();
        let bubble = StripFace::of(VideoStripPart::TimeBubble, &layout(), &status, &theme);
        // 0:15, first character lowest.
        assert_eq!(bubble.labels[0].characters.x, 0x51a0);
        assert_eq!(bubble.labels[0].place.z, 4.0);
    }

    #[test]
    fn the_controls_are_where_they_are_drawn() {
        use VideoStripPart::*;

        let layout = layout();
        let mut status = status(0.5, 0.5);
        let center = |part| layout.region(part, 0.5).center();
        let on = |point: Vec2, status: &_| {
            // Nothing is there unless the pointer can be on it.
            pointer_surface(&layout, status)
                .region_at(point)
                .and_then(|_| VideoStripPart::at(point, &layout, status))
        };
        let [popup, speaker] = [VolumePopupPanel, SpeakerButton].map(center);
        let [popup_rect, panel] = [VolumePopupPanel, Panel].map(|part| layout.region(part, 0.5));
        let between = Vec2::new(speaker.x, (popup_rect.min.y + panel.max.y) * 0.5);
        let track = layout.timeline().at(0.1);
        for (point, part) in [
            (center(PlayPauseButton), PlayPauseButton),
            (track, TimelineTrack),
            (center(TimelineKnob), TimelineKnob),
            (speaker, SpeakerButton),
            (between, SpeakerButton),
            (popup, VolumePopupPanel),
            (Vec2::new(layout.elapsed_time_x().unwrap(), 0.0), Panel),
        ] {
            assert_eq!(on(point, &status), Some(part), "{point}");
        }
        assert_eq!(on(popup - Vec2::X * 100.0, &status), None);

        status.volume_popup_open = false;
        assert_eq!(on(popup, &status), None);
        assert_eq!(on(between, &status), None);
        status.total = None;
        assert_eq!(on(track, &status), Some(Panel));
    }

    #[test]
    fn every_theme_keeps_the_strip_readable() {
        for theme in themes() {
            for engaged in [None, Some((VideoStripPart::Panel, false))] {
                let status = VideoStripStatus {
                    engaged,
                    ..status(0.5, 0.5)
                };
                let face = StripFace::of(VideoStripPart::Panel, &layout(), &status, &theme);
                for panel in [face.top, face.bottom] {
                    assert_eq!(panel.w, 1.0, "no frame shows through");
                    assert!(contrast(face.labels[0].ink, panel) >= 4.5, "{}", theme.name);
                    assert!(contrast(face.labels[2].ink, panel) >= 4.5, "{}", theme.name);
                    assert!(contrast(face.icons[1].ink, panel) >= 3.0, "{}", theme.name);
                }
                assert!(contrast(face.icons[0].ink, face.icons[0].key) >= 4.5);
                assert!(contrast(face.fill, face.groove) >= 3.0, "{}", theme.name);
                assert!(contrast(face.knob, face.groove) >= 3.0, "{}", theme.name);
            }
        }
    }

    /// An app that shows the strips of selected videos, and its camera.
    fn strip_app() -> (App, Entity) {
        use crate::test_fixtures;

        let mut app = test_fixtures::scene_app();
        app.init_resource::<HudTheme>()
            .init_resource::<VideoControlsState>()
            .init_resource::<ContextMenu<crate::billboard_menu::BillboardMenuCommand>>()
            .init_resource::<Assets<StripMaterial>>()
            .insert_resource(VideoStripAssets::new(&mut Assets::default()))
            .add_systems(
                Update,
                (sync_video_strips, layout_video_strip_parts).chain(),
            );
        let size = UVec2::new(1600, 900);
        test_fixtures::spawn_primary_window(app.world_mut(), size, None);
        let camera = test_fixtures::camera_at(Transform::from_xyz(0.0, 0.0, 14.0))
            .with_perspective(PerspectiveProjection {
                aspect_ratio: 1600.0 / 900.0,
                ..default()
            })
            .with_viewport(size)
            .spawn(app.world_mut());
        (app, camera)
    }

    #[test]
    fn a_strip_keeps_its_size_at_every_ui_size() {
        let strip_at = |percent: f32| {
            let (mut app, _) = strip_app();
            let scale = InterfaceScale::new(1.0, spatial_viewer_ui::UiSize::new(percent));
            app.insert_resource(scale);
            let world = app.world_mut();
            let mut windows = world.query::<&mut Window>();
            let mut window = windows.single_mut(world).unwrap();
            window.resolution.set_scale_factor(scale.ui());
            select_square_videos(&mut app, &[(1, Vec3::ZERO)]);
            app.update();
            let world = app.world_mut();
            let mut strips = world.query_filtered::<&Transform, With<VideoStripRoot>>();
            *strips.single(world).unwrap()
        };
        let usual = strip_at(100.0);
        for percent in [75.0, 150.0, 200.0] {
            assert_eq!(strip_at(percent), usual, "{percent}");
        }
    }

    fn select_square_videos(app: &mut App, videos: &[(usize, Vec3)]) {
        for &(id, position) in videos {
            let point = crate::test_fixtures::point_with(id, position, |point| {
                point.source_size = Some(UVec2::splat(640));
            });
            let (video, _) = crate::image_loading::make_test_resident(app.world_mut(), point);
            let mut billboard = app.world_mut().get_mut::<MediaBillboard>(video).unwrap();
            billboard.is_video = true;
            billboard.duration_seconds = Some(75.0);
            app.world_mut()
                .entity_mut(video)
                .insert(Visibility::Inherited);
        }
        app.world_mut()
            .resource_mut::<SelectionState>()
            .select_only_images(videos.iter().map(|(id, _)| *id));
    }

    #[test]
    fn overlapping_strips_are_at_different_depths_the_pointed_one_in_front() {
        let (mut app, _) = strip_app();
        let videos = [1, 2, 3].map(|id| (id, Vec3::X * id as f32 * 0.4));
        select_square_videos(&mut app, &videos);
        for pointed in [1, 2, 3] {
            app.world_mut()
                .resource_mut::<VideoControlsState>()
                .point_at(pointed, VideoStripPart::Panel, false);
            app.update();
            let world = app.world_mut();
            let mut depths: Vec<_> = world
                .query_filtered::<(&VideoControlsOwner, &Transform), With<VideoStripRoot>>()
                .iter(world)
                .map(|(owner, transform)| (transform.translation.z, *owner))
                .collect();
            depths.sort_by(|left, right| right.0.total_cmp(&left.0));
            assert_eq!(depths[0].1, VideoControlsOwner::Billboard(pointed));
            assert!(depths[0].0 > depths[1].0 && depths[1].0 > depths[2].0);
        }
    }

    #[test]
    fn a_strip_keeps_up_with_its_video_and_the_theme() {
        let (mut app, camera) = strip_app();
        select_square_videos(&mut app, &[(7, Vec3::ZERO)]);

        // Checks every part against the strip's layout and the theme.
        let look = |app: &mut App| {
            app.update();
            let world = app.world_mut();
            let (root, layout) = world
                .query::<(&VideoStripRoot, &StripLayout)>()
                .single(world)
                .expect("one strip");
            let (status, layout) = (root.0.clone(), *layout);
            let theme = world.resource::<HudTheme>().clone();
            let mut faces = 0;
            let mut parts = world.query::<(
                &VideoStripPart,
                &Transform,
                &Visibility,
                &StripFaceMaterials,
            )>();
            for (part, transform, visibility, StripFaceMaterials(handles)) in parts.iter(world) {
                let shown = part.shown(&status);
                assert_eq!(*visibility == Visibility::Inherited, shown, "{part:?}");
                if !shown {
                    continue;
                }
                assert_eq!(*transform, part.transform(&layout, &status), "{part:?}");
                let materials = world.resource::<Assets<StripMaterial>>();
                let face = StripFace::of(*part, &layout, &status, &theme);
                assert_eq!(materials.get(&handles[0]).unwrap().face, face);
                faces += 1;
            }
            assert_eq!(faces, 1, "neither the popup nor the bubble is open");
            layout
        };
        let near = look(&mut app);
        assert!(near.total_time_x().is_some());
        let [_, classic] = themes();
        app.world_mut().insert_resource(classic);
        assert_eq!(look(&mut app), near);
        app.world_mut()
            .get_mut::<Transform>(camera)
            .unwrap()
            .translation
            .z = 60.0;
        let far = look(&mut app);
        assert!(far.width < near.width);
        assert_eq!(far.elapsed_time_x(), None);
    }

    /// [`strip_app`] with the pointer on its strips.
    fn pointer_app() -> App {
        use bevy::time::TimeUpdateStrategy;
        use std::time::Duration;

        let (mut app, _) = strip_app();
        app.add_plugins((
            bevy::transform::TransformPlugin,
            crate::scene_pointer::ScenePointerPlugin,
        ))
        .insert_resource(TimeUpdateStrategy::ManualDuration(Duration::from_millis(
            16,
        )))
        .init_resource::<crate::video_stream::VideoPlaybackState>()
        .insert_resource(crate::audio_stream::AudioPlaybackState::without_output())
        .add_systems(
            Update,
            (
                crate::video_controls::release_slider_drag,
                handle_video_strip_input,
                crate::folders::update_billboard_hover,
            )
                .chain()
                .before(sync_video_strips),
        )
        .add_systems(
            PostUpdate,
            |mut drawn: Query<(&Visibility, &mut InheritedVisibility)>| {
                for (visibility, mut inherited) in &mut drawn {
                    *inherited = if *visibility == Visibility::Hidden {
                        InheritedVisibility::HIDDEN
                    } else {
                        InheritedVisibility::VISIBLE
                    };
                }
            },
        );
        app
    }

    fn start_clock(app: &mut App, id: usize, duration_seconds: Option<f32>) {
        let world = app.world_mut();
        let (path, key, rev) = world
            .query::<&MediaBillboard>()
            .iter(world)
            .find(|video| video.image_id == id)
            .map(|video| {
                (
                    video.path.clone(),
                    video.settings_key.clone(),
                    video.primary_rev,
                )
            })
            .unwrap();
        world
            .resource_mut::<VideoControlsState>()
            .start_keyed_clock(id, &path, &key, rev, duration_seconds, 0.0);
    }

    /// The videos with a strip.
    fn strips(app: &mut App) -> Vec<usize> {
        let world = app.world_mut();
        let mut ids: Vec<_> = world
            .query_filtered::<(&VideoControlsOwner, &Visibility), With<VideoStripRoot>>()
            .iter(world)
            .filter(|(_, visibility)| **visibility != Visibility::Hidden)
            .map(|(owner, _)| match owner {
                VideoControlsOwner::Billboard(id) => *id,
                VideoControlsOwner::Morph => unreachable!(),
            })
            .collect();
        ids.sort_unstable();
        ids
    }

    fn strip_of(app: &mut App, id: usize) -> (StripLayout, GlobalTransform) {
        let world = app.world_mut();
        world
            .query::<(&VideoControlsOwner, &StripLayout, &GlobalTransform)>()
            .iter(world)
            .find(|(owner, ..)| **owner == VideoControlsOwner::Billboard(id))
            .map(|(_, layout, pose)| (*layout, *pose))
            .expect("the video has a strip")
    }

    fn on_screen(app: &mut App, at: Vec3) -> Vec2 {
        let world = app.world_mut();
        let (camera, pose) = world
            .query::<(&Camera, &GlobalTransform)>()
            .single(world)
            .unwrap();
        camera.world_to_viewport(pose, at).unwrap()
    }

    /// One frame with the pointer at `cursor`.
    fn point(app: &mut App, cursor: Option<Vec2>) {
        crate::test_fixtures::set_primary_cursor(app.world_mut(), cursor);
        app.update();
        app.world_mut()
            .resource_mut::<ButtonInput<MouseButton>>()
            .clear();
    }

    /// One frame with the pointer at `at` on the video's strip, in its pixels.
    fn point_on(app: &mut App, id: usize, at: Vec2) {
        let at = strip_of(app, id).1.transform_point(at.extend(0.0));
        let cursor = on_screen(app, at);
        point(app, Some(cursor));
    }

    fn select(app: &mut App, down: bool) {
        let button = crate::test_fixtures::mouse_button(app, spatial_viewer_ui::Action::Select);
        let mut buttons = app.world_mut().resource_mut::<ButtonInput<MouseButton>>();
        if down {
            buttons.press(button);
        } else {
            buttons.release(button);
        }
    }

    /// The pointer keeps the timeline it was pressed on, wherever it goes.
    #[test]
    fn a_timeline_drag_follows_the_pointer_past_the_strip() {
        let mut app = pointer_app();
        select_square_videos(&mut app, &[(7, Vec3::ZERO)]);
        start_clock(&mut app, 7, Some(75.0));
        app.update();

        // One frame with the pointer `along` the timeline and `y` pixels over
        // it. Tells the time and the part under the pointer.
        let point = |app: &mut App, along: f32, y: f32| {
            let timeline = strip_of(app, 7).0.timeline();
            let x = timeline.start.x + along * timeline.length;
            point_on(app, 7, Vec2::new(x, y));
            let world = app.world();
            let controls = world.resource::<VideoControlsState>();
            let time = controls.clock(7).unwrap().normalized_time();
            let engaged = controls.engaged_part(7);
            if engaged.is_some() {
                // Else the video shrinks and takes the strip from under the
                // pointer.
                let hover = world.resource::<crate::folders::BillboardHover>();
                assert_eq!(hover.image_id(), Some(7), "its strip is the video's");
            }
            (time, engaged)
        };
        assert_eq!(
            point(&mut app, 0.5, 0.0),
            (0.0, Some((VideoStripPart::TimelineTrack, false)))
        );
        select(&mut app, true);
        for (along, y, wanted) in [
            (0.5, 0.0, 0.5),
            (0.8, 0.0, 0.8),
            (1.4, 180.0, 1.0),
            (-0.4, -140.0, 0.0),
            (0.25, 180.0, 0.25),
        ] {
            let (time, engaged) = point(&mut app, along, y);
            assert!((time - wanted).abs() < 0.01, "{time}, not {wanted}");
            assert_eq!(engaged, Some((VideoStripPart::TimelineKnob, true)));
        }
        select(&mut app, false);
        point(&mut app, 0.6, 180.0);
        let (time, engaged) = point(&mut app, 0.9, 180.0);
        assert!((time - 0.25).abs() < 0.01, "let go of at 0.25, now {time}");
        assert_eq!(engaged, None);
    }

    /// Whatever control a strip further back has there.
    #[test]
    fn the_pointer_is_on_the_strip_in_front() {
        let mut app = pointer_app();
        let ids = [1, 2, 3, 4, 5, 6];
        let videos = ids.map(|id| (id, Vec3::X * id as f32 * 0.4));
        select_square_videos(&mut app, &videos);
        for id in ids {
            for part in [
                VideoStripPart::PlayPauseButton,
                VideoStripPart::TimelineKnob,
                VideoStripPart::SpeakerButton,
            ] {
                point(&mut app, None);
                point(&mut app, None);
                let (layout, pose) = strip_of(&mut app, id);
                let at = layout.region(part, 0.0).center().extend(0.0);
                let cursor = on_screen(&mut app, pose.transform_point(at));
                let in_front = ids
                    .into_iter()
                    .filter_map(|other| {
                        let (layout, pose) = strip_of(&mut app, other);
                        let panel = layout.region(VideoStripPart::Panel, 0.0);
                        let [from, to] = [panel.min, panel.max]
                            .map(|corner| pose.transform_point(corner.extend(0.0)))
                            .map(|corner| on_screen(&mut app, corner));
                        Rect::from_corners(from, to)
                            .contains(cursor)
                            .then_some((pose.translation().z, other))
                    })
                    .max_by(|left, right| left.0.total_cmp(&right.0))
                    .map(|(_, other)| other);
                point(&mut app, Some(cursor));
                let controls = app.world().resource::<VideoControlsState>();
                let on = ids
                    .into_iter()
                    .find(|id| controls.engaged_part(*id).is_some());
                assert_eq!(on, in_front, "at the {part:?} of {id}");
            }
        }
    }

    #[test]
    fn of_several_small_videos_only_those_in_use_have_a_strip() {
        let mut app = pointer_app();
        let videos = [(1, -8.0), (2, 0.0), (3, 8.0)].map(|(id, x)| (id, Vec3::X * x));
        select_square_videos(&mut app, &videos);
        let stand_at = |app: &mut App, distance: f32| {
            let world = app.world_mut();
            let mut camera = world.query_filtered::<&mut Transform, With<FlyCamera>>();
            camera.single_mut(world).unwrap().translation.z = distance;
        };
        stand_at(&mut app, 26.0);
        app.update();
        assert_eq!(strips(&mut app), [1, 2, 3], "as wide as their strips");
        stand_at(&mut app, 60.0);
        app.update();
        assert_eq!(strips(&mut app), [0; 0], "narrower than their strips");

        // Pointed at, for as long as the pointer rests there.
        let on_video = on_screen(&mut app, Vec3::ZERO);
        for _ in 0..3 {
            point(&mut app, Some(on_video));
            assert_eq!(strips(&mut app), [2]);
        }
        point(&mut app, None);
        assert_eq!(strips(&mut app), [0; 0]);

        // Held, however small the video gets.
        stand_at(&mut app, 900.0);
        start_clock(&mut app, 3, Some(75.0));
        let world = app.world_mut();
        world
            .resource_mut::<ScenePointer>()
            .hold_for_test(PointerTarget::Picture(3), false, None);
        world
            .resource_mut::<VideoControlsState>()
            .begin_scrub(3, ScrubGrab::Knob(0.0));
        world.run_schedule(Update);
        assert_eq!(strips(&mut app), [3]);
        // Nothing is pressed, so the next frame lets go of it, and the one after
        // is no longer on it.
        app.update();
        app.update();
        assert_eq!(strips(&mut app), [0; 0]);

        // The only one selected.
        app.world_mut()
            .resource_mut::<SelectionState>()
            .select_only_images([1]);
        app.update();
        assert_eq!(strips(&mut app), [1]);
    }

    #[test]
    fn a_video_of_unknown_length_shows_and_seeks_no_time_it_does_not_know() {
        let mut app = pointer_app();
        select_square_videos(&mut app, &[(7, Vec3::ZERO)]);
        let world = app.world_mut();
        for mut video in world.query::<&mut MediaBillboard>().iter_mut(world) {
            video.duration_seconds = None;
        }
        // Whether or not it was started.
        for started in [false, true] {
            if started {
                start_clock(&mut app, 7, None);
                app.world_mut()
                    .resource_mut::<VideoControlsState>()
                    .seek_by(7, 150.0);
            }
            app.update();
            let timeline = strip_of(&mut app, 7).0.timeline();
            point_on(&mut app, 7, timeline.at(0.5));
            select(&mut app, true);
            point_on(&mut app, 7, timeline.at(0.5));
            point_on(&mut app, 7, timeline.at(0.9));
            select(&mut app, false);
            let world = app.world_mut();
            let controls = world.resource::<VideoControlsState>();
            assert_eq!(controls.scrubbing_video(), None);
            let time = controls.clock(7).map(|clock| clock.time_seconds());
            assert_eq!(time, started.then_some(150.0));

            let (_, StripFaceMaterials(handles)) = world
                .query::<(&VideoStripPart, &StripFaceMaterials)>()
                .iter(world)
                .find(|(part, _)| **part == VideoStripPart::Panel)
                .unwrap();
            let materials = world.resource::<Assets<StripMaterial>>();
            let face = materials.get(&handles[0]).unwrap().face;
            assert_eq!(face.reading.x, 0.0, "an empty timeline");
            assert_eq!(face.labels.map(|label| label.place.z), [4.0, 0.0, 0.0]);
        }
    }

    #[test]
    fn the_atlas_has_every_character_and_icon_at_every_size() {
        let font = crate::label_font::load_label_font();
        let image = strip_atlas(font.primary());
        let data = image.data.as_ref().unwrap();
        let mut start = 0;
        for texels in ATLAS_CELL_TEXELS {
            let row = (texels * ATLAS_CELLS) as usize;
            let level = &data[start..start + row * texels as usize];
            for cell in 0..ATLAS_CELLS as usize {
                let inked = level
                    .chunks(row)
                    .flat_map(|line| &line[cell * texels as usize..][..texels as usize])
                    .any(|coverage| *coverage > 0);
                assert!(inked, "cell {cell} at {texels}");
            }
            start += level.len();
        }
        assert_eq!(start, data.len());
    }
}
