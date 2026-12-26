use super::*;
use crate::arrangement_history::ArrangementHistory;
use crate::folders::{record_arrangement_history, ManualArrangement};
use crate::live_windows::{placement, resize_live_windows, show_live_window_frames};
use crate::manual_spacing::SelectionState;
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
            record_arrangement_history,
        )
            .chain(),
    );
    let assets = LiveWindowAssets {
        quad: default(),
        panel: default(),
    };
    let root = spawn(&mut app, &assets, 1);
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
        .unwrap()
        .waiting_since
        .is_none());
    let placed = &app.world().resource::<WindowArrangement>().current.windows[0];
    assert_eq!(placed.size, START);
    assert_eq!(placed.anchor, WindowAnchor::Pinned(Transform::IDENTITY));
    app.world_mut()
        .write_message(crate::manual_spacing::PlaceableMoved::Lifted(root));
    app.world_mut()
        .get_mut::<Transform>(root)
        .unwrap()
        .translation
        .x += 2.;
    app.update();
    assert!(app
        .world()
        .get::<LiveWindow>(root)
        .unwrap()
        .pending
        .is_none());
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
        .adopt_window(WindowId::for_tests(2));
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
    let (mut app, window) = fixture(false);
    let original = app.world().resource::<ViewSettings>().discover_size;
    let root = gallery(&mut app, Transform::IDENTITY);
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

fn spawn(app: &mut App, assets: &LiveWindowAssets, id: u32) -> Entity {
    app.world_mut()
        .resource_scope(|world, mut materials: Mut<Assets<StandardMaterial>>| {
            spawn_live_window(
                &mut world.commands(),
                assets,
                &mut materials,
                placement::StartedWindow {
                    id: WindowId::for_tests(id),
                    process_id: 1,
                    title: "Fixture".into(),
                    capture: WindowCapture::for_tests(),
                    frame_size: START,
                },
                Transform::IDENTITY,
            )
        })
}

fn gallery(app: &mut App, pose: Transform) -> Entity {
    use crate::window_frame::{FrameContent, FramedSurfaceGeometry, FRAME_PIXEL};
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
    *app.world_mut().get_mut::<Transform>(root).unwrap() = pose;
    app.update();
    root
}

fn second_window(app: &mut App) -> Entity {
    let root = spawn(
        app,
        &LiveWindowAssets {
            quad: default(),
            panel: default(),
        },
        2,
    );
    app.world_mut().flush();
    app.update();
    root
}

fn deliver(app: &mut App, root: Entity, size: UVec2) {
    app.world()
        .get::<LiveWindow>(root)
        .unwrap()
        .capture
        .deliver_for_tests(size.x, size.y);
    app.update();
}

#[test]
fn another_clients_reply_during_a_hold_preserves_the_move() {
    let (mut app, a) = fixture(false);
    let b = second_window(&mut app);
    app.world_mut()
        .resource_mut::<SelectionState>()
        .set_pressing(true);
    app.world_mut()
        .get_mut::<Transform>(b)
        .unwrap()
        .translation
        .x = 7.;
    app.update();
    deliver(&mut app, a, UVec2::new(600, 300));
    app.world_mut()
        .resource_mut::<SelectionState>()
        .set_pressing(false);
    app.update();
    undo(&mut app);
    assert_eq!(
        *app.world().get::<Transform>(b).unwrap(),
        Transform::IDENTITY
    );
    assert!(app.world().get::<LiveWindow>(a).unwrap().pending.is_none());
}

#[test]
fn gallery_moves_are_steps_but_reopening_keeps_the_new_location() {
    let (mut app, _) = fixture(false);
    let start = Transform::from_xyz(1., 2., 3.);
    let root = gallery(&mut app, start);
    let original = app.world().resource::<ViewSettings>().discover_size;
    let large = original + UVec2::splat(200);
    resize(&mut app, root, large, false);
    let resized = *app.world().get::<Transform>(root).unwrap();
    app.world_mut()
        .get_mut::<Transform>(root)
        .unwrap()
        .translation
        .y += 3.;
    app.update();
    undo(&mut app);
    assert_eq!(app.world().resource::<ViewSettings>().discover_size, large);
    assert_eq!(*app.world().get::<Transform>(root).unwrap(), resized);
    app.world_mut().despawn(root);
    app.update();
    let here = Transform::from_xyz(7., 4., -30.);
    let new = gallery(&mut app, here);
    undo(&mut app);
    assert_eq!(
        app.world().resource::<ViewSettings>().discover_size,
        original
    );
    assert_eq!(*app.world().get::<Transform>(new).unwrap(), here);
}

#[test]
fn a_refused_resize_leaves_no_empty_undo_step() {
    let (mut app, root) = fixture(false);
    resize(&mut app, root, UVec2::new(100, 300), false);
    for _ in 0..6 {
        app.update();
    }
    assert!(!app.world().resource::<ArrangementHistory>().can_undo());
}

