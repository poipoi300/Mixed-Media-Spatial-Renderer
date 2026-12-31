//! Pictures in the interface as sharp as those in the scene.
//!
//! A picture smaller on screen than its file is sampled with
//! [`NATIVE_MIP_BIAS`], or it looks soft. The scene's shaders take that from
//! the view's `mip_bias`; the one Bevy draws interface pictures with does not,
//! so one call in it is replaced as it loads. If Bevy's shader no longer has
//! that call, it is left as it is, and only the sharpness is lost.
//!
//! Text, icons and plugin canvases go through the same shader but are
//! textures of a single level, which a bias cannot change.

use bevy::prelude::*;
use bevy::render::camera::MipBias;
use bevy::render::{Render, RenderApp, RenderSystems};
use bevy::shader::Source;
use bevy::ui_render::UiCameraView;

use crate::discover_surface_mips::DiscoverSceneCamera;
use crate::discover_world::DiscoverUiCamera;

/// Trilinear filtering blends in the next smaller mip, which leaves a picture
/// up to a fifth softer than a clean downscale to its size on screen. Half a
/// mip more detail undoes that. Filmed from a gliding camera, Discover's tiles
/// then come a third to a half closer to the clean downscale and flicker about
/// a tenth more; a whole mip shimmers.
pub(crate) const NATIVE_MIP_BIAS: f32 = -0.5;

/// Where Bevy keeps the shader of interface nodes.
const UI_SHADER: &str = "bevy_ui_render/ui.wgsl";
/// The view it draws for, and the call that samples a node's picture.
const VIEW: &str = "var<uniform> view: View;";
const SAMPLE: &str = "textureSample(sprite_texture, sprite_sampler, in.uv)";
const BIASED_SAMPLE: &str =
    "textureSampleBias(sprite_texture, sprite_sampler, in.uv, view.mip_bias)";

/// Bevy's interface shader with the view's mip bias in it, unless it is not
/// the one this was written for.
fn with_mip_bias(source: &str) -> Option<String> {
    let known = source.contains(VIEW) && source.matches(SAMPLE).count() == 1;
    known.then(|| source.replace(SAMPLE, BIASED_SAMPLE))
}

pub(crate) struct UiPictureBiasPlugin;

impl Plugin for UiPictureBiasPlugin {
    fn build(&self, app: &mut App) {
        if app.world().contains_resource::<Assets<Shader>>() {
            // The render world copies a shader when it reads the same event,
            // after this schedule.
            app.add_systems(Last, bias_ui_shader);
        }
        if let Some(render_app) = app.get_sub_app_mut(RenderApp) {
            render_app.add_systems(Render, bias_ui_views.in_set(RenderSystems::ManageViews));
        }
    }
}

fn bias_ui_shader(
    mut events: MessageReader<AssetEvent<Shader>>,
    mut shaders: ResMut<Assets<Shader>>,
) {
    for event in events.read() {
        let AssetEvent::Added { id } = event else {
            continue;
        };
        let Some(shader) = shaders
            .get_mut_untracked(*id)
            .filter(|shader| shader.path.ends_with(UI_SHADER))
        else {
            continue;
        };
        let biased = match &shader.source {
            Source::Wgsl(source) => with_mip_bias(source),
            _ => None,
        };
        match biased {
            Some(biased) => shader.source = Source::Wgsl(biased.into()),
            None => warn!(
                "Pictures in Discover and other panels will look soft: this version of Bevy \
                 samples them in a way {} does not know",
                file!()
            ),
        }
    }
}

