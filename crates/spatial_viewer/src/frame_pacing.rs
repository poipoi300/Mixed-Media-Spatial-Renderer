//! Winit's reactive mode wakes on input, window and user events even during
//! a wait. For a new animation, call `commands.trigger(crate::frame_pacing::Draw)`
//! from its update through its final step. Never walk the pictures to find it.

use std::time::Duration;

use bevy::{
    ecs::system::SystemParam,
    prelude::*,
    render::view::screenshot::Screenshot,
    window::{Monitor, WindowEvent},
    winit::{EventLoopProxy, UpdateMode, WinitSettings, WinitUserEvent},
};
use spatial_viewer_ui::{
    scenery::{Background, ScenerySettings},
    ControlInput, PauseMenuState,
};

use crate::{
    base_tile_loader::BaseTileLoader,
    benchmark::{BenchmarkRun, HeadlessBenchmark, HeadlessScreenshot},
    discover_world::DiscoverCardMinimize,
    fit_view::CameraFlight,
    folders::{BillboardMotion, RetiringBillboard, WithheldPlaceholders},
    image_loading::{billboard_work_paused, ImageLoadingState},
    image_morph::ImageMorph,
    mid_tile_loader::MidTileLoader,
    performance::PerformanceHarness,
    run_environment::DisplayProbe,
    scenery::{SceneryTime, Simulation},
    session_stream::{SessionStreamTask, YIELD_FRAME_INTERVAL, YIELD_IDLE_FRAME_INTERVAL},
    splat::{systems::SplatLoadQueue, SplatResidency},
    trajectories::TrajectoryPaths,
    ui_gallery::UiGalleryRun,
    video_controls::VideoControlsState,
    video_stream::VideoPlaybackState,
    ExplorerScene, FlyCamera,
};

#[derive(Event)]
pub(crate) struct Draw;

#[derive(Resource, Default)]
pub(crate) struct Pacing {
    active: bool,
    quiet_since: Option<Duration>,
    samples: u32,
    pub(crate) resting: bool,
}

pub(crate) fn wake(proxy: &Option<EventLoopProxy<WinitUserEvent>>) {
    if let Some(proxy) = proxy {
        let _ = proxy.send_event(WinitUserEvent::WakeUp);
    }
}

pub(crate) struct FramePacingPlugin;

impl Plugin for FramePacingPlugin {
    fn build(&self, app: &mut App) {
        app.add_plugins(schedule_frames)
            .add_systems(Last, activity.before(pace));
    }
}

pub(crate) fn schedule_frames(app: &mut App) {
    app.init_resource::<WinitSettings>()
        .init_resource::<Pacing>()
        .add_observer(|_: On<Draw>, mut pacing: ResMut<Pacing>| pacing.active = true)
        .add_systems(Last, pace);
}

type Motion = Or<(
    With<BillboardMotion>,
    With<RetiringBillboard>,
    With<DiscoverCardMinimize>,
)>;

#[derive(SystemParam)]
struct Media<'w> {
    loading: Res<'w, ImageLoadingState>,
    base: Res<'w, BaseTileLoader>,
    mid: Res<'w, MidTileLoader>,
    catalog: Option<Res<'w, spatial_viewer_ui::StartMenuState>>,
    renderer: Res<'w, crate::splat::SplatActive>,
    splats: Option<Res<'w, SplatLoadQueue>>,
    residency: Option<Res<'w, SplatResidency>>,
    controls: Res<'w, VideoControlsState>,
    playback: Res<'w, VideoPlaybackState>,
}

