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
        renderer::{RenderAdapter, RenderDevice, RenderQueue},
        texture::GpuImage,
        MainWorld, Render, RenderApp, RenderSystems,
    },
};

use crate::{
    video_frame::Frame,
    video_gpu::{self, Converter},
};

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
    pub(crate) fn queued_frame(&self, texture: &Handle<Image>) -> Option<&Frame> {
        self.frames.get(&texture.id()).map(|upload| &upload.frame)
    }

    /// Queues `frame` to be written into `texture`, which must have been
    /// reserved for frames of its size (see [`VideoFrameTexture::is`]).
    pub fn queue(&mut self, texture: &Handle<Image>, frame: Frame) {
        assert_eq!(
            if frame.cpu_mips {
                Some(
                    crate::media_decode::BillboardTextureFormat::Rgba8
                        .surface_bytes(frame.size.x, frame.size.y),
                )
            } else {
                frame.planes.len(frame.source)
            },
            Some(frame.bytes.len()),
            "incomplete video frame"
        );
        self.frames.insert(
            texture.id(),
            VideoFrameUpload {
                // Kept strong until written, so the texture cannot be freed
                // between queueing and writing.
                handle: texture.clone(),
                frame,
            },
        );
    }
}

struct VideoFrameUpload {
    handle: Handle<Image>,
    frame: Frame,
}

/// The frames extracted this frame, written before materials are prepared.
#[derive(Resource, Default)]
pub(crate) struct ExtractedVideoFrames {
    frames: Vec<VideoFrameUpload>,
    pub(crate) workspace_bytes: usize,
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
        app.add_systems(Startup, configure_video_device);
    }
}

fn configure_video_device(
    adapter: Res<RenderAdapter>,
    device: Res<RenderDevice>,
    mut playback: ResMut<crate::video_stream::VideoPlaybackState>,
) {
    playback.storage_limit = video_gpu::storage_limit(
        adapter.get_downlevel_capabilities().flags,
        adapter
            .get_texture_format_features(wgpu::TextureFormat::Rgba8Unorm)
            .allowed_usages,
        &device.limits(),
    );
}

fn extract_video_frames(
    mut main_world: ResMut<MainWorld>,
    mut extracted: ResMut<ExtractedVideoFrames>,
) {
    if let Some(mut loading) =
        main_world.get_resource_mut::<crate::image_loading::ImageLoadingState>()
    {
        loading.set_video_workspace(extracted.workspace_bytes);
    }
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
    mut converter: Local<Option<Converter>>,
) {
    if let Some(converter) = converter.as_mut() {
        converter.retain(|id| gpu_images.get(id).is_some());
        extracted.workspace_bytes = converter.workspace_bytes();
    }
    if extracted.frames.is_empty() {
        if converter.as_ref().is_some_and(|c| c.is_empty()) {
            *converter = None;
            extracted.workspace_bytes = 0;
        }
        return;
    }
    let device = render_device.wgpu_device();
    let image_for = |texture: &wgpu::Texture, texture_view: wgpu::TextureView| {
        let sampler = render_device.create_sampler(&wgpu::SamplerDescriptor {
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            mipmap_filter: wgpu::FilterMode::Linear,
            anisotropy_clamp: 16,
            ..default()
        });
        GpuImage {
            size: wgpu::Extent3d {
                depth_or_array_layers: 1,
                ..texture.size()
            },
            mip_level_count: texture.mip_level_count(),
            texture_format: texture.format(),
            texture_view_format: Some(video_gpu::SRGB),
            texture: texture.clone().into(),
            texture_view: texture_view.into(),
            sampler,
            had_data: true,
        }
    };
    if extracted.frames[0].frame.cpu_mips {
        for upload in extracted.frames.drain(..) {
            let id = upload.handle.id();
            if gpu_images.get(id).is_none() {
                let texture = video_gpu::cpu_texture(device, upload.frame.size);
                let image = image_for(&texture, texture.create_view(&Default::default()));
                gpu_images.insert(id, image);
            }
            video_gpu::write_cpu_mips(
                &render_queue,
                &gpu_images.get(id).unwrap().texture,
                &upload.frame.bytes,
            );
        }
        return;
    }

    let converter = converter.get_or_insert_with(|| Converter::new(device));
    let mut encoder = device.create_command_encoder(&Default::default());
    let mut missing = Vec::new();
    let mut frames = HashMap::with_capacity(extracted.frames.len());
    for upload in &extracted.frames {
        let id = upload.handle.id();
        if gpu_images.get(id).is_none() {
            missing.push((id, upload.frame.size));
        }
        frames.insert(id, &upload.frame);
    }
    converter.allocate(device, &mut missing, |id, texture, layer| {
        gpu_images.insert(id, image_for(texture, video_gpu::sampled(texture, layer)));
    });
    converter.encode(device, &mut encoder, &frames);
    extracted.frames.clear();
    render_queue.submit([encoder.finish()]);
    extracted.workspace_bytes = converter.workspace_bytes();
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(side: u32, value: u8) -> Frame {
        Frame::rgba(UVec2::splat(side), vec![value; (side * side * 4) as usize])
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
        assert_eq!(uploads.frames[&texture.id()].frame.bytes[0], 3);
        assert_eq!(uploads.frames[&other.id()].frame.bytes[0], 2);
    }

    #[test]
    #[should_panic(expected = "incomplete video frame")]
    fn a_frame_short_of_its_side_is_refused() {
        let images = Assets::<Image>::default();
        let (_, texture) = VideoFrameTexture::reserve(&images, UVec2::splat(2), Some(0));
        VideoFrameUploads::default().queue(&texture, Frame::rgba(UVec2::splat(2), vec![0; 8]));
    }
}
