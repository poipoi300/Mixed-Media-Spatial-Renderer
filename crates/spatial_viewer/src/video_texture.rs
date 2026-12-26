//! Playing videos draw from one GPU texture each, which every decoded frame
//! is written into in place.
//!
//! A frame is never a new [`Image`] asset. An asset would go through Bevy's
//! per-frame upload budget, and the material pointed at it would be rebuilt.
//! Bevy drops the previous prepared material as soon as the change is
//! extracted, so a frame the budget deferred left the billboard with no
//! material, and it was not drawn for a frame (a black flicker).
//!
//! Instead the texture lives only in the render world, under a handle
//! reserved in the main world that has no asset behind it. The render world
//! creates the texture from the first frame, before materials are prepared,
//! so the material can be pointed at it in the same frame. Later frames
//! overwrite it in place without touching the material. Only the billboard's
//! surface and material hold the texture, so it is freed with them (through
//! Bevy's usual unused-asset path) once the billboard no longer draws it.

use std::collections::HashMap;

use bevy::{
    prelude::*,
    render::{
        erased_render_asset::prepare_erased_assets,
        render_asset::{prepare_assets, RenderAssets},
        render_resource::{
            Extent3d, Origin3d, TexelCopyBufferLayout, TexelCopyTextureInfo, TextureAspect,
            TextureDataOrder, TextureDescriptor, TextureDimension, TextureFormat, TextureUsages,
            TextureViewDescriptor,
        },
        renderer::{RenderDevice, RenderQueue},
        texture::{DefaultImageSampler, GpuImage},
        MainWorld, Render, RenderApp, RenderSystems,
    },
};

use crate::media_decode::DecodedImage;

const VIDEO_FRAME_FORMAT: TextureFormat = TextureFormat::Rgba8UnormSrgb;

/// Which texture a video billboard's frames are written into, on the
/// billboard's entity. It does not keep the texture alive: the billboard's
/// surface does, for as long as it draws it. A texture has one size for its
/// whole life; frames of another size get a new one.
#[derive(Component, Clone, Debug)]
pub struct VideoFrameTexture {
    id: AssetId<Image>,
    size: UVec2,
    /// Seek whose target frame established the picture bounds.
    pub(crate) geometry_seek_generation: Option<u64>,
}

impl VideoFrameTexture {
    /// Reserves a texture for frames of `size`, with the strong handle that
    /// keeps it alive.
    pub fn reserve(
        images: &Assets<Image>,
        size: UVec2,
        geometry_seek_generation: Option<u64>,
    ) -> (Self, Handle<Image>) {
        let handle = images.reserve_handle();
        let texture = Self {
            id: handle.id(),
            size,
            geometry_seek_generation,
        };
        (texture, handle)
    }

    /// Whether `surface_texture` is this texture, and it takes frames of
    /// `size`.
    pub fn is(&self, surface_texture: &Handle<Image>, size: UVec2) -> bool {
        surface_texture.id() == self.id && size == self.size
    }

    /// Measures intermediate frames too, and keeps refreshing until the
    /// frame at the seek target has actually been shown.
    pub(crate) fn needs_geometry_refresh(&mut self, generation: u64, at_target: bool) -> bool {
        if self.geometry_seek_generation == Some(generation) {
            return false;
        }
        self.geometry_seek_generation = at_target.then_some(generation);
        true
    }
}

/// Frames waiting to be written into their texture, at most one per
/// texture: a newer frame replaces one that was never written.
#[derive(Resource, Default)]
pub struct VideoFrameUploads {
    frames: HashMap<AssetId<Image>, VideoFrameUpload>,
}

impl VideoFrameUploads {
    #[cfg(test)]
    pub(crate) fn queued_pixels(&self, texture: &Handle<Image>) -> Option<(&[u8], UVec2)> {
        self.frames
            .get(&texture.id())
            .map(|frame| (frame.rgba.as_slice(), frame.size))
    }

    /// Queues `frame` to be written into `texture`, which must have been
    /// reserved for frames of its size (see [`VideoFrameTexture::is`]).
    pub fn queue(&mut self, texture: &Handle<Image>, frame: DecodedImage) {
        let size = frame.content.size();
        assert_eq!(
            frame.rgba.len(),
            size.x as usize * size.y as usize * 4,
            "a video frame must be a whole RGBA rectangle"
        );
        self.frames.insert(
            texture.id(),
            VideoFrameUpload {
                // Kept strong until written, so the texture cannot be freed
                // between queueing and writing.
                handle: texture.clone(),
                size,
                rgba: frame.rgba,
            },
        );
    }
}

struct VideoFrameUpload {
    handle: Handle<Image>,
    size: UVec2,
    rgba: Vec<u8>,
}

/// The frames extracted this frame, written before materials are prepared.
#[derive(Resource, Default)]
struct ExtractedVideoFrames {
    frames: Vec<VideoFrameUpload>,
}

pub struct VideoTexturePlugin;

