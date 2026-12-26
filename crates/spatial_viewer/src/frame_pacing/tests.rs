use super::*;
use crate::image_loading::FrameUploadBudget;
use crate::test_fixtures::{
    advance_frames, camera_at, point, points, scene_app, spawn_primary_window, start_looking,
    stop_looking,
};
use bevy::{
    time::TimeUpdateStrategy,
    window::{WindowFocused, WindowResized},
};

fn parked() -> App {
    let mut app = scene_app();
    app.insert_resource(TimeUpdateStrategy::ManualDuration(Duration::from_millis(
        25,
    )))
    .init_resource::<SceneryTime>()
    .init_resource::<ScenerySettings>()
    .init_resource::<Simulation>()
    .init_resource::<TrajectoryPaths>()
    .init_resource::<WithheldPlaceholders>()
    .init_resource::<BenchmarkRun>()
    .init_resource::<VideoControlsState>()
    .init_resource::<VideoPlaybackState>()
    .init_resource::<FrameUploadBudget>()
    .init_resource::<crate::splat::SplatActive>()
    .insert_resource(BaseTileLoader::in_memory(1))
    .insert_resource(MidTileLoader::new())
    .add_message::<WindowEvent>()
    .add_plugins(FramePacingPlugin);
    camera_at(Transform::IDENTITY).spawn(app.world_mut());
    settle(&mut app);
    app
}

fn mode(app: &App) -> UpdateMode {
    app.world().resource::<WinitSettings>().focused_mode
}

#[track_caller]
fn settle(app: &mut App) {
    advance_frames(app, 18);
    assert_eq!(mode(app), UpdateMode::reactive(resting_interval(None)));
}

#[track_caller]
fn active(app: &mut App) {
    app.update();
    assert_eq!(mode(app), UpdateMode::Continuous);
    advance_frames(app, 18);
    assert_eq!(mode(app), UpdateMode::Continuous);
}

#[test]
fn quarter_refresh_with_a_floor_and_unknown_monitor_fallback() {
    for (rate, hz) in [
        (None, 60.),
        (Some(0), 60.),
        (Some(60_000), 30.),
        (Some(120_000), 30.),
        (Some(144_000), 36.),
        (Some(239_760), 59.94),
        (Some(240_000), 60.),
    ] {
        assert_eq!(resting_interval(rate), Duration::from_secs_f64(1. / hz));
    }
}

#[test]
fn events_wake_immediately_then_wait_for_time_and_history() {
    let mut app = parked();
    for event in [
        WindowEvent::WindowResized(WindowResized {
            window: Entity::PLACEHOLDER,
            width: 5120.,
            height: 1440.,
        }),
        WindowEvent::WindowFocused(WindowFocused {
            window: Entity::PLACEHOLDER,
            focused: true,
        }),
        WindowEvent::MouseMotion(bevy::input::mouse::MouseMotion { delta: Vec2::X }),
    ] {
        app.world_mut().write_message(event);
        app.update();
        assert_eq!(mode(&app), UpdateMode::Continuous);
        advance_frames(&mut app, 15);
        assert_eq!(mode(&app), UpdateMode::Continuous);
        app.update();
        assert_eq!(mode(&app), UpdateMode::reactive(resting_interval(None)));
    }
    let monitor = app
        .world_mut()
        .spawn(Monitor {
            name: None,
            physical_height: 1440,
            physical_width: 5120,
            physical_position: IVec2::ZERO,
            refresh_rate_millihertz: Some(240_000),
            scale_factor: 1.,
            video_modes: vec![],
        })
        .id();
    app.update();
    assert_eq!(mode(&app), UpdateMode::Continuous);
    settle(&mut app);
    app.world_mut().despawn(monitor);
    app.update();
    assert_eq!(mode(&app), UpdateMode::Continuous);
    settle(&mut app);
    start_looking(&mut app);
    active(&mut app);
    stop_looking(&mut app);
    settle(&mut app);
    app.insert_resource(TimeUpdateStrategy::ManualDuration(Duration::from_millis(
        10,
    )));
    app.world_mut().trigger(Draw);
    app.update();
    advance_frames(&mut app, 29);
    assert_eq!(mode(&app), UpdateMode::Continuous);
    app.update();
    assert_eq!(mode(&app), UpdateMode::reactive(resting_interval(None)));
}

