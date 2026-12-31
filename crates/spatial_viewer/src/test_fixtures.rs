//! Shared test builders, frame drivers, and source-audit guards for `spatial_viewer`.
//!
//! Keeping struct literals for [`ExplorerScene`], [`FlyCamera`], [`BillboardPoint`],
//! primary [`Window`], and [`App`] construction in this module lets new fields be
//! added to core viewer types without editing individual tests across the crate.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use bevy::camera::{RenderTarget, RenderTargetInfo};
use bevy::input::mouse::{MouseMotion, MouseWheel};
use bevy::prelude::*;
use bevy::window::{CursorOptions, PrimaryWindow, WindowEvent, WindowResolution};
use spatial_api::{PointStatus, ProjectionPage, SpatialApiClient};
use spatial_geometry::{bounds_of, Bounds3};
use spatial_viewer_ui::{
    Action, AnimationSettings, BillboardControls, BillboardFacingSettings, BillboardStats,
    ControlBindings, ControlInputState, ControlPanelState, FolderControls, HudVisibility,
    InputFrames, MenuCombobox, NavigationSettings, NavigationTargets, PauseMenuState,
    PlaybackSettings, PluginsPanel, RenderResolutionSettings, SelectionBox, StartMenuState,
    TextEntry, TypingFocus, UiInputCapture, ViewSettings, ViewerNotices, WorldRightClick,
};

use crate::arrangement_history::ArrangementHistory;
use crate::catalog_load::CatalogLoadTask;
use crate::fit_view::CameraFlight;
use crate::folder_labels::FolderHandles;
use crate::folders::{BillboardHover, FolderCommand, FolderScene, FolderViewState};
use crate::hover_growth::HoverGrowth;
use crate::image_loading::{BillboardPoint, ImageLoadingState};
use crate::image_morph::ImageMorph;
use crate::item_actions::ItemActions;
use crate::manual_spacing::{ImagePointIndex, PlaceableMoved, SelectionState, TranslateGizmo};
use crate::media_probe::MediaProbes;
use crate::media_settings::MediaSettings;
use crate::point_cloud::PointCloud;
use crate::scene_pointer::{RightDragCursorState, ScenePointer, DRAG_MOTION_THRESHOLD};
use crate::tier_classifier::BillboardTierStore;
use crate::{ExplorerScene, FlyCamera, ViewBounds, BILLBOARD_WORLD_SIZE};

/// Generous hang ceiling shared by frame-polling tests; long enough that slow
/// or heavily loaded machines never fail a live event wait.
pub(crate) const TEST_HANG_TIMEOUT: Duration = spatial_test_support::HANG_LIMIT;

/// Builds a [`BillboardPoint`] at `position` with standard ready-image defaults.
pub(crate) fn point(image_id: usize, position: Vec3) -> BillboardPoint {
    let path: std::sync::Arc<str> = format!("image-{image_id}.png").into();
    BillboardPoint {
        semantic_target_eligible: false,
        image_id,
        point_key: None,
        status: PointStatus::Ready,
        display_face_path: Some(path.clone()),
        path,
        position,
        metric_position: None,
        scale: 1.0,
        score: None,
        is_query: false,
        is_video: false,
        duration_seconds: None,
        source_size: None,
        coordinate_labels: [None, None, None],
        media_rev: 0,
        primary_rev: 0,
        tile: None,
    }
}

/// Builds a [`BillboardPoint`] at `position`, then applies `edit`.
pub(crate) fn point_with(
    image_id: usize,
    position: Vec3,
    edit: impl FnOnce(&mut BillboardPoint),
) -> BillboardPoint {
    let mut built = point(image_id, position);
    edit(&mut built);
    built
}

/// Clones `base` and applies field overrides without writing a struct literal.
pub(crate) fn clone_point(
    base: &BillboardPoint,
    edit: impl FnOnce(&mut BillboardPoint),
) -> BillboardPoint {
    let mut built = base.clone();
    edit(&mut built);
    built
}

/// Builds `count` points (`image_id = 1..=count`) laid out along `+X`, applying
/// `customize(index, &mut point)` to each.
pub(crate) fn points(
    count: usize,
    mut customize: impl FnMut(usize, &mut BillboardPoint),
) -> Vec<BillboardPoint> {
    (0..count)
        .map(|index| {
            let mut built = point(index + 1, Vec3::new(index as f32, 0.0, 0.0));
            customize(index, &mut built);
            built
        })
        .collect()
}

