use super::*;
use crate::arrangement_history::ArrangementHistory;
use crate::folders::ManualArrangement;
use crate::live_windows::{placement, resize_live_windows, show_live_window_frames};
use crate::window_frame::FrameResize;
use bevy::time::TimeUpdateStrategy;
use desktop_windows::WindowCapture;
use std::time::Duration;

const START: UVec2 = UVec2::new(500, 300);

fn fixture(docked: bool) -> (App, Entity) {
    let mut app = crate::test_fixtures::scene_app();
    app.insert_resource(TimeUpdateStrategy::ManualDuration(Duration::from_millis(
        100,
    )))
    .init_resource::<WindowArrangement>()
    .init_resource::<LiveWindowKeyboard>()
    .init_resource::<DiscoverInWorld>()
    .add_message::<FrameResize>()
    .add_systems(
        Update,
        (
            restore_window_arrangement,
            show_live_window_frames,
            resize_live_windows,
            crate::discover_world::resize_gallery,
            placement::layout_live_screens,
            track_window_arrangement,
            |mut history: ResMut<ArrangementHistory>, windows: Res<WindowArrangement>| {
                history.record(&ManualArrangement::default(), &windows)
            },
        )
            .chain(),
    );
    let assets = LiveWindowAssets {
        quad: default(),
        panel: default(),
    };
    let root =
        app.world_mut()
            .resource_scope(|world, mut materials: Mut<Assets<StandardMaterial>>| {
                spawn_live_window(
                    &mut world.commands(),
                    &assets,
                    &mut materials,
                    placement::StartedWindow {
                        id: WindowId::for_tests(1),
                        process_id: 1,
                        title: "Fixture".into(),
                        capture: WindowCapture::for_tests(),
                        frame_size: START,
                    },
                    Transform::IDENTITY,
                )
            });
    if docked {
        spawn_screen(
            &mut app.world_mut().commands(),
            &assets,
            Transform::IDENTITY,
            vec![root],
        );
    }
    app.insert_resource(assets);
    app.world_mut().flush();
    app.update();
    (app, root)
}

fn resize(app: &mut App, root: Entity, size: UVec2, dragging: bool) {
    app.world_mut().write_message(FrameResize {
        root,
        size,
        edge: IVec2::X,
        dragging,
    });
    app.update();
}

fn undo(app: &mut App) {
    app.world_mut()
        .resource_scope(|world, mut history: Mut<ArrangementHistory>| {
            assert!(history.undo(
                &mut ManualArrangement::default(),
                &mut world.resource_mut::<WindowArrangement>()
            ));
        });
    app.update();
}

#[test]
fn an_ignored_resize_cannot_shift_a_later_move_or_undo() {
    let (mut app, root) = fixture(false);
    resize(&mut app, root, UVec2::new(100, 300), false);
    for _ in 0..6 {
        app.update();
    }
    assert!(app
        .world()
        .get::<LiveWindow>(root)
        .unwrap()
        .pending
        .is_none());
    let placed = &app.world().resource::<WindowArrangement>().current.windows[0];
    assert_eq!(placed.size, START);
    assert_eq!(placed.anchor, WindowAnchor::Pinned(Transform::IDENTITY));
    app.world_mut()
        .get_mut::<Transform>(root)
        .unwrap()
        .translation
        .x += 2.;
    app.update();
    for _ in 0..2 {
        undo(&mut app);
        assert_eq!(
            *app.world().get::<Transform>(root).unwrap(),
            Transform::IDENTITY
        );
        assert_eq!(
            app.world().get::<LiveWindow>(root).unwrap().frame_size,
            START
        );
    }
}

#[test]
fn resizing_a_docked_window_is_one_undo_step() {
    let (mut app, root) = fixture(true);
    resize(&mut app, root, UVec2::new(760, 300), true);
    resize(&mut app, root, UVec2::new(933, 623), false);
    for _ in 0..3 {
        app.update();
    }
    app.world()
        .get::<LiveWindow>(root)
        .unwrap()
        .capture
        .deliver_for_tests(928, 620);
    for _ in 0..4 {
        app.update();
    }
    assert!(app
        .world()
        .get::<LiveWindow>(root)
        .unwrap()
        .pending
        .is_some());
    for _ in 0..3 {
        app.update();
    }
    let placed = &app.world().resource::<WindowArrangement>().current.windows[0];
    assert_eq!(placed.size, UVec2::new(928, 620));
    assert_eq!(placed.anchor, WindowAnchor::Docked(0));
    undo(&mut app);
    assert_eq!(
        app.world()
            .get::<LiveWindow>(root)
            .unwrap()
            .pending
            .unwrap()
            .size,
        START
    );
    assert!(!app.world().resource::<ArrangementHistory>().can_undo());
}

#[test]
fn adopting_during_a_drag_does_not_swallow_the_resize() {
    let (mut app, root) = fixture(false);
    resize(&mut app, root, UVec2::new(750, 300), true);
    app.world_mut()
        .resource_mut::<WindowArrangement>()
        .adopt_this_frame();
    app.update();
    resize(&mut app, root, UVec2::new(800, 300), false);
    undo(&mut app);
    assert_eq!(
        app.world()
            .get::<LiveWindow>(root)
            .unwrap()
            .pending
            .unwrap()
            .size,
        START
    );
}

#[test]
fn a_late_window_reply_does_not_swallow_discover_undo() {
    use crate::window_frame::{FrameContent, FramedSurfaceGeometry, FRAME_PIXEL};
    let (mut app, window) = fixture(false);
    let original = app.world().resource::<ViewSettings>().discover_size;
    let root = app.world_mut().spawn(DiscoverGalleryBillboard).id();
    WindowFrame::attach(
        &mut app.world_mut().commands(),
        root,
        &default(),
        FramedSurfaceGeometry::from_pixel_size(original, FRAME_PIXEL),
        Some(default()),
        FrameContent::Client,
    );
    app.world_mut().flush();
    app.update();
    resize(&mut app, root, original + UVec2::splat(100), true);
    app.world()
        .get::<LiveWindow>(window)
        .unwrap()
        .capture
        .deliver_for_tests(640, 360);
    app.update();
    resize(&mut app, root, original + UVec2::splat(200), false);
    undo(&mut app);
    assert!(app
        .world()
        .get::<LiveWindow>(window)
        .unwrap()
        .pending
        .is_none());
    assert_eq!(
        app.world().resource::<ViewSettings>().discover_size,
        original
    );
    assert_eq!(
        *app.world().get::<Transform>(root).unwrap(),
        Transform::IDENTITY
    );
}