/// Views of the interface have no bias of their own. The panel in the world is
/// drawn on the scene's pixels, so it takes the scene's, whatever upscaling
/// asks for; everything else is drawn at the display's resolution.
fn bias_ui_views(
    mut commands: Commands,
    scene: Query<&MipBias, With<DiscoverSceneCamera>>,
    interfaces: Query<(&UiCameraView, Has<DiscoverUiCamera>)>,
) {
    for (view, in_world) in &interfaces {
        let scene = scene.single().ok().filter(|_| in_world);
        let bias = scene.map_or(NATIVE_MIP_BIAS, |bias| bias.0);
        // An interface that is no longer drawn has no view.
        if let Ok(mut view) = commands.get_entity(view.0) {
            view.insert(MipBias(bias));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bevy::ecs::system::RunSystemOnce;
    use bevy::shader::ShaderLoader;

    fn shader_app() -> App {
        let mut app = crate::test_fixtures::bare_app();
        app.add_plugins((MinimalPlugins, AssetPlugin::default()))
            .init_asset::<Shader>()
            .init_asset_loader::<ShaderLoader>();
        app
    }

    fn source(shader: &Shader) -> &str {
        match &shader.source {
            Source::Wgsl(source) => source,
            other => panic!("{} is not WGSL: {other:?}", shader.path),
        }
    }

    #[test]
    #[expect(
        clippy::disallowed_types,
        reason = "loads only the shader embedded in Bevy"
    )]
    fn the_shader_bevy_ships_takes_the_bias() {
        let mut app = shader_app();
        // Without a renderer this only loads the shader.
        app.add_plugins(bevy::ui_render::UiRenderPlugin);
        let assets = app.world().resource::<AssetServer>().clone();
        let shipped: Handle<Shader> = assets.load(format!("embedded://{UI_SHADER}"));
        while !assets.is_loaded(&shipped) {
            assert!(
                !assets.load_state(&shipped).is_failed(),
                "Bevy no longer has {UI_SHADER}: find the shader that draws `ImageNode` now and \
                 change UI_SHADER in ui_picture_bias.rs"
            );
            app.update();
            std::thread::yield_now();
        }
        let shaders = app.world().resource::<Assets<Shader>>();
        let shader = shaders.get(&shipped).unwrap();
        assert!(shader.path.ends_with(UI_SHADER), "{}", shader.path);
        let biased = with_mip_bias(source(shader)).expect(
            "Bevy's ui.wgsl changed, so Discover's pictures would be drawn soft. Find where it \
             samples `sprite_texture` now, set SAMPLE, BIASED_SAMPLE and VIEW in \
             ui_picture_bias.rs to match, then check with \
             `python3 scripts/drive.py card-out-and-back discover-fly-around`",
        );
        assert!(biased.contains(BIASED_SAMPLE) && !biased.contains(SAMPLE));
    }

    #[test]
    fn only_a_known_interface_shader_is_changed() {
        let known = format!("{VIEW}\n{SAMPLE}");
        let biased = format!("{VIEW}\n{BIASED_SAMPLE}");
        let twice = format!("{known}\n{SAMPLE}");
        let bevys = format!("embedded://{UI_SHADER}");
        for (path, before, after) in [
            (bevys.as_str(), known.as_str(), biased.as_str()),
            (&bevys, SAMPLE, SAMPLE),
            (&bevys, &twice, &twice),
            (&bevys, "fn other() {}", "fn other() {}"),
            ("embedded://other/panel.wgsl", &known, &known),
        ] {
            let mut app = shader_app();
            app.add_plugins(UiPictureBiasPlugin);
            let mut shaders = app.world_mut().resource_mut::<Assets<Shader>>();
            let handle = shaders.add(Shader::from_wgsl(before.to_owned(), path.to_owned()));
            app.update();
            let shaders = app.world().resource::<Assets<Shader>>();
            assert_eq!(source(shaders.get(&handle).unwrap()), after, "{path}");
        }
    }

    #[test]
    fn the_panel_in_the_world_follows_the_scenes_bias() {
        let mut world = World::new();
        world.spawn((DiscoverSceneCamera, MipBias(-2.0)));
        let [panel, flat, gone] = std::array::from_fn(|_| world.spawn_empty().id());
        world.spawn((UiCameraView(panel), DiscoverUiCamera));
        world.spawn(UiCameraView(flat));
        world.spawn(UiCameraView(gone));
        world.despawn(gone);
        world.run_system_once(bias_ui_views).unwrap();
        let bias = |view: Entity| world.get::<MipBias>(view).unwrap().0;
        assert_eq!(bias(panel), -2.0);
        assert_eq!(bias(flat), NATIVE_MIP_BIAS);
    }
}
