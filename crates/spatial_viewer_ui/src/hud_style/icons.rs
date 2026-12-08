//! Embedded SVG icons rasterized into crisp, tintable alpha-mask textures.
//!
//! Each icon ships as an SVG under `assets/icons/` and is rasterized
//! at startup via `resvg` into an oversampled `64×64` straight-alpha white
//! mask (`rgb = 255` everywhere, including transparent pixels, so bilinear
//! filtering never produces dark edge fringes). Tint with [`ImageNode::color`].

use bevy::asset::{uuid_handle, RenderAssetUsages};
use bevy::image::ImageSampler;
use bevy::prelude::*;
use bevy::render::render_resource::{Extent3d, TextureDimension, TextureFormat};
use resvg::{tiny_skia, usvg};

/// Oversampled texture resolution for embedded icons, crisp up to 3× scale.
const ICON_RASTER_SIZE_PX: u32 = 64;

/// Embedded monochrome HUD icons.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum HudIcon {
    Billboards,
    Folders,
    Search,
    Undo,
    Redo,
    Menu,
    Performance,
    ChevronLeft,
    ChevronRight,
    ChevronDown,
}

const BILLBOARDS_HANDLE: Handle<Image> = uuid_handle!("37c91e95-7cb1-43c9-bf50-c78f8bb90101");
const FOLDERS_HANDLE: Handle<Image> = uuid_handle!("37c91e95-7cb1-43c9-bf50-c78f8bb90102");
const SEARCH_HANDLE: Handle<Image> = uuid_handle!("37c91e95-7cb1-43c9-bf50-c78f8bb90103");
const UNDO_HANDLE: Handle<Image> = uuid_handle!("37c91e95-7cb1-43c9-bf50-c78f8bb90104");
const REDO_HANDLE: Handle<Image> = uuid_handle!("37c91e95-7cb1-43c9-bf50-c78f8bb90105");
const MENU_HANDLE: Handle<Image> = uuid_handle!("37c91e95-7cb1-43c9-bf50-c78f8bb90106");
const PERFORMANCE_HANDLE: Handle<Image> = uuid_handle!("37c91e95-7cb1-43c9-bf50-c78f8bb90107");
const CHEVRON_LEFT_HANDLE: Handle<Image> = uuid_handle!("37c91e95-7cb1-43c9-bf50-c78f8bb90110");
const CHEVRON_RIGHT_HANDLE: Handle<Image> = uuid_handle!("37c91e95-7cb1-43c9-bf50-c78f8bb90108");
const CHEVRON_DOWN_HANDLE: Handle<Image> = uuid_handle!("37c91e95-7cb1-43c9-bf50-c78f8bb90109");

const EMBEDDED_ICONS: [(HudIcon, Handle<Image>, &str); 10] = [
    (
        HudIcon::Billboards,
        BILLBOARDS_HANDLE,
        include_str!("../../../../assets/icons/billboards.svg"),
    ),
    (
        HudIcon::Folders,
        FOLDERS_HANDLE,
        include_str!("../../../../assets/icons/folders.svg"),
    ),
    (
        HudIcon::Search,
        SEARCH_HANDLE,
        include_str!("../../../../assets/icons/search.svg"),
    ),
    (
        HudIcon::Undo,
        UNDO_HANDLE,
        include_str!("../../../../assets/icons/undo.svg"),
    ),
    (
        HudIcon::Redo,
        REDO_HANDLE,
        include_str!("../../../../assets/icons/redo.svg"),
    ),
    (
        HudIcon::Menu,
        MENU_HANDLE,
        include_str!("../../../../assets/icons/menu.svg"),
    ),
    (
        HudIcon::Performance,
        PERFORMANCE_HANDLE,
        include_str!("../../../../assets/icons/performance.svg"),
    ),
    (
        HudIcon::ChevronLeft,
        CHEVRON_LEFT_HANDLE,
        include_str!("../../../../assets/icons/chevron-left.svg"),
    ),
    (
        HudIcon::ChevronRight,
        CHEVRON_RIGHT_HANDLE,
        include_str!("../../../../assets/icons/chevron-right.svg"),
    ),
    (
        HudIcon::ChevronDown,
        CHEVRON_DOWN_HANDLE,
        include_str!("../../../../assets/icons/chevron-down.svg"),
    ),
];