/// Builds an empty [`ExplorerScene`] with deterministic offline defaults.
pub(crate) fn empty_scene() -> ExplorerScene {
    ExplorerScene {
        projection: ProjectionPage {
            axis_labels: [None, None, None],
            axis_pole_labels: None,
            score_label: None,
            cap_table: Vec::new(),
            offset: 0,
            limit: 0,
            total: 0,
            points: Vec::new(),
        }
        .into(),
        bounds: Bounds3 {
            minimum: Vec3::ZERO,
            maximum: Vec3::ZERO,
            center: Vec3::ZERO,
            max_extent: 1.0,
        },
        image_points: Vec::new(),
        changed_pictures: default(),
        client: SpatialApiClient::new("http://127.0.0.1:8765"),
        projection_limit: 0,
        folders: FolderScene::default(),
        folder_generation: 0,
        catalog_generation: 0,
        texture_budget_mib: 1024,
        image_concurrency: 1,
        max_texture_side: 0,
        billboard_world_size: BILLBOARD_WORLD_SIZE,
        camera_speed: 2.0,
        navigation_reference_distance: 6.0,
        initial_view_distance: 15.0,
        axis_labels: Default::default(),
        debug_probe_billboard: false,
    }
}

/// Builds an [`ExplorerScene`] from `image_points`, computing `bounds` when non-empty.
pub(crate) fn scene_with_points(image_points: Vec<BillboardPoint>) -> ExplorerScene {
    let mut scene = empty_scene();
    if !image_points.is_empty() {
        scene.bounds = bounds_of(image_points.iter().map(|point| point.position));
    }
    scene.image_points = image_points;
    scene
}

/// Builds an [`ExplorerScene`] containing `count` points customized via `customize`.
pub(crate) fn scene_of(
    count: usize,
    customize: impl FnMut(usize, &mut BillboardPoint),
) -> ExplorerScene {
    scene_with_points(points(count, customize))
}

/// Builds an empty [`ExplorerScene`] and applies `edit`.
pub(crate) fn scene_with(edit: impl FnOnce(&mut ExplorerScene)) -> ExplorerScene {
    let mut scene = empty_scene();
    edit(&mut scene);
    scene
}

/// Default stationary [`FlyCamera`] facing `-Z`.
pub(crate) fn fly_camera() -> FlyCamera {
    FlyCamera::default()
}

/// Builds a [`FlyCamera`] from default fields and applies `edit`.
pub(crate) fn fly_camera_with(edit: impl FnOnce(&mut FlyCamera)) -> FlyCamera {
    let mut camera = fly_camera();
    edit(&mut camera);
    camera
}

/// Builder for spawning a camera entity with [`FlyCamera`], [`Transform`],
/// [`GlobalTransform`], [`Projection`], and optional [`Camera`] / [`Camera3d`].
pub(crate) struct CameraFixture {
    pose: Transform,
    fly: FlyCamera,
    projection: Projection,
    camera: Option<Camera>,
}

/// Starts a [`CameraFixture`] at `pose` with a default perspective projection.
pub(crate) fn camera_at(pose: Transform) -> CameraFixture {
    CameraFixture {
        pose,
        fly: fly_camera(),
        projection: Projection::Perspective(PerspectiveProjection::default()),
        camera: None,
    }
}

impl CameraFixture {
    pub(crate) fn with_fly(mut self, edit: impl FnOnce(&mut FlyCamera)) -> Self {
        edit(&mut self.fly);
        self
    }

    pub(crate) fn with_projection(mut self, projection: Projection) -> Self {
        self.projection = projection;
        self
    }

    pub(crate) fn with_perspective(mut self, perspective: PerspectiveProjection) -> Self {
        self.projection = Projection::Perspective(perspective);
        self
    }

    /// Configures a [`Camera`] component with computed viewport size and
    /// `clip_from_view` matching the current projection (for cursor ray tests).
    pub(crate) fn with_viewport(mut self, physical_size: UVec2) -> Self {
        let mut camera = self.camera.take().unwrap_or_default();
        show_view_on(&mut camera, &self.projection, physical_size);
        self.camera = Some(camera);
        self
    }

    pub(crate) fn spawn(self, world: &mut World) -> Entity {
        let mut entity = world.spawn((
            self.fly,
            self.pose,
            GlobalTransform::from(self.pose),
            self.projection,
        ));
        if let Some(camera) = self.camera {
            entity.insert(camera);
        }
        entity.id()
    }
}