#[test]
fn camera_motion_and_paths_run_until_paused_or_finished() {
    let mut app = parked();
    let camera = app
        .world_mut()
        .query_filtered::<Entity, With<FlyCamera>>()
        .single(app.world())
        .unwrap();
    app.world_mut()
        .get_mut::<Transform>(camera)
        .unwrap()
        .translation
        .x = 1.;
    app.update();
    assert_eq!(mode(&app), UpdateMode::Continuous);
    settle(&mut app);
    app.world_mut()
        .get_mut::<FlyCamera>(camera)
        .unwrap()
        .velocity
        .x = f32::EPSILON;
    active(&mut app);
    app.world_mut()
        .get_mut::<FlyCamera>(camera)
        .unwrap()
        .velocity = Vec3::ZERO;
    settle(&mut app);
    app.world_mut().resource_mut::<TrajectoryPaths>().playing = true;
    active(&mut app);
    app.world_mut().resource_mut::<TrajectoryPaths>().playing = false;
    settle(&mut app);
    app.world_mut().resource_mut::<CameraFlight>().orbit_to(
        &Transform::IDENTITY,
        &Transform::from_translation(Vec3::X),
        Vec3::ZERO,
    );
    active(&mut app);
    app.add_systems(Update, crate::fit_view::fly_camera_to_fit);
    app.world_mut().resource_mut::<PauseMenuState>().paused = true;
    settle(&mut app);
    assert!(app.world().resource::<CameraFlight>().is_active());
}

#[test]
fn motion_placeholders_and_morphs_keep_drawing_until_done() {
    let mut app = parked();
    let card = app.world_mut().spawn(BillboardMotion::delayed(0.2)).id();
    active(&mut app);
    app.world_mut().despawn(card);
    settle(&mut app);
    app.world_mut()
        .resource_mut::<WithheldPlaceholders>()
        .waiting
        .insert(1, 2.);
    active(&mut app);
    app.insert_resource(WithheldPlaceholders::default());
    settle(&mut app);
    app.world_mut()
        .resource_mut::<ExplorerScene>()
        .folder_generation = 1;
    app.insert_resource(ImageMorph::displacing(
        &[point(1, Vec3::X)],
        Transform::IDENTITY,
    ));
    active(&mut app);
    app.insert_resource(ImageMorph::default());
    settle(&mut app);
}

#[test]
fn loading_and_uploads_keep_drawing_until_drained() {
    use crate::splat::{
        systems::{schedule_splat_loads, SplatPointList},
        SplatSettings, SplatStats,
    };
    use std::sync::atomic::Ordering;
    let mut app = parked();
    let _cancel = app
        .world_mut()
        .resource_mut::<ImageLoadingState>()
        .register_simulated_in_flight(point(1, Vec3::X), 0, vec![]);
    active(&mut app);
    app.insert_resource(ImageLoadingState::new(Vec::new(), 1 << 30, 1, 0));
    settle(&mut app);
    app.world()
        .resource::<BaseTileLoader>()
        .push_completed_failure_for_test(1, 0);
    active(&mut app);
    app.insert_resource(BaseTileLoader::in_memory(1));
    settle(&mut app);
    let mid = app.world().resource::<MidTileLoader>().workers_counter();
    mid.store(1, Ordering::Release);
    active(&mut app);
    mid.store(0, Ordering::Release);
    settle(&mut app);
    app.insert_resource(SplatLoadQueue::new(1))
        .insert_resource(SplatPointList(vec![point(1, -Vec3::Z)]))
        .insert_resource(SplatResidency::new(&SplatSettings::default()))
        .init_resource::<SplatStats>()
        .add_systems(Update, schedule_splat_loads);
    active(&mut app);
    app.world_mut().resource_mut::<SplatPointList>().0.clear();
    app.world_mut().resource_mut::<SplatLoadQueue>().clear();
    settle(&mut app);
    app.world_mut()
        .resource_mut::<SplatResidency>()
        .insert(
            1,
            &[0; spatial_splat::BYTES_PER_GAUSSIAN],
            Vec2::ONE,
            Mat4::IDENTITY,
        )
        .unwrap();
    active(&mut app);
    app.world_mut()
        .resource_mut::<SplatResidency>()
        .take_pending_uploads();
    settle(&mut app);
}

#[test]
fn paused_receivers_do_not_keep_the_menu_running() {
    use spatial_viewer_ui::{PauseScreen, StartMenuState};

    let mut app = parked();
    let _cancel = app
        .world_mut()
        .resource_mut::<ImageLoadingState>()
        .register_simulated_in_flight(point(1, Vec3::X), 0, vec![]);
    app.world()
        .resource::<BaseTileLoader>()
        .push_completed_failure_for_test(1, 0);
    active(&mut app);
    app.world_mut().resource_mut::<PauseMenuState>().paused = true;
    settle(&mut app);
    app.world_mut().resource_mut::<PauseMenuState>().screen = PauseScreen::CatalogOptions;
    app.world_mut().resource_mut::<StartMenuState>().loading = true;
    active(&mut app);
    app.world_mut().resource_mut::<StartMenuState>().loading = false;
    settle(&mut app);
}

#[test]
fn a_leftover_upload_budget_during_splat_rendering_is_not_activity() {
    let mut app = parked();
    app.world_mut()
        .resource_mut::<FrameUploadBudget>()
        .record_hero(1);
    app.insert_resource(crate::splat::SplatActive(true));
    settle(&mut app);
}