impl HudIcon {
    /// Deterministic asset handle populated by [`super::HudStylePlugin`].
    pub fn handle(self) -> Handle<Image> {
        match self {
            Self::Billboards => BILLBOARDS_HANDLE,
            Self::Folders => FOLDERS_HANDLE,
            Self::Search => SEARCH_HANDLE,
            Self::Undo => UNDO_HANDLE,
            Self::Redo => REDO_HANDLE,
            Self::Menu => MENU_HANDLE,
            Self::Performance => PERFORMANCE_HANDLE,
            Self::ChevronLeft => CHEVRON_LEFT_HANDLE,
            Self::ChevronRight => CHEVRON_RIGHT_HANDLE,
            Self::ChevronDown => CHEVRON_DOWN_HANDLE,
        }
    }
}

/// Rasterize an SVG document into a `size_px × size_px` white straight-alpha
/// Bevy [`Image`] mask suitable for tinting with [`ImageNode::color`].
pub(crate) fn rasterize_svg_icon(svg: &str, size_px: u32) -> Result<Image, String> {
    let options = usvg::Options::default();
    let tree = usvg::Tree::from_str(svg, &options).map_err(|error| error.to_string())?;
    let mut pixmap = tiny_skia::Pixmap::new(size_px, size_px)
        .ok_or_else(|| format!("invalid icon raster size {size_px}"))?;
    let svg_size = tree.size();
    let sx = size_px as f32 / svg_size.width().max(1.0);
    let sy = size_px as f32 / svg_size.height().max(1.0);
    let scale = sx.min(sy);
    let offset_x = (size_px as f32 - svg_size.width() * scale) * 0.5;
    let offset_y = (size_px as f32 - svg_size.height() * scale) * 0.5;
    let transform =
        tiny_skia::Transform::from_scale(scale, scale).post_translate(offset_x, offset_y);
    resvg::render(&tree, transform, &mut pixmap.as_mut());

    // Store pure white RGB everywhere (including transparent pixels) so GPU
    // bilinear filtering blends only alpha and never introduces dark fringes.
    let mut rgba = Vec::with_capacity((size_px * size_px * 4) as usize);
    for pixel in pixmap.pixels() {
        rgba.extend_from_slice(&[255, 255, 255, pixel.alpha()]);
    }
    let mut image = Image::new(
        Extent3d {
            width: size_px,
            height: size_px,
            depth_or_array_layers: 1,
        },
        TextureDimension::D2,
        rgba,
        TextureFormat::Rgba8UnormSrgb,
        RenderAssetUsages::RENDER_WORLD | RenderAssetUsages::MAIN_WORLD,
    );
    image.sampler = ImageSampler::linear();
    Ok(image)
}

/// Populate `Assets<Image>` with every embedded SVG icon. Without image
/// assets (e.g. minimal headless unit tests), this is a no-op.
pub(super) fn add_embedded_icons(app: &mut App) {
    let Some(mut images) = app.world_mut().get_resource_mut::<Assets<Image>>() else {
        return;
    };
    for (icon, handle, svg) in EMBEDDED_ICONS {
        match rasterize_svg_icon(svg, ICON_RASTER_SIZE_PX) {
            Ok(image) => {
                if let Err(error) = images.insert(handle.id(), image) {
                    error!("Could not add the {icon:?} icon: {error}");
                }
            }
            Err(error) => error!("Could not rasterize the embedded {icon:?} SVG icon: {error}"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn embedded_svg_icons_rasterize_cleanly_as_white_alpha_masks() {
        for (icon, _, svg) in EMBEDDED_ICONS {
            let image = rasterize_svg_icon(svg, ICON_RASTER_SIZE_PX)
                .unwrap_or_else(|err| panic!("{icon:?} failed to rasterize: {err}"));
            let data = image.data.as_ref().expect("icon bytes");
            assert_eq!(
                data.len(),
                (ICON_RASTER_SIZE_PX * ICON_RASTER_SIZE_PX * 4) as usize
            );
            let mut non_zero_alpha = 0usize;
            for px in data.as_chunks::<4>().0 {
                assert_eq!(&px[..3], &[255, 255, 255], "{icon:?} has non-white RGB");
                if px[3] > 0 {
                    non_zero_alpha += 1;
                }
            }
            assert!(non_zero_alpha > 32, "{icon:?} rasterized empty");
        }
    }

    #[test]
    fn icons_load_into_the_app_at_their_handles() {
        let mut app = App::new();
        app.add_plugins((MinimalPlugins, AssetPlugin::default()))
            .init_asset::<Image>();
        add_embedded_icons(&mut app);
        let images = app.world().resource::<Assets<Image>>();
        for (icon, _, _) in EMBEDDED_ICONS {
            assert!(images.get(icon.handle().id()).is_some(), "{icon:?}");
        }
    }
}