/// Computes what Bevy does for a `camera` that draws on `physical_size` pixels.
pub(crate) fn show_view_on(camera: &mut Camera, projection: &Projection, physical_size: UVec2) {
    camera.computed.target_info = Some(RenderTargetInfo {
        physical_size,
        scale_factor: 1.0,
    });
    camera.computed.clip_from_view = projection.get_clip_from_view();
}

/// Builds a [`Window`] with logical/physical `size` and optional cursor position.
pub(crate) fn window_with_cursor(size: UVec2, cursor: Option<Vec2>) -> Window {
    let mut window = Window {
        resolution: WindowResolution::new(size.x, size.y),
        ..default()
    };
    if cursor.is_some() {
        window.set_cursor_position(cursor);
    }
    window
}

/// Spawns a [`PrimaryWindow`] entity with [`CursorOptions`] and optional pointer.
pub(crate) fn spawn_primary_window(world: &mut World, size: UVec2, cursor: Option<Vec2>) -> Entity {
    world
        .spawn((
            window_with_cursor(size, cursor),
            CursorOptions::default(),
            PrimaryWindow,
        ))
        .id()
}

/// Updates the cursor position on the spawned [`PrimaryWindow`].
pub(crate) fn set_primary_cursor(world: &mut World, cursor: Option<Vec2>) {
    let mut windows = world.query_filtered::<&mut Window, With<PrimaryWindow>>();
    windows
        .single_mut(world)
        .expect("primary window spawned")
        .set_cursor_position(cursor);
}

/// The mouse button `action` is on.
pub(crate) fn mouse_button(app: &App, action: Action) -> MouseButton {
    app.world()
        .resource::<ControlBindings>()
        .chords(action)
        .find_map(|chord| match chord.input {
            spatial_viewer_ui::Input::Mouse(button) => Some(button),
            _ => None,
        })
        .expect("a mouse button does it")
}

/// The key that does `action`.
pub(crate) fn key(app: &App, action: Action) -> KeyCode {
    app.world()
        .resource::<ControlBindings>()
        .chords(action)
        .find_map(|chord| match chord.input {
            spatial_viewer_ui::Input::Key(key) => Some(key),
            _ => None,
        })
        .expect("a key does it")
}

/// Turns the wheel by `notches`, upward positive.
pub(crate) fn scroll(world: &mut World, notches: f32) {
    world.write_message(WindowEvent::from(MouseWheel {
        unit: bevy::input::mouse::MouseScrollUnit::Line,
        x: 0.0,
        y: notches,
        window: Entity::PLACEHOLDER,
    }));
}

/// Starts looking around, from the next frame on: the look button is down
/// and the mouse moves.
pub(crate) fn start_looking(app: &mut App) {
    let look = mouse_button(app, Action::Look);
    let mut buttons = app.world_mut().resource_mut::<ButtonInput<MouseButton>>();
    buttons.press(look);
    app.update();
    app.world_mut()
        .write_message(WindowEvent::from(MouseMotion {
            delta: Vec2::new(DRAG_MOTION_THRESHOLD, 0.0),
        }));
}

/// Ends what [`start_looking`] started.
pub(crate) fn stop_looking(app: &mut App) {
    let look = mouse_button(app, Action::Look);
    let mut buttons = app.world_mut().resource_mut::<ButtonInput<MouseButton>>();
    buttons.release(look);
}

/// Runs frames until the viewer has had all the window's input so far.
pub(crate) fn run_input(app: &mut App) {
    loop {
        app.update();
        if !app.world().resource::<InputFrames>().is_waiting() {
            return;
        }
    }
}

/// Lays interface nodes out as the viewer does, for tests of where they are.
pub(crate) fn add_interface_layout(app: &mut App) {
    app.add_plugins((
        AssetPlugin::default(),
        TransformPlugin,
        bevy::camera::visibility::VisibilityPlugin,
        bevy::text::TextPlugin,
        bevy::ui::UiPlugin,
        bevy::picking::PickingPlugin,
        bevy::picking::InteractionPlugin,
    ))
    .init_asset::<Mesh>()
    .init_asset::<Shader>()
    .init_asset::<Image>()
    .init_asset::<TextureAtlasLayout>();
}

