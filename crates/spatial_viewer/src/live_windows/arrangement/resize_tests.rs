use super::*;
use crate::folders::record_arrangement_history;
use crate::window_frame::FrameResize;
use bevy::time::TimeUpdateStrategy;
use desktop_windows::WindowCapture;
use std::time::Duration;

const START: UVec2 = UVec2::new(500, 300);

pub(super) fn scene(app: &mut App, open: fn(Client) -> Result<StartedWindow, Error>) {
    app.insert_resource(TimeUpdateStrategy::ManualDuration(Duration::from_millis(
        100,
    )))
    .insert_resource(ReopenFixture(open))
    .insert_resource(LiveWindowAssets {
        quad: default(),
        panel: default(),
    })
    .init_resource::<LiveWindowKeyboard>()
    .init_resource::<DiscoverInWorld>()
    .add_message::<FrameResize>();
    arrange_windows(app);
    app.add_systems(
        Update,
        (
            crate::live_windows::menu::delete_selected_windows,
            record_arrangement_history,
        )
            .chain()
            .after(ArrangeWindows),
    );
}

fn fixture(docked: bool) -> (App, Entity) {
    let mut app = crate::test_fixtures::scene_app();
    app.add_plugins(TransformPlugin);
    scene(&mut app, |client| Ok(started(client, wider(600))));
    let root = window(&mut app, 1);
    if docked {
        dock(&mut app, &[root]);
    }
    (app, root)
}

pub(super) fn started(client: Client, frame_size: UVec2) -> StartedWindow {
    StartedWindow {
        id: client.0,
        process_id: client.1,
        title: "Fixture".into(),
        capture: WindowCapture::for_tests(),
        frame_size,
    }
}

pub(super) fn open(app: &mut App, client: Client, size: UVec2, pose: Transform) -> Entity {
    let started = started(client, size);
    app.world_mut()
        .resource_scope(|world, mut materials: Mut<Assets<StandardMaterial>>| {
            world.resource_scope(|world, assets: Mut<LiveWindowAssets>| {
                let stand = Stand::here(pose);
                let mut commands = world.commands();
                spawn_live_window(&mut commands, &assets, &mut materials, started, stand, None);
            });
        });
    app.world_mut().flush();
    app.update();
    entity(app, client).unwrap()
}

fn window(app: &mut App, id: u32) -> Entity {
    let client = Client(WindowId::for_tests(id), 1);
    open(app, client, START, Transform::IDENTITY)
}

pub(super) fn entity(app: &mut App, client: Client) -> Option<Entity> {
    let mut windows = app.world_mut().query::<(Entity, &LiveWindow)>();
    let mut windows = windows.iter(app.world());
    Some(windows.find(|(_, window)| window.client() == client)?.0)
}

fn dock(app: &mut App, windows: &[Entity]) {
    let clients = windows.iter().map(|&entity| client(app, entity)).collect();
    app.world_mut().resource_mut::<LiveRow>().order = clients;
    app.update();
    app.update();
}

fn client(app: &App, entity: Entity) -> Client {
    app.world().get::<LiveWindow>(entity).unwrap().client()
}

fn order(app: &App) -> Vec<Client> {
    app.world().resource::<LiveRow>().order.clone()
}

fn screen(app: &App) -> Entity {
    app.world().resource::<LiveRow>().screen.unwrap()
}

pub(super) fn press(app: &mut App) {
    app.world_mut().run_system_cached(note_wishes).unwrap();
}

/// Holds an edge, to be dragged with [`drag`].
pub(super) fn grab(app: &mut App, root: Entity, edge: IVec2) -> FrameResize {
    press(app);
    let size = app
        .world()
        .get::<WindowFrame>(root)
        .unwrap()
        .geometry
        .pixels;
    FrameResize {
        before: (size, pose(app, root)),
        root,
        edge,
        size,
        dragging: true,
    }
}

pub(super) fn drag(app: &mut App, held: FrameResize, size: UVec2, dragging: bool) {
    app.world_mut().write_message(FrameResize {
        size,
        dragging,
        ..held
    });
    app.update();
}

fn resize(app: &mut App, root: Entity, size: UVec2) {
    let held = grab(app, root, IVec2::X);
    drag(app, held, size, false);
}

pub(super) fn redo(app: &mut App) {
    app.world_mut().resource_mut::<ArrangementHistory>().request = Some(EditRequest::Redo);
    app.update();
}