#[test]
fn a_close_and_a_gallery_open_do_not_take_a_held_move_with_them() {
    let (mut app, a) = fixture(false);
    let b = second_window(&mut app);
    app.world_mut()
        .resource_mut::<SelectionState>()
        .set_pressing(true);
    app.world_mut()
        .get_mut::<Transform>(b)
        .unwrap()
        .translation
        .x = 7.;
    app.world()
        .get::<LiveWindow>(a)
        .unwrap()
        .capture
        .close_for_tests();
    let panel = gallery(&mut app, Transform::from_xyz(2., 3., 4.));
    app.world_mut()
        .resource_mut::<SelectionState>()
        .set_pressing(false);
    app.update();
    undo(&mut app);
    assert_eq!(
        *app.world().get::<Transform>(b).unwrap(),
        Transform::IDENTITY
    );
    assert!(app.world().get::<LiveWindow>(a).is_none());
    assert_eq!(
        app.world().get::<Transform>(panel).unwrap().translation,
        Vec3::new(2., 3., 4.)
    );
}

#[test]
fn a_reply_after_history_settles_still_keeps_the_opposite_edge() {
    let (mut app, root) = fixture(false);
    let requested = UVec2::new(753, 300);
    resize(&mut app, root, requested, false);
    for _ in 0..7 {
        app.update();
    }
    assert_eq!(
        app.world().resource::<WindowArrangement>().current.windows[0].size,
        START
    );
    deliver(&mut app, root, requested);
    let pose = app.world().get::<Transform>(root).unwrap();
    let shift = (requested.x - START.x) as f32 * super::super::WINDOW_PIXEL_WORLD_SIZE * 0.5;
    assert!((pose.translation.x - shift).abs() < 1e-5);
}

#[test]
fn redo_supersedes_a_late_undo_even_if_the_old_image_is_still_visible() {
    let (mut app, root) = fixture(false);
    // The top edge leaves the bar in place. The target can therefore
    // match both the stale image and its pose while undo is outstanding.
    let larger = UVec2::new(500, 400);
    app.world_mut().write_message(FrameResize {
        root,
        size: larger,
        edge: IVec2::Y,
        dragging: false,
    });
    app.update();
    deliver(&mut app, root, larger);
    undo(&mut app);
    for _ in 0..7 {
        app.update();
    }
    let pending = app
        .world()
        .get::<LiveWindow>(root)
        .unwrap()
        .pending
        .unwrap();
    assert_eq!(pending.size, START);
    assert!(pending.waiting_since.is_none());
    app.world_mut()
        .resource_scope(|world, mut history: Mut<ArrangementHistory>| {
            assert!(history.redo(
                &mut ManualArrangement::default(),
                &mut world.resource_mut::<WindowArrangement>()
            ));
        });
    app.update();
    assert_eq!(
        app.world()
            .get::<LiveWindow>(root)
            .unwrap()
            .pending
            .unwrap()
            .size,
        larger
    );
    deliver(&mut app, root, START);
    deliver(&mut app, root, larger);
    assert!(app
        .world()
        .get::<LiveWindow>(root)
        .unwrap()
        .pending
        .is_none());
}

#[test]
fn restoring_an_unanswered_size_clears_its_old_edge() {
    let (mut app, a) = fixture(false);
    let b = second_window(&mut app);
    let size = UVec2::new(900, 300);
    resize(&mut app, a, size, false);
    app.world_mut()
        .get_mut::<Transform>(b)
        .unwrap()
        .translation
        .x = 3.;
    app.update();
    undo(&mut app);
    let restored = *app.world().get::<Transform>(a).unwrap();
    deliver(&mut app, a, size);
    assert_eq!(*app.world().get::<Transform>(a).unwrap(), restored);
}

#[test]
fn undo_and_redo_shortcuts_wait_for_the_pointer_to_release() {
    use crate::arrangement_history::apply_edit_requests;
    use crate::scene_pointer::{PointerTarget, ScenePointer};
    use spatial_viewer_ui::EditControls;
    let (mut app, root) = fixture(false);
    app.init_resource::<EditControls>()
        .add_systems(PreUpdate, apply_edit_requests);
    let moved = Transform::from_xyz(1., 2., 3.);
    *app.world_mut().get_mut::<Transform>(root).unwrap() = moved;
    app.update();
    for (key, before, after) in [
        (KeyCode::KeyZ, moved, Transform::IDENTITY),
        (KeyCode::KeyY, Transform::IDENTITY, moved),
    ] {
        app.world_mut()
            .resource_mut::<ScenePointer>()
            .hold_for_test(PointerTarget::Surface(root), true, None);
        resize(&mut app, root, START, true);
        let shortcut = |app: &mut App| {
            let mut keys = app.world_mut().resource_mut::<ButtonInput<KeyCode>>();
            keys.press(KeyCode::ControlLeft);
            keys.press(key);
            app.update();
            app.world_mut()
                .resource_mut::<ButtonInput<KeyCode>>()
                .reset_all();
        };
        shortcut(&mut app);
        assert_eq!(*app.world().get::<Transform>(root).unwrap(), before);
        app.insert_resource(ScenePointer::default());
        resize(&mut app, root, START, false);
        shortcut(&mut app);
        assert_eq!(*app.world().get::<Transform>(root).unwrap(), after);
    }
}