/// A camera drawing interface nodes on `target`, which is `size` pixels large.
pub(crate) fn spawn_interface_camera(
    world: &mut World,
    target: RenderTarget,
    size: UVec2,
) -> Entity {
    let mut camera = Camera::default();
    camera.computed.target_info = Some(RenderTargetInfo {
        physical_size: size,
        scale_factor: 1.0,
    });
    world.spawn((Camera2d, camera, target)).id()
}

/// Starts a bare Bevy [`App`] for isolated non-scene unit tests or custom plugin stacks.
pub(crate) fn bare_app() -> App {
    App::new()
}

/// Starts a headless [`App`] populated with the standard resources scene systems expect.
pub(crate) fn scene_app() -> App {
    scene_app_with(empty_scene())
}

/// Like [`scene_app`], pre-populated with `scene` and matching [`ImagePointIndex`]
/// and [`NavigationSettings`].
pub(crate) fn scene_app_with(scene: ExplorerScene) -> App {
    let point_index = ImagePointIndex::new(&scene.image_points);
    let navigation =
        NavigationSettings::new(scene.camera_speed, scene.navigation_reference_distance);
    let mut app = App::new();
    app.add_plugins(MinimalPlugins)
        .add_message::<MouseMotion>()
        .add_message::<MouseWheel>()
        .add_message::<WorldRightClick>()
        .add_message::<FolderCommand>()
        .add_message::<crate::fit_view::FitPicture>()
        .add_message::<PlaceableMoved>()
        .init_resource::<ButtonInput<KeyCode>>()
        .init_resource::<ButtonInput<MouseButton>>()
        .init_resource::<ControlBindings>()
        .init_resource::<ControlInputState>()
        .init_resource::<TypingFocus>()
        .init_resource::<UiInputCapture>()
        .init_resource::<PauseMenuState>()
        .init_resource::<HudVisibility>()
        .init_resource::<spatial_viewer_ui::InterfaceScale>()
        .init_resource::<ControlPanelState>()
        .init_resource::<RenderResolutionSettings>()
        .init_resource::<BillboardFacingSettings>()
        .insert_resource(BillboardControls::new(1, 0))
        .init_resource::<BillboardStats>()
        .init_resource::<AnimationSettings>()
        .init_resource::<spatial_viewer_ui::CameraMode>()
        .insert_resource(navigation)
        .init_resource::<FolderControls>()
        .init_resource::<FolderViewState>()
        .init_resource::<FolderHandles>()
        .init_resource::<BillboardHover>()
        .init_resource::<HoverGrowth>()
        .init_resource::<SelectionBox>()
        .init_resource::<SelectionState>()
        .init_resource::<ArrangementHistory>()
        .init_resource::<CameraFlight>()
        .init_resource::<crate::trajectories::TrajectoryPaths>()
        .init_resource::<ImageMorph>()
        .init_resource::<BillboardTierStore>()
        .init_resource::<PointCloud>()
        .init_resource::<CatalogLoadTask>()
        .init_resource::<StartMenuState>()
        .init_resource::<MenuCombobox>()
        .init_resource::<TextEntry>()
        .init_resource::<ViewerNotices>()
        .init_resource::<PluginsPanel>()
        .init_resource::<ViewSettings>()
        .init_resource::<PlaybackSettings>()
        .init_resource::<ViewBounds>()
        .init_resource::<TranslateGizmo>()
        .init_resource::<RightDragCursorState>()
        .init_resource::<ScenePointer>()
        .init_resource::<MediaProbes>()
        .insert_resource(MediaSettings::in_memory())
        .insert_resource(ItemActions::new(false))
        .insert_resource(NavigationTargets::from_positions([]))
        .insert_resource(ImageLoadingState::new(Vec::new(), 1 << 30, 1, 0))
        .insert_resource(point_index)
        .init_resource::<Assets<Image>>()
        .init_resource::<Assets<Mesh>>()
        .init_resource::<Assets<StandardMaterial>>()
        .insert_resource(scene);
    app
}

/// Runs `app.update()` `frames` times.
pub(crate) fn advance_frames(app: &mut App, frames: usize) {
    for _ in 0..frames {
        app.update();
    }
}

/// Advances frames until `predicate(app)` becomes `true`, sleeping briefly
/// between polls so background worker threads are not starved, or panics after
/// [`TEST_HANG_TIMEOUT`].
pub(crate) fn advance_frames_until(
    app: &mut App,
    description: &str,
    mut predicate: impl FnMut(&App) -> bool,
) {
    let started = Instant::now();
    loop {
        app.update();
        if predicate(app) {
            return;
        }
        assert!(
            started.elapsed() < TEST_HANG_TIMEOUT,
            "timed out after {}s waiting for {description}",
            TEST_HANG_TIMEOUT.as_secs()
        );
        std::thread::sleep(Duration::from_millis(2));
    }
}