impl Plugin for VideoTexturePlugin {
    fn build(&self, app: &mut App) {
        app.init_resource::<VideoFrameUploads>();
        let Some(render_app) = app.get_sub_app_mut(RenderApp) else {
            return;
        };
        render_app
            .init_resource::<ExtractedVideoFrames>()
            .add_systems(ExtractSchedule, extract_video_frames)
            .add_systems(
                Render,
                write_video_frames
                    .in_set(RenderSystems::PrepareAssets)
                    .after(prepare_assets::<GpuImage>)
                    .before(prepare_erased_assets::<MeshMaterial3d<StandardMaterial>>),
            );
    }
}

fn extract_video_frames(
    mut main_world: ResMut<MainWorld>,
    mut extracted: ResMut<ExtractedVideoFrames>,
) {
    let mut uploads = main_world.resource_mut::<VideoFrameUploads>();
    extracted
        .frames
        .extend(uploads.frames.drain().map(|(_, upload)| upload));
}

fn write_video_frames(
    mut extracted: ResMut<ExtractedVideoFrames>,
    mut gpu_images: ResMut<RenderAssets<GpuImage>>,
    render_device: Res<RenderDevice>,
    render_queue: Res<RenderQueue>,
    default_sampler: Res<DefaultImageSampler>,
) {
    for upload in extracted.frames.drain(..) {
        let extent = Extent3d {
            width: upload.size.x,
            height: upload.size.y,
            depth_or_array_layers: 1,
        };
        let id = upload.handle.id();
        if let Some(gpu_image) = gpu_images.get(id) {
            render_queue.write_texture(
                TexelCopyTextureInfo {
                    texture: &gpu_image.texture,
                    mip_level: 0,
                    origin: Origin3d::ZERO,
                    aspect: TextureAspect::All,
                },
                &upload.rgba,
                TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(upload.size.x * 4),
                    rows_per_image: Some(upload.size.y),
                },
                extent,
            );
            continue;
        }
        let texture = render_device.create_texture_with_data(
            &render_queue,
            &TextureDescriptor {
                label: Some("video_frame"),
                size: extent,
                mip_level_count: 1,
                sample_count: 1,
                dimension: TextureDimension::D2,
                format: VIDEO_FRAME_FORMAT,
                usage: TextureUsages::TEXTURE_BINDING | TextureUsages::COPY_DST,
                view_formats: &[],
            },
            TextureDataOrder::default(),
            &upload.rgba,
        );
        let texture_view = texture.create_view(&TextureViewDescriptor::default());
        gpu_images.insert(
            id,
            GpuImage {
                texture,
                texture_view,
                texture_format: VIDEO_FRAME_FORMAT,
                texture_view_format: None,
                sampler: (**default_sampler).clone(),
                size: extent,
                mip_level_count: 1,
                had_data: true,
            },
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(side: u32, value: u8) -> DecodedImage {
        DecodedImage::full(side, vec![value; (side * side * 4) as usize])
    }

    #[test]
    fn buffered_frames_keep_seek_geometry_pending() {
        let (mut texture, _) =
            VideoFrameTexture::reserve(&Assets::default(), UVec2::splat(2), Some(0));
        assert!(!texture.needs_geometry_refresh(0, false));
        assert!(texture.needs_geometry_refresh(1, false));
        assert!(texture.needs_geometry_refresh(1, false));
        assert_eq!(texture.geometry_seek_generation, None);
        assert!(texture.needs_geometry_refresh(1, true));
        assert_eq!(texture.geometry_seek_generation, Some(1));
        assert!(!texture.needs_geometry_refresh(1, false));
    }

    #[test]
    fn a_reserved_texture_is_its_own_handle_at_its_own_size() {
        let images = Assets::<Image>::default();
        let (texture, handle) = VideoFrameTexture::reserve(&images, UVec2::splat(2), Some(0));
        let (_, other_handle) = VideoFrameTexture::reserve(&images, UVec2::splat(2), Some(0));

        assert!(texture.is(&handle, UVec2::splat(2)));
        assert!(!texture.is(&handle, UVec2::new(2, 4)));
        assert!(!texture.is(&other_handle, UVec2::splat(2)));
    }

    #[test]
    fn a_newer_frame_replaces_one_never_written() {
        let images = Assets::<Image>::default();
        let (_, texture) = VideoFrameTexture::reserve(&images, UVec2::splat(2), Some(0));
        let (_, other) = VideoFrameTexture::reserve(&images, UVec2::splat(2), Some(0));
        let mut uploads = VideoFrameUploads::default();

        uploads.queue(&texture, frame(2, 1));
        uploads.queue(&other, frame(2, 2));
        uploads.queue(&texture, frame(2, 3));

        assert_eq!(uploads.frames.len(), 2);
        assert_eq!(uploads.frames[&texture.id()].rgba[0], 3);
        assert_eq!(uploads.frames[&other.id()].rgba[0], 2);
    }

    #[test]
    #[should_panic(expected = "a video frame must be a whole RGBA rectangle")]
    fn a_frame_short_of_its_side_is_refused() {
        let images = Assets::<Image>::default();
        let (_, texture) = VideoFrameTexture::reserve(&images, UVec2::splat(2), Some(0));
        VideoFrameUploads::default().queue(&texture, DecodedImage::full(2, vec![0; 8]));
    }
}