#[test]
fn resting_refresh_is_rechecked_even_without_a_window_event() {
    let mut app = parked();
    app.world_mut().resource_mut::<WinitSettings>().focused_mode =
        UpdateMode::reactive(resting_interval(Some(144_000)));
    app.update();
    assert_eq!(mode(&app), UpdateMode::reactive(resting_interval(None)));
}

#[test]
fn a_resting_wait_does_not_change_the_upload_allowance() {
    let mut app = parked();
    let initial = app.world().resource::<FrameUploadBudget>().limit_bytes();
    app.add_systems(PreUpdate, crate::image_loading::pace_gpu_uploads);
    settle(&mut app);
    assert_eq!(
        app.world().resource::<FrameUploadBudget>().limit_bytes(),
        initial
    );
    start_looking(&mut app);
    active(&mut app);
    assert!(app.world().resource::<FrameUploadBudget>().limit_bytes() > initial);
}

#[test]
fn only_animated_scenery_keeps_drawing() {
    let mut app = parked();
    for background in [Background::Image, Background::Panorama, Background::Sky] {
        app.insert_resource(ScenerySettings {
            background,
            clouds: 0.,
            water: false,
            ..default()
        });
        settle(&mut app);
    }
    for animate in [
        |s: &mut ScenerySettings| s.clouds = 0.5,
        |s: &mut ScenerySettings| s.water = true,
        |s: &mut ScenerySettings| s.sakura = true,
    ] {
        let still = app.world().resource::<ScenerySettings>().clone();
        animate(&mut app.world_mut().resource_mut::<ScenerySettings>());
        active(&mut app);
        app.insert_resource(still);
        settle(&mut app);
    }
}

#[test]
fn calm_water_and_stationary_physics_can_rest() {
    let mut app = parked();
    app.insert_resource(ScenerySettings {
        background: Background::Sky,
        clouds: 0.,
        water: true,
        waves: 0.,
        ..default()
    });
    settle(&mut app);
    app.world_mut().resource_mut::<ScenerySettings>().physics = true;
    settle(&mut app);
}

#[test]
fn a_paused_or_unprobeable_video_rests() {
    let mut app = parked();
    let path = std::sync::Arc::from("");
    app.world_mut()
        .resource_mut::<VideoControlsState>()
        .start_keyed_clock(1, &path, &path, 0, Some(60.), 0.);
    app.world_mut()
        .resource_mut::<VideoPlaybackState>()
        .activate(1, "", 0);
    settle(&mut app);
    app.world_mut()
        .resource_mut::<VideoControlsState>()
        .set_playing(1, true);
    settle(&mut app);
}

#[test]
fn hidden_captures_benchmarks_and_gallery_run_at_full_speed() {
    let mut app = parked();
    let win = spawn_primary_window(app.world_mut(), UVec2::new(1280, 720), None);
    app.world_mut().get_mut::<Window>(win).unwrap().visible = false;
    let shot = app.world_mut().spawn(Screenshot::primary_window()).id();
    active(&mut app);
    assert_eq!(
        app.world().resource::<WinitSettings>().unfocused_mode,
        UpdateMode::Continuous
    );
    app.world_mut().despawn(shot);
    settle(&mut app);
    app.insert_resource(HeadlessBenchmark::new(5));
    active(&mut app);
    app.world_mut().remove_resource::<HeadlessBenchmark>();
    settle(&mut app);
    app.insert_resource(HeadlessScreenshot::new("out.png".into()));
    active(&mut app);
    app.world_mut().remove_resource::<HeadlessScreenshot>();
    settle(&mut app);
    app.insert_resource(UiGalleryRun::new("gallery".into()));
    active(&mut app);
    app.world_mut().remove_resource::<UiGalleryRun>();
    settle(&mut app);
}

#[test]
fn parked_picture_count_does_not_grow_the_motion_query() {
    let mut app = parked();
    let mut motion = app.world_mut().query_filtered::<Entity, Motion>();
    assert_eq!(motion.iter(app.world()).count(), 0);
    let pictures = points(40_000, |_, _| {});
    app.world_mut().spawn_batch(
        pictures
            .iter()
            .map(|p| {
                (
                    Transform::from_translation(p.position),
                    Mesh3d::default(),
                    MeshMaterial3d::<StandardMaterial>::default(),
                )
            })
            .collect::<Vec<_>>(),
    );
    app.insert_resource(crate::test_fixtures::scene_with_points(pictures));
    app.update();
    assert_eq!(mode(&app), UpdateMode::reactive(resting_interval(None)));
    assert_eq!(motion.iter(app.world()).count(), 0);
    app.world_mut().spawn(BillboardMotion::delayed(0.2));
    assert_eq!(motion.iter(app.world()).count(), 1);
}