/// Like [`advance_frames_until`], when polling needs `&mut App` or produces a value.
pub(crate) fn advance_frames_until_some<T>(
    app: &mut App,
    description: &str,
    mut step: impl FnMut(&mut App) -> Option<T>,
) -> T {
    let started = Instant::now();
    loop {
        app.update();
        if let Some(value) = step(app) {
            return value;
        }
        assert!(
            started.elapsed() < TEST_HANG_TIMEOUT,
            "timed out after {}s waiting for {description}",
            TEST_HANG_TIMEOUT.as_secs()
        );
        std::thread::sleep(Duration::from_millis(2));
    }
}

// ---------------------------------------------------------------------------
// Source-audit guard: keep raw struct literals out of test code
// ---------------------------------------------------------------------------

struct FixtureRule {
    needle: &'static str,
    is_struct_literal: bool,
    instead: &'static str,
}

const FIXTURE_RULES: &[FixtureRule] = &[
    FixtureRule {
        needle: "ExplorerScene",
        is_struct_literal: true,
        instead: "crate::test_fixtures::{empty_scene, scene_of, scene_with_points, scene_with}",
    },
    FixtureRule {
        needle: "FlyCamera",
        is_struct_literal: true,
        instead: "crate::test_fixtures::{fly_camera, fly_camera_with, camera_at}",
    },
    FixtureRule {
        needle: "BillboardPoint",
        is_struct_literal: true,
        instead: "crate::test_fixtures::{point, point_with, clone_point, points}",
    },
    FixtureRule {
        needle: "Window",
        is_struct_literal: true,
        instead: "crate::test_fixtures::{window_with_cursor, spawn_primary_window}",
    },
    FixtureRule {
        needle: "App::new",
        is_struct_literal: false,
        instead: "crate::test_fixtures::{scene_app, scene_app_with, bare_app}",
    },
];

#[derive(Debug, PartialEq, Eq)]
struct Violation {
    file: String,
    line: usize,
    rule: &'static str,
    instead: &'static str,
}

fn is_test_only_file(rel: &str) -> bool {
    rel.starts_with("tests/")
        || rel.ends_with("/tests.rs")
        || rel == "tests.rs"
        || rel.ends_with("_tests.rs")
        || rel.ends_with("_test.rs")
        || rel.ends_with("_bench.rs")
}