#[allow(clippy::too_many_arguments)]
fn activity(
    mut events: MessageReader<WindowEvent>,
    monitors: Query<(), Changed<Monitor>>,
    mut removed: RemovedComponents<Monitor>,
    input: ControlInput,
    camera: Query<(&Transform, &FlyCamera)>,
    mut previous: Local<Option<Transform>>,
    flight: Res<CameraFlight>,
    paths: Res<TrajectoryPaths>,
    motion: Query<(), Motion>,
    withheld: Res<WithheldPlaceholders>,
    scenery: (Res<ScenerySettings>, Res<SceneryTime>, Res<Simulation>),
    morph: Res<ImageMorph>,
    scene: Res<ExplorerScene>,
    media: Media,
    pause: (Res<PauseMenuState>, Res<spatial_viewer_ui::UiInputCapture>),
    mut pacing: ResMut<Pacing>,
) {
    pacing.active |=
        !events.is_empty() || !monitors.is_empty() || !removed.is_empty() || input.any_input_held();
    events.clear();
    removed.clear();
    let (pause, capture) = pause;
    let navigation = !spatial_viewer_ui::pause_menu_captures_input(Some(&pause), Some(&capture));
    if let Ok((pose, fly)) = camera.single() {
        pacing.active |=
            previous.replace(*pose) != Some(*pose) || (navigation && fly.velocity != Vec3::ZERO);
    }
    let (sky, held, simulation) = scenery;
    let receiving = crate::billboards_active(media.renderer)
        && !billboard_work_paused(&pause, media.catalog.as_deref());
    pacing.active |= !motion.is_empty()
        || !withheld.waiting.is_empty()
        || morph.is_unsettled(&scene)
        || (navigation && (flight.is_active() || paths.playing))
        || (!pause.paused
            && (media.playback.playing_or_seeking(&media.controls)
                || morph.video().is_some_and(|video| video.playing())))
        || (held.0.is_none()
            && sky.enabled()
            && (sky.water
                || sky.physics
                || sky.sakura
                || simulation.has_any_fire()
                || (sky.background == Background::Sky && sky.clouds > 0.)))
        || (!media.loading.uploads_paused()
            && ((receiving
                && (media.loading.has_work_in_progress()
                    || !media.base.workers_idle()
                    || !media.mid.workers_idle()))
                || media.splats.is_some_and(|queue| queue.in_flight() != 0)
                || media.residency.is_some_and(|cache| cache.uploads_pending())));
}

fn resting_interval(millihertz: Option<u32>) -> Duration {
    let hz = millihertz
        .filter(|&rate| rate > 0)
        .map_or(60., |rate| (f64::from(rate) / 4000.).max(30.));
    Duration::from_secs_f64(1. / hz)
}

#[allow(clippy::too_many_arguments)]
fn pace(
    time: Res<Time<Real>>,
    display: DisplayProbe,
    session: Option<Res<SessionStreamTask>>,
    benchmark: Option<Res<BenchmarkRun>>,
    harness: Option<Res<PerformanceHarness>>,
    headless: Option<Res<HeadlessBenchmark>>,
    capture: Option<Res<HeadlessScreenshot>>,
    gallery: Option<Res<UiGalleryRun>>,
    screenshots: Query<(), With<Screenshot>>,
    mut pacing: ResMut<Pacing>,
    mut settings: ResMut<WinitSettings>,
) {
    let full_speed = benchmark.is_some_and(|run| run.is_active())
        || harness.is_some()
        || headless.is_some()
        || capture.is_some()
        || gallery.is_some()
        || !screenshots.is_empty();
    let active = std::mem::take(&mut pacing.active) || full_speed;
    if active {
        pacing.quiet_since = Some(time.elapsed());
        pacing.samples = 0;
    } else {
        pacing.samples = pacing.samples.saturating_add(1);
    }
    // Temporal reconstruction needs actual samples even after a very slow frame.
    let since = *pacing.quiet_since.get_or_insert(time.elapsed());
    let settled =
        pacing.samples >= 16 && time.elapsed().saturating_sub(since) >= Duration::from_millis(300);
    let yielding = session.is_some_and(|s| s.yielding()) && !full_speed;
    let mut next = WinitSettings::game();
    if full_speed {
        next.unfocused_mode = UpdateMode::Continuous;
    } else if yielding {
        next.focused_mode = UpdateMode::reactive(if active {
            YIELD_FRAME_INTERVAL
        } else {
            YIELD_IDLE_FRAME_INTERVAL
        });
        next.unfocused_mode = next.focused_mode;
    } else if settled {
        if pacing.resting {
            return;
        }
        let period = resting_interval(display.refresh_millihertz());
        next.focused_mode = UpdateMode::reactive(period);
        next.unfocused_mode =
            UpdateMode::reactive_low_power(period.max(Duration::from_secs_f64(1. / 60.)));
    }
    pacing.resting = settled && !yielding;
    if settings.focused_mode != next.focused_mode || settings.unfocused_mode != next.unfocused_mode
    {
        *settings = next;
    }
}

#[cfg(test)]
mod tests;