pub(super) fn undo(app: &mut App) {
    app.world_mut().resource_mut::<ArrangementHistory>().request = Some(EditRequest::Undo);
    app.update();
}

pub(super) fn gallery(app: &mut App, pose: Transform) -> Entity {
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

fn deliver(app: &mut App, root: Entity, size: UVec2) {
    let request = request(app, root);
    show(app, root, size, request);
}

/// The request whose answer is out.
fn request(app: &App, root: Entity) -> Option<u64> {
    let window = app.world().get::<LiveWindow>(root).unwrap();
    window.asked.request
}

/// A frame, with the last request it answers where the system tells.
pub(super) fn show(app: &mut App, root: Entity, size: UVec2, answers: Option<u64>) {
    let window = app.world().get::<LiveWindow>(root).unwrap();
    window.capture.deliver_for_tests(size.x, size.y, answers);
    app.update();
}

pub(super) fn close(app: &mut App, root: Entity) {
    let window = app.world().get::<LiveWindow>(root).unwrap();
    window.capture.close_for_tests();
    app.update();
}

pub(super) fn delete(app: &mut App, entities: impl IntoIterator<Item = Entity>) {
    app.world_mut()
        .resource_mut::<SelectionState>()
        .select_only([], [], entities);
    app.world_mut()
        .resource_mut::<ButtonInput<KeyCode>>()
        .press(KeyCode::Delete);
    app.update();
    app.world_mut()
        .resource_mut::<ButtonInput<KeyCode>>()
        .reset_all();
}

pub(super) fn lift(app: &mut App, entities: &[Entity]) {
    press(app);
    app.world_mut()
        .resource_mut::<SelectionState>()
        .set_pressing(true);
    for &entity in entities {
        app.world_mut()
            .write_message(PlaceableMoved::Lifted(entity));
        app.world_mut()
            .get_mut::<Transform>(entity)
            .unwrap()
            .translation
            .x += 3.;
    }
    app.update();
}

/// The press ends, by a release or by a menu.
pub(super) fn end_press(app: &mut App) {
    app.world_mut()
        .resource_mut::<SelectionState>()
        .set_pressing(false);
    app.update();
}

fn moved(app: &mut App, entity: Entity) {
    lift(app, &[entity]);
    end_press(app);
}

fn moved_and_back(app: &mut App, entity: Entity) {
    lift(app, &[entity]);
    let mut pose = app.world_mut().get_mut::<Transform>(entity).unwrap();
    pose.translation.x -= 3.;
    end_press(app);
}

fn wished(app: &App, entity: Entity) -> UVec2 {
    app.world().get::<LiveWindow>(entity).unwrap().wished_size()
}

/// The size asked for, if it is not on screen.
fn pending(app: &App, entity: Entity) -> Option<UVec2> {
    let window = app.world().get::<LiveWindow>(entity).unwrap();
    window.waits().then(|| window.wished_size())
}

pub(super) fn pose(app: &App, entity: Entity) -> Transform {
    *app.world().get::<Transform>(entity).unwrap()
}

pub(super) fn size(app: &App, entity: Entity) -> UVec2 {
    app.world().get::<LiveWindow>(entity).unwrap().frame_size
}

/// The middle of the left side, which resizing by the right one holds.
fn left(app: &App, entity: Entity) -> Vec3 {
    let geometry = window_geometry(size(app, entity));
    pose(app, entity).transform_point(geometry.opposite(IVec2::X))
}

fn assert_at(at: Vec3, expected: Vec3) {
    assert!(at.abs_diff_eq(expected, 1e-4), "{at} is not {expected}");
}

fn wider(width: u32) -> UVec2 {
    UVec2::new(width, 300)
}

fn has_undo(app: &App) -> bool {
    app.world().resource::<ArrangementHistory>().can_undo()
}

fn has_redo(app: &App) -> bool {
    app.world().resource::<ArrangementHistory>().can_redo()
}

#[test]
fn moving_a_window_keeps_its_own_size_change() {
    let (mut app, a) = fixture(false);
    lift(&mut app, &[a]);
    deliver(&mut app, a, wider(700));
    end_press(&mut app);
    undo(&mut app);
    assert_eq!(pose(&app, a), Transform::IDENTITY);
    assert_eq!(size(&app, a), wider(700));
    assert!(pending(&app, a).is_none());
}

#[test]
fn moving_a_row_keeps_its_members_size_changes() {
    let (mut app, a) = fixture(true);
    let row = screen(&app);
    lift(&mut app, &[row]);
    deliver(&mut app, a, wider(700));
    end_press(&mut app);
    undo(&mut app);
    assert_eq!(pose(&app, row), Transform::IDENTITY);
    assert_eq!(size(&app, a), wider(700));
    assert!(pending(&app, a).is_none());
}

#[test]
fn a_move_before_the_answer_is_undone_to_where_the_resize_left_the_edge() {
    let (mut app, a) = fixture(false);
    let edge = left(&app, a);
    resize(&mut app, a, wider(700));
    lift(&mut app, &[a]);
    deliver(&mut app, a, wider(700));
    end_press(&mut app);
    undo(&mut app);
    assert_at(left(&app, a), edge);
    assert_eq!(size(&app, a), wider(700));
    undo(&mut app);
    assert_eq!(pending(&app, a), Some(START));
    deliver(&mut app, a, START);
    assert_eq!(pose(&app, a), Transform::IDENTITY);
}

#[test]
fn a_reply_on_move_release_does_not_steal_the_move() {
    let (mut app, a) = fixture(false);
    lift(&mut app, &[a]);
    app.world()
        .get::<LiveWindow>(a)
        .unwrap()
        .capture
        .deliver_for_tests(600, 300, None);
    end_press(&mut app);
    undo(&mut app);
    assert_eq!(pose(&app, a), Transform::IDENTITY);
    assert_eq!(size(&app, a), wider(600));
}

#[test]
fn a_refused_resize_cannot_hide_another_move() {
    let (mut app, a) = fixture(false);
    let b = window(&mut app, 2);
    moved(&mut app, b);
    resize(&mut app, a, wider(700));
    moved(&mut app, b);
    deliver(&mut app, a, START);
    for _ in 0..4 {
        app.update();
    }
    undo(&mut app);
    assert_eq!(pose(&app, b).translation.x, 3.);
    undo(&mut app);
    assert_eq!(pose(&app, b), Transform::IDENTITY);
}

#[test]
fn undo_asks_for_what_was_on_screen_at_button_down() {
    let (mut app, a) = fixture(false);
    resize(&mut app, a, wider(705));
    deliver(&mut app, a, wider(700));
    resize(&mut app, a, wider(803));
    deliver(&mut app, a, wider(800));
    undo(&mut app);
    assert_eq!(pending(&app, a), Some(wider(700)));
    deliver(&mut app, a, wider(700));
    undo(&mut app);
    assert_eq!(pending(&app, a), Some(START));
}

#[test]
fn a_window_opened_during_a_move_is_not_removed_by_undoing_the_move() {
    let (mut app, a) = fixture(true);
    lift(&mut app, &[a]);
    let b = window(&mut app, 2);
    let added = client(&app, b);
    app.world_mut().resource_mut::<LiveRow>().order.push(added);
    let wish = Wish {
        place: Place::Docked(vec![added]),
        size: None,
    };
    let row = app.world().resource::<LiveRow>();
    let edits = WindowEdit::window(added, "", [None, Some(wish)], &row.stand, row);
    app.world_mut()
        .resource_mut::<ArrangementHistory>()
        .window(edits);
    end_press(&mut app);
    undo(&mut app);
    assert_eq!(order(&app), [client(&app, a), added]);
    undo(&mut app);
    assert!(app.world().get::<LiveWindow>(b).is_none());
}

#[test]
fn a_closed_docked_neighbour_stays_gone() {
    let (mut app, a) = fixture(false);
    let b = window(&mut app, 2);
    dock(&mut app, &[b, a]);
    let original = pose(&app, a);
    let held = grab(&mut app, a, IVec2::X);
    drag(&mut app, held, wider(700), true);
    close(&mut app, b);
    drag(&mut app, held, wider(700), false);
    deliver(&mut app, a, wider(700));
    undo(&mut app);
    deliver(&mut app, a, START);
    assert_at(pose(&app, a).translation, original.translation);
    assert_eq!(order(&app), [client(&app, a)]);
}

#[test]
fn a_reopened_gallery_skips_old_moves_without_wasting_undo() {
    let (mut app, a) = fixture(false);
    moved(&mut app, a);
    let panel = gallery(&mut app, Transform::IDENTITY);
    moved(&mut app, panel);
    moved(&mut app, a);
    app.world_mut().despawn(panel);
    app.update();
    let new = gallery(&mut app, Transform::from_xyz(10., 2., 1.));
    undo(&mut app);
    undo(&mut app);
    assert_eq!(pose(&app, a), Transform::IDENTITY);
    assert_eq!(pose(&app, new).translation.x, 10.);
}

#[test]
fn a_refused_undo_leaves_nothing_to_redo() {
    let (mut app, a) = fixture(false);
    moved(&mut app, a);
    resize(&mut app, a, wider(700));
    deliver(&mut app, a, wider(700));
    undo(&mut app);
    deliver(&mut app, a, wider(700));
    redo(&mut app);
    assert_eq!(pending(&app, a), None);
    assert!(!has_redo(&app));
    undo(&mut app);
    assert!(!has_undo(&app));
}

#[test]
fn undo_of_an_unanswered_resize_leaves_the_step_before_it() {
    let (mut app, a) = fixture(false);
    moved(&mut app, a);
    resize(&mut app, a, wider(700));
    undo(&mut app);
    assert_eq!(wished(&app, a), START);
    assert_eq!(pose(&app, a).translation.x, 3.);
    undo(&mut app);
    assert_eq!(pose(&app, a), Transform::IDENTITY);
}

#[test]
fn undo_restores_a_deleted_window_then_targets_it_again() {
    let (mut app, a) = fixture(false);
    moved(&mut app, a);
    delete(&mut app, [a]);
    undo(&mut app);
    let restored = app
        .world_mut()
        .query_filtered::<Entity, With<LiveWindow>>()
        .single(app.world())
        .unwrap();
    assert_eq!(pose(&app, restored).translation.x, 3.);
    assert_eq!(pending(&app, restored).unwrap(), START);
    deliver(&mut app, restored, wider(496));
    undo(&mut app);
    assert!(pending(&app, restored).is_none());
    assert_eq!(pose(&app, restored), Transform::IDENTITY);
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
    lift(&mut app, &[root]);
    *app.world_mut().get_mut::<Transform>(root).unwrap() = moved;
    end_press(&mut app);
    app.update();
    for (key, before, after) in [
        (KeyCode::KeyZ, moved, Transform::IDENTITY),
        (KeyCode::KeyY, Transform::IDENTITY, moved),
    ] {
        app.world_mut()
            .resource_mut::<ScenePointer>()
            .hold_for_test(PointerTarget::Surface(root), true, None);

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

        shortcut(&mut app);
        assert_eq!(*app.world().get::<Transform>(root).unwrap(), after);
    }
}

#[test]
fn gallery_moves_are_steps_but_reopening_keeps_the_new_location() {
    let (mut app, _) = fixture(false);
    let start = Transform::from_xyz(1., 2., 3.);
    let root = gallery(&mut app, start);
    let original = app.world().resource::<ViewSettings>().discover_size;
    let large = original + UVec2::splat(200);
    resize(&mut app, root, large);
    let resized = *app.world().get::<Transform>(root).unwrap();
    moved(&mut app, root);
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
fn a_size_reached_during_the_drag_is_one_step() {
    let (mut app, a) = fixture(false);
    let held = grab(&mut app, a, IVec2::X);
    drag(&mut app, held, wider(700), true);
    show(&mut app, a, wider(700), None);
    drag(&mut app, held, wider(700), false);
    assert_eq!(pending(&app, a), None);
    // Its own doing: part of where the next gesture starts, never a step.
    show(&mut app, a, wider(900), None);
    undo(&mut app);
    assert_eq!(pending(&app, a), Some(START));
    show(&mut app, a, START, None);
    redo(&mut app);
    assert_eq!(pending(&app, a), Some(wider(700)));
    assert!(!has_redo(&app));
}

#[test]
fn an_unrelated_client_disappearing_costs_no_undo_and_cannot_be_reopened() {
    let (mut app, a) = fixture(false);
    let b = window(&mut app, 2);
    moved(&mut app, a);
    moved(&mut app, b);
    close(&mut app, b);
    undo(&mut app);
    assert_eq!(pose(&app, a), Transform::IDENTITY);
    assert_eq!(
        app.world_mut()
            .query::<&LiveWindow>()
            .iter(app.world())
            .count(),
        1
    );
}

#[test]
fn a_rounded_undo_and_redo_keep_the_same_edge() {
    let (mut app, a) = fixture(false);
    *app.world_mut().get_mut::<Transform>(a).unwrap() =
        Transform::from_xyz(7., -3., -4.).with_rotation(Quat::from_rotation_y(0.82));
    app.update();
    let edge = left(&app, a);
    resize(&mut app, a, wider(705));
    deliver(&mut app, a, wider(700));
    for _ in 0..2 {
        undo(&mut app);
        assert_eq!(pending(&app, a), Some(START));
        assert_at(left(&app, a), edge);
        deliver(&mut app, a, wider(496));
        assert_at(left(&app, a), edge);
        redo(&mut app);
        assert_eq!(pending(&app, a), Some(wider(705)));
        deliver(&mut app, a, wider(700));
        assert_at(left(&app, a), edge);
    }
}

#[test]
fn restoring_a_deleted_selection_rebuilds_one_row() {
    let (mut app, a) = fixture(false);
    let b = window(&mut app, 2);
    dock(&mut app, &[a, b]);
    let clients = order(&app);
    let row = screen(&app);
    delete(&mut app, [a, b]);
    app.update();
    assert!(app.world().get::<LiveScreen>(row).is_none());
    undo(&mut app);
    assert_eq!(order(&app), clients);
    app.world_mut()
        .query::<&LiveScreen>()
        .single(app.world())
        .unwrap();
}

#[test]
fn quick_undos_and_redos_do_not_wait_for_answers() {
    for answered in [false, true] {
        let (mut app, a) = fixture(false);
        let edge = left(&app, a);
        resize(&mut app, a, wider(700));
        if answered {
            deliver(&mut app, a, wider(700));
        }
        resize(&mut app, a, wider(800));
        if answered {
            deliver(&mut app, a, wider(800));
        }
        for expected in [wider(700), START] {
            undo(&mut app);
            assert_eq!(wished(&app, a), expected);
        }
        for expected in [wider(700), wider(800)] {
            redo(&mut app);
            assert_eq!(wished(&app, a), expected);
        }
        // Undone again before the redos are answered.
        for expected in [wider(700), START] {
            undo(&mut app);
            assert_eq!(wished(&app, a), expected);
        }
        deliver(&mut app, a, START);
        assert_at(left(&app, a), edge);
        assert!(!has_undo(&app));
    }
}

#[test]
fn only_the_newest_request_is_answered_by_its_answer() {
    let (mut app, a) = fixture(false);
    // A drag that passes 700 and ends at 600, then 700, undone and redone.
    let held = grab(&mut app, a, IVec2::X);
    drag(&mut app, held, wider(700), true);
    drag(&mut app, held, wider(600), false);
    let mut requests = vec![request(&app, a)];
    resize(&mut app, a, wider(700));
    requests.push(request(&app, a));
    undo(&mut app);
    requests.push(request(&app, a));
    redo(&mut app);
    // The program gets to one after the other, and repaints in between.
    let mut last = Some(0);
    for (width, answered) in
        [700, 600, 700, 600]
            .into_iter()
            .zip([Some(0), requests[0], requests[1], requests[2]])
    {
        show(&mut app, a, wider(width), last);
        show(&mut app, a, wider(width), answered);
        assert_eq!(wished(&app, a), wider(700));
        last = answered;
    }
    undo(&mut app);
    assert_eq!(wished(&app, a), wider(600));
    deliver(&mut app, a, wider(600));
    assert_eq!(pending(&app, a), None);
    undo(&mut app);
    assert_eq!(pending(&app, a), Some(START));
}

#[test]
fn frames_on_the_way_to_the_size_do_not_move_the_edge() {
    let (mut app, a) = fixture(false);
    let edge = left(&app, a);
    resize(&mut app, a, wider(700));
    for width in [650, 700] {
        show(&mut app, a, wider(width), None);
        assert_at(left(&app, a), edge);
    }
    undo(&mut app);
    assert_eq!(pending(&app, a), Some(START));
    show(&mut app, a, START, None);
    redo(&mut app);
    assert_eq!(pending(&app, a), Some(wider(700)));
}

#[test]
fn undoing_a_docked_resize_and_the_rows_move_puts_the_row_back() {
    let (mut app, a) = fixture(false);
    let b = window(&mut app, 2);
    dock(&mut app, &[a, b]);
    let (row, start) = (screen(&app), pose(&app, b));
    moved(&mut app, row);
    let edge = left(&app, b);
    resize(&mut app, b, wider(700));
    undo(&mut app);
    undo(&mut app);
    assert_eq!(pose(&app, row), Transform::IDENTITY);
    deliver(&mut app, b, START);
    assert_at(pose(&app, b).translation, start.translation);
    redo(&mut app);
    redo(&mut app);
    deliver(&mut app, b, wider(700));
    assert_at(left(&app, b), edge);
}

#[test]
fn undo_puts_dragged_windows_back_among_the_neighbours_still_open() {
    let (mut app, a) = fixture(false);
    let [b, c] = [2, 3].map(|id| window(&mut app, id));
    let [ka, kb, kc] = [a, b, c].map(|entity| client(&app, entity));
    for dragged in [[a, b], [b, a]] {
        dock(&mut app, &[a, b, c]);
        lift(&mut app, &dragged);
        end_press(&mut app);
        assert_eq!(order(&app), [kc]);
        undo(&mut app);
        assert_eq!(order(&app), [ka, kb, kc]);
    }
    dock(&mut app, &[b, a, c]);
    moved(&mut app, a);
    close(&mut app, b);
    undo(&mut app);
    assert_eq!(order(&app), [ka, kc]);
}

#[test]
fn undo_brings_back_a_row_deleted_with_its_only_window() {
    let (mut app, a) = fixture(true);
    let (row, start) = (screen(&app), pose(&app, a));
    let a_client = client(&app, a);
    moved(&mut app, row);
    delete(&mut app, [a]);
    app.update();
    assert!(app.world().get::<LiveScreen>(row).is_none());
    undo(&mut app);
    let a = entity(&mut app, a_client).unwrap();
    deliver(&mut app, a, START);
    assert_eq!(pose(&app, screen(&app)).translation.x, 3.);
    undo(&mut app);
    assert_eq!(pose(&app, screen(&app)), Transform::IDENTITY);
    assert_at(pose(&app, a).translation, start.translation);
}

#[test]
fn leaving_the_row_on_the_spot_is_a_step() {
    let (mut app, a) = fixture(true);
    let docked = order(&app);
    moved_and_back(&mut app, a);
    assert!(order(&app).is_empty());
    undo(&mut app);
    assert_eq!(order(&app), docked);
    assert!(has_redo(&app));
}

#[test]
fn a_docked_edge_stays_put_when_its_window_leaves_before_the_answer() {
    let (mut app, a) = fixture(false);
    let b = window(&mut app, 2);
    dock(&mut app, &[a, b]);
    let edge = left(&app, a);
    resize(&mut app, a, wider(700));
    moved(&mut app, a);
    deliver(&mut app, a, wider(700));
    undo(&mut app);
    assert_at(left(&app, a), edge);
    assert_eq!(size(&app, a), wider(700));
}

#[test]
fn only_steps_that_can_reach_something_are_offered() {
    let (mut app, a) = fixture(true);
    let row = screen(&app);
    let b = window(&mut app, 2);
    moved(&mut app, row);
    resize(&mut app, a, wider(700));
    moved(&mut app, b);
    close(&mut app, a);
    app.update();
    assert!(has_undo(&app));
    close(&mut app, b);
    assert!(!has_undo(&app));
}

#[test]
fn late_frames_without_numbers_leave_the_last_wish_open() {
    let (mut app, a) = fixture(false);
    resize(&mut app, a, wider(700));
    undo(&mut app);
    // A repaint from before the program heard either request, then its frame
    // for the first.
    show(&mut app, a, START, None);
    show(&mut app, a, wider(700), None);
    assert_eq!(pending(&app, a), Some(START));
    redo(&mut app);
    show(&mut app, a, START, None);
    assert_eq!(pending(&app, a), Some(wider(700)));
    // The next gesture starts from the wish, whichever frame is shown.
    resize(&mut app, a, wider(800));
    show(&mut app, a, wider(700), None);
    assert_eq!(pending(&app, a), Some(wider(800)));
    show(&mut app, a, wider(800), None);
    assert_eq!(pending(&app, a), None);
    for expected in [wider(700), START] {
        undo(&mut app);
        assert_eq!(pending(&app, a), Some(expected));
    }
    assert!(!has_undo(&app));
}

#[test]
fn a_late_frame_of_a_drag_is_not_where_the_next_gesture_starts() {
    let (mut app, a) = fixture(false);
    let held = grab(&mut app, a, IVec2::X);
    drag(&mut app, held, wider(700), true);
    show(&mut app, a, wider(700), Some(0));
    drag(&mut app, held, wider(800), true);
    drag(&mut app, held, wider(700), false);
    let last = request(&app, a);
    show(&mut app, a, wider(800), Some(0));
    assert_eq!(pending(&app, a), Some(wider(700)));
    resize(&mut app, a, wider(600));
    show(&mut app, a, wider(700), last);
    deliver(&mut app, a, wider(600));
    for expected in [wider(700), START] {
        undo(&mut app);
        assert_eq!(pending(&app, a), Some(expected));
        deliver(&mut app, a, expected);
    }
}

#[test]
fn a_window_that_comes_back_waits_for_its_own_answer() {
    let (mut app, a) = fixture(false);
    let kept = client(&app, a);
    resize(&mut app, a, wider(700));
    let first = request(&app, a);
    // The size the reopening fixture finds.
    resize(&mut app, a, wider(600));
    delete(&mut app, [a]);
    undo(&mut app);
    let a = entity(&mut app, kept).unwrap();
    show(&mut app, a, wider(700), first);
    assert_eq!(pending(&app, a), Some(wider(600)));
    deliver(&mut app, a, wider(600));
    assert_eq!(pending(&app, a), None);
}

#[test]
fn a_window_that_cannot_be_resized_any_more_is_wished_as_it_is() {
    let (mut app, a) = fixture(false);
    let held = grab(&mut app, a, IVec2::X);
    drag(&mut app, held, wider(700), true);
    let window = app.world().get::<LiveWindow>(a).unwrap();
    window.capture.fix_size_for_tests();
    drag(&mut app, held, wider(700), false);
    assert_eq!(pending(&app, a), None);
    assert!(!has_undo(&app));
}

#[test]
fn undo_in_the_frame_of_the_release_undoes_the_gallerys_resize() {
    let (mut app, _) = fixture(false);
    let root = gallery(&mut app, Transform::IDENTITY);
    let discover = |app: &App| app.world().resource::<ViewSettings>().discover_size;
    let original = discover(&app);
    moved(&mut app, root);
    let before = pose(&app, root);
    let held = grab(&mut app, root, IVec2::X);
    app.world_mut().resource_mut::<ArrangementHistory>().request = Some(EditRequest::Undo);
    drag(&mut app, held, original + UVec2::splat(200), false);
    assert_eq!(discover(&app), original);
    assert_eq!(pose(&app, root), before);
    assert!(has_undo(&app) && has_redo(&app));
}

#[test]
fn a_drag_back_to_its_start_is_no_step() {
    let (mut app, a) = fixture(true);
    let [b, c] = [2, 3].map(|id| window(&mut app, id));
    let (row, panel) = (screen(&app), gallery(&mut app, Transform::IDENTITY));
    // Both stand by an edge now, which such a drag must not forget either.
    for window in [a, b] {
        resize(&mut app, window, wider(700));
    }
    moved(&mut app, c);
    undo(&mut app);
    for entity in [row, panel, b] {
        moved_and_back(&mut app, entity);
        assert!(has_redo(&app));
    }
    let edges = [a, b].map(|window| left(&app, window));
    for (window, edge) in [a, b].into_iter().zip(edges) {
        deliver(&mut app, window, wider(700));
        assert_at(left(&app, window), edge);
    }
}

#[test]
fn undo_does_not_leave_the_row_standing_by_a_closed_window() {
    let (mut app, a) = fixture(false);
    let b = window(&mut app, 2);
    dock(&mut app, &[a, b]);
    let row = screen(&app);
    resize(&mut app, b, wider(700));
    moved(&mut app, row);
    close(&mut app, b);
    undo(&mut app);
    moved_and_back(&mut app, row);
    assert!(has_redo(&app));
}

#[test]
fn an_application_closing_as_its_window_is_let_go_leaves_no_step() {
    for docked in [false, true] {
        let (mut app, a) = fixture(docked);
        lift(&mut app, &[a]);
        app.world_mut()
            .resource_mut::<SelectionState>()
            .set_pressing(false);
        close(&mut app, a);
        assert!(!has_undo(&app));
    }
}

/// Through the resolver and the selection, so that nothing on the way from
/// the button to the history can go missing.
#[test]
fn undo_follows_real_drags_out_of_the_row_and_back_into_it() {
    use crate::manual_spacing::handle_selection_and_drag;
    use crate::scene_pointer::ScenePointerPlugin;
    use crate::test_fixtures::{
        camera_at, mouse_button, scroll, set_primary_cursor, spawn_primary_window,
    };
    let mut app = crate::test_fixtures::scene_app();
    app.add_plugins((
        TransformPlugin,
        ScenePointerPlugin,
        crate::window_frame::WindowFramePlugin,
    ))
    .init_resource::<spatial_viewer_ui::hud_style::HudTheme>()
    .init_resource::<spatial_viewer_ui::UiCursor>()
    .add_systems(Update, handle_selection_and_drag)
    .add_systems(PreUpdate, |mut shown: Query<&mut InheritedVisibility>| {
        for mut shown in &mut shown {
            *shown = InheritedVisibility::VISIBLE;
        }
    });
    scene(&mut app, |_| Err(Error::WindowClosed));
    let viewport = UVec2::new(1280, 720);
    let eye = Transform::from_xyz(0., 0., 12.);
    let view = camera_at(eye)
        .with_perspective(PerspectiveProjection {
            aspect_ratio: 1280. / 720.,
            ..default()
        })
        .with_viewport(viewport)
        .spawn(app.world_mut());
    spawn_primary_window(app.world_mut(), viewport, None);
    let [a, b] = [1, 2].map(|id| window(&mut app, id));
    dock(&mut app, &[a, b]);
    let clients = order(&app);
    let select = mouse_button(&app, spatial_viewer_ui::Action::Select);
    let point = |app: &mut App, at: Vec3| {
        let camera = app.world().get::<Camera>(view).unwrap();
        let cursor = camera.world_to_viewport(&eye.into(), at).unwrap();
        set_primary_cursor(app.world_mut(), Some(cursor));
        app.world_mut()
            .write_message(bevy::window::WindowEvent::from(
                bevy::input::mouse::MouseMotion {
                    delta: Vec2::splat(60.),
                },
            ));
        app.update();
    };
    let button = |app: &mut App, down: bool| {
        let mut buttons = app.world_mut().resource_mut::<ButtonInput<MouseButton>>();
        if down {
            buttons.press(select);
        } else {
            buttons.release(select);
        }
        app.update();
        app.world_mut()
            .resource_mut::<ButtonInput<MouseButton>>()
            .clear();
    };
    let start = pose(&app, a);
    let away = start.translation + Vec3::Y * 3.;

    // Grabbed with a turn of the wheel, which moves it in that same frame.
    point(&mut app, start.translation);
    scroll(app.world_mut(), 1.);
    button(&mut app, true);
    point(&mut app, away);
    button(&mut app, false);
    assert_eq!(order(&app), [clients[1]]);
    undo(&mut app);
    assert_eq!(order(&app), clients);
    assert_at(pose(&app, a).translation, start.translation);
    redo(&mut app);
    assert_eq!(order(&app), [clients[1]]);
    undo(&mut app);

    // Out and back into its slot leaves nothing to undo, so one key press
    // reaches the move of the row before it.
    let row = screen(&app);
    let key = app.world().get::<WindowFrame>(row).unwrap().geometry;
    let key = pose(&app, row).transform_point(key.bar_pose().translation);
    app.update();
    point(&mut app, key);
    button(&mut app, true);
    point(&mut app, key + Vec3::Y);
    button(&mut app, false);
    let up = pose(&app, a).translation;
    assert!(up.y > start.translation.y + 0.5);
    app.update();
    point(&mut app, up);
    button(&mut app, true);
    point(&mut app, up + Vec3::Y * 3.);
    assert_eq!(order(&app), [clients[1]]);
    let row_left = pose(&app, b).translation - Vec3::X * 0.5;
    point(&mut app, row_left + Vec3::Y * 0.5);
    button(&mut app, false);
    assert_eq!(order(&app), clients, "it was dropped back into its slot");
    undo(&mut app);
    assert_at(pose(&app, a).translation, start.translation);
}