/// Strips comments and string/char literals, replacing their interiors with
/// spaces while preserving newlines so line numbers remain exact.
pub(crate) fn mask_comments_and_strings(source: &str) -> String {
    let bytes = source.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    let mut block_comment_depth = 0usize;

    while i < bytes.len() {
        let b = bytes[i];
        if block_comment_depth > 0 {
            if b == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'*' {
                block_comment_depth += 1;
                out.extend_from_slice(b"  ");
                i += 2;
            } else if b == b'*' && i + 1 < bytes.len() && bytes[i + 1] == b'/' {
                block_comment_depth -= 1;
                out.extend_from_slice(b"  ");
                i += 2;
            } else {
                out.push(if b == b'\n' { b'\n' } else { b' ' });
                i += 1;
            }
            continue;
        }

        // Line comment.
        if b == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'/' {
            while i < bytes.len() && bytes[i] != b'\n' {
                out.push(b' ');
                i += 1;
            }
            continue;
        }

        // Block comment.
        if b == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'*' {
            block_comment_depth = 1;
            out.extend_from_slice(b"  ");
            i += 2;
            continue;
        }

        // Raw string literal: r"...", r#"..."#, br#"..."#, cr#"..."#.
        if (b == b'r' || ((b == b'b' || b == b'c') && i + 1 < bytes.len() && bytes[i + 1] == b'r'))
            && (i == 0 || !(bytes[i - 1].is_ascii_alphanumeric() || bytes[i - 1] == b'_'))
        {
            let r_pos = if b == b'r' { i } else { i + 1 };
            let mut j = r_pos + 1;
            let mut hashes = 0usize;
            while j < bytes.len() && bytes[j] == b'#' {
                hashes += 1;
                j += 1;
            }
            if j < bytes.len() && bytes[j] == b'"' {
                while i <= j {
                    out.push(b' ');
                    i += 1;
                }
                while i < bytes.len() {
                    if bytes[i] == b'"'
                        && i + hashes < bytes.len()
                        && bytes[i + 1..=i + hashes].iter().all(|&c| c == b'#')
                    {
                        out.resize(out.len() + hashes + 1, b' ');
                        i += hashes + 1;
                        break;
                    }
                    out.push(if bytes[i] == b'\n' { b'\n' } else { b' ' });
                    i += 1;
                }
                continue;
            }
        }

        // Regular string literal ("...", b"...", c"...").
        if b == b'"' {
            out.push(b' ');
            i += 1;
            while i < bytes.len() {
                let c = bytes[i];
                if c == b'\\' && i + 1 < bytes.len() {
                    out.push(b' ');
                    out.push(if bytes[i + 1] == b'\n' { b'\n' } else { b' ' });
                    i += 2;
                    continue;
                }
                out.push(if c == b'\n' { b'\n' } else { b' ' });
                i += 1;
                if c == b'"' {
                    break;
                }
            }
            continue;
        }

        // Character literal ('a', '\n', '\x7f', '\u{...}'), avoiding lifetimes ('a, 'static).
        if b == b'\'' {
            let mut j = i + 1;
            let is_char_lit = if j < bytes.len() && bytes[j] == b'\\' {
                j += 1;
                while j < bytes.len() && bytes[j] != b'\'' && bytes[j] != b'\n' {
                    j += 1;
                }
                j < bytes.len() && bytes[j] == b'\''
            } else if j < bytes.len() && bytes[j] != b'\n' {
                // Single UTF-8 scalar followed by closing quote.
                let ch_len = source[j..].chars().next().map_or(1, char::len_utf8);
                j += ch_len;
                j < bytes.len() && bytes[j] == b'\''
            } else {
                false
            };
            if is_char_lit {
                while i <= j {
                    out.push(b' ');
                    i += 1;
                }
                continue;
            }
        }

        out.push(b);
        i += 1;
    }

    String::from_utf8(out).expect("masked ASCII/UTF-8")
}

/// Returns byte ranges of `masked` that belong to test code.
pub(crate) fn test_code_ranges(rel: &str, masked: &str) -> Vec<std::ops::Range<usize>> {
    if is_test_only_file(rel) {
        return std::iter::once(0..masked.len()).collect();
    }
    let bytes = masked.as_bytes();
    let mut ranges = Vec::new();
    let mut i = 0;

    while i < bytes.len() {
        // Look for `#[cfg(` attributes containing `test`.
        if bytes[i] == b'#' && i + 1 < bytes.len() && bytes[i + 1] == b'[' {
            let attr_start = i;
            let mut j = i + 2;
            let mut bracket_depth = 1usize;
            while j < bytes.len() && bracket_depth > 0 {
                match bytes[j] {
                    b'[' => bracket_depth += 1,
                    b']' => bracket_depth -= 1,
                    _ => {}
                }
                j += 1;
            }
            let attr_text = &masked[attr_start..j];
            let is_cfg_test = attr_text.contains("cfg") && has_word(attr_text, "test");
            if is_cfg_test {
                // Skip any following attributes on the same item, then capture
                // until the item's matching `}` or terminating `;`.
                let mut k = j;
                loop {
                    while k < bytes.len() && bytes[k].is_ascii_whitespace() {
                        k += 1;
                    }
                    if k + 1 < bytes.len() && bytes[k] == b'#' && bytes[k + 1] == b'[' {
                        k += 2;
                        let mut depth = 1usize;
                        while k < bytes.len() && depth > 0 {
                            match bytes[k] {
                                b'[' => depth += 1,
                                b']' => depth -= 1,
                                _ => {}
                            }
                            k += 1;
                        }
                    } else {
                        break;
                    }
                }
                let item_start = k;
                let mut brace_depth = 0usize;
                let mut saw_brace = false;
                while k < bytes.len() {
                    match bytes[k] {
                        b'{' => {
                            brace_depth += 1;
                            saw_brace = true;
                        }
                        b'}' => {
                            if brace_depth > 0 {
                                brace_depth -= 1;
                                if saw_brace && brace_depth == 0 {
                                    k += 1;
                                    break;
                                }
                            }
                        }
                        b';' if !saw_brace => {
                            k += 1;
                            break;
                        }
                        _ => {}
                    }
                    k += 1;
                }
                ranges.push(item_start..k);
                i = k;
                continue;
            }
            i = j;
            continue;
        }
        i += 1;
    }

    ranges
}

fn has_word(haystack: &str, word: &str) -> bool {
    let bytes = haystack.as_bytes();
    let mut start = 0;
    while let Some(offset) = haystack[start..].find(word) {
        let pos = start + offset;
        let before_ok = pos == 0 || !is_ident_char(bytes[pos - 1]);
        let after = pos + word.len();
        let after_ok = after >= bytes.len() || !is_ident_char(bytes[after]);
        if before_ok && after_ok {
            return true;
        }
        start = pos + 1;
    }
    false
}

fn is_ident_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

/// Checks whether the token immediately preceding `pos` (skipping path prefixes
/// like `crate::foo::`) is a keyword or `->` that introduces a type definition,
/// impl header, or return type rather than a struct literal expression.
fn preceded_by_non_literal_context(masked: &str, pos: usize) -> bool {
    let bytes = masked.as_bytes();
    let mut i = pos;

    // Walk backward across qualified path segments (`foo::bar::`).
    loop {
        while i > 0 && bytes[i - 1].is_ascii_whitespace() {
            i -= 1;
        }
        if i >= 2 && bytes[i - 2] == b':' && bytes[i - 1] == b':' {
            i -= 2;
            while i > 0 && bytes[i - 1].is_ascii_whitespace() {
                i -= 1;
            }
            while i > 0 && is_ident_char(bytes[i - 1]) {
                i -= 1;
            }
        } else {
            break;
        }
    }

    while i > 0 && bytes[i - 1].is_ascii_whitespace() {
        i -= 1;
    }
    if i >= 2 && bytes[i - 2] == b'-' && bytes[i - 1] == b'>' {
        return true;
    }
    let end = i;
    while i > 0 && is_ident_char(bytes[i - 1]) {
        i -= 1;
    }
    matches!(
        &masked[i..end],
        "struct" | "impl" | "for" | "trait" | "enum" | "union" | "type"
    )
}

fn audit_source(rel: &str, source: &str) -> Vec<Violation> {
    let masked = mask_comments_and_strings(source);
    let ranges = test_code_ranges(rel, &masked);
    let bytes = masked.as_bytes();
    let mut violations = Vec::new();

    for range in ranges {
        for rule in FIXTURE_RULES {
            let slice = &masked[range.clone()];
            let mut offset = 0;
            while let Some(found) = slice[offset..].find(rule.needle) {
                let pos = range.start + offset + found;
                let end = pos + rule.needle.len();
                offset += found + rule.needle.len();

                let before_ok = pos == 0 || !is_ident_char(bytes[pos - 1]);
                let after_ok = end >= bytes.len() || !is_ident_char(bytes[end]);
                if !before_ok || !after_ok {
                    continue;
                }

                let mut next = end;
                while next < bytes.len() && bytes[next].is_ascii_whitespace() {
                    next += 1;
                }
                let matched = if rule.is_struct_literal {
                    next < bytes.len()
                        && bytes[next] == b'{'
                        && !preceded_by_non_literal_context(&masked, pos)
                } else {
                    next < bytes.len() && bytes[next] == b'('
                };

                if matched {
                    let line = source[..pos].bytes().filter(|&b| b == b'\n').count() + 1;
                    violations.push(Violation {
                        file: rel.to_owned(),
                        line,
                        rule: rule.needle,
                        instead: rule.instead,
                    });
                }
            }
        }
    }

    violations
}

pub(crate) fn collect_rs_files(dir: &Path, out: &mut Vec<PathBuf>) {
    if !dir.exists() {
        return;
    }
    for entry in std::fs::read_dir(dir).expect("read source directory") {
        let entry = entry.expect("directory entry");
        let path = entry.path();
        if entry.file_type().expect("file type").is_dir() {
            collect_rs_files(&path, out);
        } else if path.extension().is_some_and(|ext| ext == "rs") {
            out.push(path);
        }
    }
}

#[test]
fn viewer_tests_use_shared_fixtures_instead_of_raw_literals() {
    let crate_root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut files = Vec::new();
    collect_rs_files(&crate_root.join("src"), &mut files);
    collect_rs_files(&crate_root.join("tests"), &mut files);
    files.sort();
    assert!(
        files.len() > 40,
        "expected viewer sources, got {}",
        files.len()
    );

    let mut violations = Vec::new();
    for path in files {
        let rel = path
            .strip_prefix(crate_root)
            .expect("under crate root")
            .to_string_lossy()
            .replace('\\', "/");
        if rel == "src/test_fixtures.rs" {
            continue;
        }
        let source = std::fs::read_to_string(&path).expect("read viewer source");
        violations.extend(audit_source(&rel, &source));
    }

    assert!(
        violations.is_empty(),
        "test code in spatial_viewer must use shared fixtures instead of raw struct literals or App::new():\n{}",
        violations
            .iter()
            .map(|v| format!("  {}:{} — raw `{}`: use {}", v.file, v.line, v.rule, v.instead))
            .collect::<Vec<_>>()
            .join("\n")
    );
}

#[test]
fn fixture_audit_catches_bypasses_and_ignores_shipped_code_and_signatures() {
    let sample = r#"
fn shipped_builder() -> ExplorerScene {
    let _ = FlyCamera { yaw: 0.0 };
    let _ = App::new();
    ExplorerScene { }
}

#[cfg(test)]
mod tests {
    fn helper() -> crate::ExplorerScene {
        let _ = "FlyCamera { yaw: 0.0 }";
        // BillboardPoint { image_id: 1 }
        let _a = ExplorerScene { };
        let _b = crate::FlyCamera { };
        let _c = BillboardPoint { };
        let _d = Window { };
        let _e = App::new();
        let _ok = PlacedWindow { };
        todo!()
    }
}
"#;
    let found = audit_source("src/example.rs", sample);
    let rules: Vec<&str> = found.iter().map(|v| v.rule).collect();
    assert_eq!(
        rules,
        vec![
            "ExplorerScene",
            "FlyCamera",
            "BillboardPoint",
            "Window",
            "App::new",
        ],
        "unexpected audit detections: {found:#?}"
    );
}

#[test]
fn scene_of_and_frame_helpers_build_and_advance_cleanly() {
    #[derive(Resource, Default)]
    struct Counter(usize);

    let scene = scene_of(3, |index, point| {
        point.position = Vec3::new(index as f32 * 2.0, 0.0, -5.0);
        point.score = Some(index as f32 * 0.25);
    });
    assert_eq!(scene.image_points.len(), 3);
    assert_eq!(scene.image_points[2].image_id, 3);
    assert_eq!(scene.image_points[2].score, Some(0.5));
    assert_eq!(scene.bounds.maximum.x, 4.0);

    let mut app = scene_app_with(scene);
    app.init_resource::<Counter>()
        .add_systems(Update, |mut counter: ResMut<Counter>| counter.0 += 1);
    advance_frames(&mut app, 2);
    assert_eq!(app.world().resource::<Counter>().0, 2);
    advance_frames_until(&mut app, "counter reaching 5", |app| {
        app.world().resource::<Counter>().0 >= 5
    });
    assert_eq!(app.world().resource::<Counter>().0, 5);
}

/// A square picture whose left half is black and white pixels in turn and
/// whose right half is green with holes, in magenta that must not show.
pub(crate) fn checks_and_holes(side: u32) -> image::RgbaImage {
    image::RgbaImage::from_fn(side, side, |x, y| {
        image::Rgba(match (x < side / 2, (x + y) % 2 == 0) {
            (true, true) => [255; 4],
            (true, false) => [0, 0, 0, 255],
            (false, true) => [0, 200, 0, 255],
            (false, false) => [255, 0, 255, 0],
        })
    })
}

/// Checks `rgba`, [`checks_and_holes`] scaled down to `side`, in the middle of
/// each half.
#[track_caller]
pub(crate) fn assert_scaled_in_linear_light(rgba: &[u8], side: u32) {
    assert_eq!(rgba.len() as u32, side * side * 4);
    let pixel = |x: u32| {
        let at = ((side / 2 * side + x) * 4) as usize;
        [rgba[at], rgba[at + 1], rgba[at + 2], rgba[at + 3]]
    };
    let near = |a: u8, b: u8| a.abs_diff(b) <= 4;
    // Half the light of white is 188 in sRGB, not 128.
    let [r, g, b, a] = pixel(side / 4);
    assert!(
        [r, g, b].iter().all(|c| near(*c, 188)) && a == 255,
        "{r} {g} {b} {a}"
    );
    let [r, g, b, a] = pixel(side * 3 / 4);
    assert!(
        near(r, 0) && near(g, 200) && near(b, 0) && near(a, 128),
        "{r} {g} {b} {a}"
    );
}
