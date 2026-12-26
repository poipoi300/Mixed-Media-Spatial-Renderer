//! Presses and releases, and what those who drag something make of them.

use bevy::input::keyboard::{Key, KeyboardInput, NativeKey};
use bevy::input::mouse::MouseButtonInput;
use bevy::input::ButtonState;
use bevy::time::TimeUpdateStrategy;
use bevy::window::CursorMoved;
use spatial_viewer_sandbox::PluginEvent;
use spatial_viewer_ui::{
    BillboardControls, BillboardFacingAxis, BillboardFacingSettings, Chord, ControlBindings, Input,
    InputFrames, Modifier, Modifiers, SelectionBox,
};

use super::*;
use crate::audio_stream::AudioPlaybackState;
use crate::manual_spacing::{
    handle_selection_and_drag, HeldFacing, ImagePointIndex, Placeable, PlaceableMoved,
};
use crate::test_fixtures::{key, start_looking, stop_looking};
use crate::video_controls::{ray_plane_hit, release_slider_drag, VideoControlsState};
use crate::video_stream::VideoPlaybackState;
use crate::video_strip::{handle_video_strip_input, strip_for_test};
use crate::viewer_plugins::scene_3d::handle_plugin_3d_interactions;

/// Off the middle of the view, which is where a look-drag has the cursor.
pub(super) const ASIDE: Vec2 = Vec2::new(900.0, 250.0);

/// The pointer aside, with everyone there who drags something.
pub(super) fn view_with_draggers() -> View {
    let mut view = View::over(&[]);
    view.app
        .init_resource::<VideoControlsState>()
        .init_resource::<VideoPlaybackState>()
        .insert_resource(AudioPlaybackState::without_output())
        .add_systems(
            Update,
            (
                release_slider_drag,
                handle_video_strip_input,
                handle_plugin_3d_interactions,
                handle_selection_and_drag,
            )
                .chain(),
        );
    view.point_at(ASIDE);
    view
}

/// Where the pointer is, `NEAR`.
fn under_pointer(view: &mut View) -> Vec3 {
    view.frame();
    let (origin, toward) = view.app.world().resource::<ScenePointer>().ray().unwrap();
    origin + toward * NEAR
}

fn spawn_placeable(view: &mut View, at: Vec3) -> Entity {
    let bounds = Rect::from_center_size(Vec2::ZERO, Vec2::splat(2.0));
    let surface = PointerSurface::default().with(Region::Handle, RegionShape::Rect(bounds));
    let world = view.app.world_mut();
    let item = spawn_surface(world, surface, Transform::from_translation(at));
    world.entity_mut(item).insert(Placeable {
        bounds,
        facing: HeldFacing::Viewer,
    });
    item
}

/// The pose of the only picture, wherever it is shown.
pub(super) fn picture_pose(world: &mut World) -> Transform {
    let position = world.resource::<ExplorerScene>().image_points[0].position;
    let mut pose = Transform::from_translation(position);
    let mut cameras = world.query_filtered::<&Transform, With<FlyCamera>>();
    let camera = cameras.single(world).unwrap();
    let facing = world.resource::<BillboardFacingSettings>();
    crate::folders::face_camera(&mut pose, camera, facing);
    pose
}

/// Shows picture 1 alone, at `at`: loaded, or as a tile of the atlas.
pub(super) fn spawn_picture(world: &mut World, at: Vec3, is_loaded: bool) {
    let point = crate::test_fixtures::point(1, at);
    world.insert_resource(ImagePointIndex::new(std::slice::from_ref(&point)));
    world.resource_mut::<ExplorerScene>().image_points = vec![point.clone()];
    if is_loaded {
        let pose = picture_pose(world);
        let (entity, _) = crate::image_loading::make_test_resident(world, point);
        world
            .entity_mut(entity)
            .insert((pose, GlobalTransform::from(pose), Visibility::Visible));
    } else {
        let tile = BaseBillboardAtlas::showing_picture_at(at, BILLBOARD_WORLD_SIZE, true);
        world.insert_resource(tile);
    }
}

/// Everything a press drags that does not turn with the view.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Dragged {
    Arrow,
    SelectionBox,
    Slider,
    Primitive,
}

impl Dragged {
    const ALL: [Self; 4] = [
        Self::Arrow,
        Self::SelectionBox,
        Self::Slider,
        Self::Primitive,
    ];

    /// Puts it under the pointer.
    fn place(self, view: &mut View) {
        let at = under_pointer(view);
        match self {
            Self::Arrow => {
                let item = spawn_placeable(view, at);
                let world = view.app.world_mut();
                world
                    .resource_mut::<TranslateGizmo>()
                    .set_for_test(item, at - Vec3::X * 1.2, 2.0);
                world
                    .resource_mut::<SelectionState>()
                    .select_only([], [], [item]);
            }
            Self::SelectionBox => {}
            Self::Slider => {
                let world = view.app.world_mut();
                let mut video = crate::test_fixtures::point(10, at + Vec3::Y * 3.0);
                video.is_video = true;
                let (entity, _) = crate::image_loading::make_test_resident(world, video);
                world
                    .get_mut::<crate::image_loading::MediaBillboard>(entity)
                    .unwrap()
                    .duration_seconds = Some(60.0);
                let (strip, timeline) = strip_for_test(10);
                let scale = 3.0 / timeline.length;
                let middle = timeline.at(0.5).extend(0.0) * scale;
                let pose = Transform::from_translation(at - middle).with_scale(Vec3::splat(scale));
                let shown = (GlobalTransform::from(pose), InheritedVisibility::VISIBLE);
                world.spawn((strip, pose, shown));
            }
            Self::Primitive => {
                view.place(Kind::PluginPrimitive, NEAR);
            }
        }
    }

    /// How far to the right it was dragged by the last frame; `None` when it
    /// is not dragged.
    fn dragged_to(self, view: &mut View) -> Option<f32> {
        let world = view.app.world_mut();
        match self {
            Self::Arrow => {
                let mut items = world.query_filtered::<&Transform, With<Placeable>>();
                Some(items.single(world).unwrap().translation.x)
            }
            Self::SelectionBox => world.resource::<SelectionBox>().rect.map(|rect| rect.max.x),
            Self::Slider => {
                let controls = world.resource::<VideoControlsState>();
                controls.dragged_slider()?;
                controls.clock(10).map(|clock| clock.normalized_time())
            }
            Self::Primitive => {
                let events = world.resource_mut::<PluginScene3dState>().drain_events();
                events.into_iter().rev().find_map(|(_, event)| match event {
                    PluginEvent::ScenePrimDrag {
                        pos,
                        is_final: false,
                        ..
                    } => Some(pos[0]),
                    _ => None,
                })
            }
        }
    }
}

#[test]
fn looking_around_moves_nothing_that_is_dragged() {
    for dragged in Dragged::ALL {
        let mut view = view_with_draggers();
        dragged.place(&mut view);
        view.button(Action::Select, true);
        view.frame();
        let drag = |view: &mut View, from: Vec2| {
            view.move_mouse(20.0);
            view.point_at(from + Vec2::X * 20.0);
            view.frame();
            dragged.dragged_to(view).expect("it is dragged")
        };
        let from = drag(&mut view, ASIDE);
        let from_cursor = view.cursor;
        let before = drag(&mut view, from_cursor);
        let step = before - from;
        assert!(step > 0.0, "{dragged:?} went from {from} to {before}");

        start_looking(&mut view.app);
        for _ in 0..3 {
            view.turn(0.05);
            view.move_mouse(30.0);
            view.frame();
            let now = dragged.dragged_to(&mut view);
            assert_eq!(now, Some(before), "{dragged:?} moved with the view");
        }
        stop_looking(&mut view.app);
        view.frame();
        assert_eq!(dragged.dragged_to(&mut view), Some(before));
        view.frame();
        let after = dragged.dragged_to(&mut view).expect("it is held still");
        assert!(
            (after - before).abs() < step * 0.01,
            "{dragged:?} jumped from {before} to {after}, {step} a step"
        );

        // From wherever the cursor is now, it goes on.
        let world = view.app.world_mut();
        let mut windows = world.query_filtered::<&Window, With<PrimaryWindow>>();
        let cursor = windows.single(world).unwrap().cursor_position().unwrap();
        let again = drag(&mut view, cursor) - after;
        assert!(
            (0.7..1.4).contains(&(again / step)),
            "{dragged:?} went {again} on, and {step} before"
        );
    }
}

#[test]
fn a_held_press_has_no_pointer_while_the_user_looks_around() {
    for kind in Kind::ALL.map(Some).into_iter().chain([None]) {
        let mut view = View::over(kind.as_slice());
        if kind != Some(Kind::AxisGizmo) {
            view.point_at(ASIDE);
        }
        if let Some(kind) = kind {
            view.place(kind, NEAR);
        }
        let context = format!("{kind:?}");
        view.button(Action::Select, true);
        let point = |pointer: &ScenePointer| pointer.target().map(|hit| hit.point);
        let pointer = view.frame();
        let (held_at, on) = (pointer.cursor(), point(pointer));
        assert_eq!(held_at, Some(view.cursor), "{context}");

        start_looking(&mut view.app);
        for _ in 0..3 {
            view.turn(0.05);
            view.move_mouse(30.0);
            let pointer = view.frame();
            assert!(pointer.holds() && !pointer.drags(), "{context}: no drag");
            assert_eq!(pointer.cursor(), None, "{context}");
            assert_eq!(pointer.render_position(), None, "{context}");
            assert_eq!((pointer.ray(), pointer.view_ray()), (None, None));
            let slip = point(pointer)
                .zip(on)
                .map_or(0.0, |(now, then)| now.distance(then));
            assert!(slip < 1e-5, "{context}: it slipped by {slip}");
        }
        stop_looking(&mut view.app);
        view.frame();
        let pointer = view.frame();
        // What the user works on is in the world, and the rest turns along.
        let in_world = matches!(
            kind,
            Some(Kind::StripButton | Kind::PanelContent | Kind::CardButton | Kind::PluginPrimitive)
        );
        let cursor = pointer.cursor().expect("it is back");
        if in_world {
            let slip = point(pointer).unwrap().distance(on.unwrap());
            assert!(slip < 1e-3, "{context}: it slipped by {slip}");
            assert!(cursor.distance(held_at.unwrap()) > 50.0, "{context}");
        } else {
            assert_eq!(Some(cursor), held_at, "{context}");
        }
        view.button(Action::Select, false);
        assert!(view.frame().clicked(), "{context}: the mouse held still");
    }
}

#[test]
fn the_crosshair_points_while_the_user_looks_around() {
    let mut view = View::over(&[]);
    let card = view.place(Kind::Card, FAR);
    view.point_at(ASIDE);
    assert_eq!(*view.frame().owner(), PointerOwner::Space);
    start_looking(&mut view.app);
    assert_eq!(spot(view.frame().owner()), Some(card.clone()));
    view.button(Action::Select, true);
    assert_eq!(view.frame().pressed().and_then(spot), Some(card.clone()));
    // Let go of the look, the card is still held by its middle.
    stop_looking(&mut view.app);
    view.frame();
    let pointer = view.frame();
    assert_eq!(spot(pointer.owner()), Some(card));
    assert_eq!(pointer.cursor(), Some(View::SIZE.as_vec2() * 0.5));
}

/// A view that gets its input from the window, as events: any number of them
/// in a frame, and the pointer already where the last one left it.
pub(super) struct Live {
    pub(super) view: View,
    window: Entity,
}

impl Live {
    pub(super) fn over(kinds: &[Kind]) -> Self {
        Self::of(View::over(kinds))
    }

    pub(super) fn of(mut view: View) -> Self {
        view.app.add_plugins(bevy::input::InputPlugin);
        let world = view.app.world_mut();
        let mut windows = world.query_filtered::<Entity, With<PrimaryWindow>>();
        let window = windows.single(world).unwrap();
        view.frame();
        Self { view, window }
    }

    pub(super) fn send(&mut self, event: impl Into<WindowEvent>) {
        self.view.app.world_mut().write_message(event.into());
    }

    pub(super) fn turn(&mut self, input: Input, down: bool) {
        let window = self.window;
        let state = if down {
            ButtonState::Pressed
        } else {
            ButtonState::Released
        };
        match input {
            Input::Mouse(button) => self.send(MouseButtonInput {
                button,
                state,
                window,
            }),
            Input::Key(key_code) => self.send(KeyboardInput {
                key_code,
                logical_key: Key::Unidentified(NativeKey::Unidentified),
                state,
                text: None,
                repeat: false,
                window,
            }),
            _ => unreachable!("a key or a button"),
        }
    }

    pub(super) fn cursor(&self) -> Vec2 {
        let window = self.view.app.world().get::<Window>(self.window).unwrap();
        window.cursor_position().unwrap()
    }

    pub(super) fn move_to(&mut self, position: Vec2) {
        let delta = position - self.cursor();
        self.view.point_at(position);
        let window = self.window;
        self.send(CursorMoved {
            window,
            position,
            delta: Some(delta),
        });
        self.send(MouseMotion { delta });
    }

    pub(super) fn scroll(&mut self, notches: f32) {
        scroll(self.view.app.world_mut(), notches);
    }

    /// Runs until all of it is told.
    pub(super) fn frames(&mut self, mut each: impl FnMut(&mut View)) {
        loop {
            self.view.frame();
            each(&mut self.view);
            let input = self.view.app.world().resource::<InputFrames>();
            if !input.is_waiting() {
                return;
            }
        }
    }

    pub(super) fn input(&self, action: Action) -> Input {
        Input::Mouse(mouse_button(&self.view.app, action))
    }
}

#[test]
fn another_button_takes_nothing_over_from_the_one_held() {
    for key_first in [true, false] {
        let mut view = View::over(&[]);
        let left = mouse_button(&view.app, Action::Select);
        let key = key(&view.app, Action::PauseMenu);
        let chord = Chord::plain(Input::Key(key));
        let mut bindings = view.app.world_mut().resource_mut::<ControlBindings>();
        assert!(bindings.set_slot(Action::Select, 0, Some(chord)).is_ok());
        // The key selects, and the left button is left to the interface.
        let press = |view: &mut View, by_key: bool, down: bool| {
            let world = view.app.world_mut();
            if by_key {
                let mut keys = world.resource_mut::<ButtonInput<KeyCode>>();
                keys.clear();
                if down {
                    keys.press(key);
                } else {
                    keys.release(key);
                }
            } else {
                let mut buttons = world.resource_mut::<ButtonInput<MouseButton>>();
                if down {
                    buttons.press(left);
                } else {
                    buttons.release(left);
                }
            }
        };
        let picture = view.place(Kind::LoadedPicture, FAR);
        press(&mut view, key_first, true);
        let pointer = view.frame();
        assert_eq!(spot(pointer.owner()), Some(picture.clone()));
        assert_eq!(pointer.pressed().is_some(), key_first, "only one selects");
        let card = view.place(Kind::Card, NEAR);
        for down in [true, false] {
            press(&mut view, !key_first, down);
            let pointer = view.frame();
            assert!(pointer.holds() && pointer.pressed().is_none());
            assert_eq!(spot(pointer.owner()), Some(picture.clone()));
        }
        press(&mut view, key_first, false);
        let pointer = view.frame();
        assert!(pointer.ended());
        assert_eq!(spot(pointer.owner()), Some(picture));
        assert_eq!(spot(view.frame().owner()), Some(card));
    }
}

#[test]
fn a_click_lets_go_before_the_next_press_takes_something() {
    for dragged in [Dragged::Slider, Dragged::Primitive] {
        let mut view = view_with_draggers();
        dragged.place(&mut view);
        let middle = View::SIZE.as_vec2() * 0.5;
        view.point_at(middle);
        view.place(Kind::LoadedPicture, NEAR);
        view.point_at(ASIDE);
        let mut live = Live::of(view);
        let select = live.input(Action::Select);
        // All within one frame.
        live.turn(select, true);
        live.turn(select, false);
        live.move_to(middle);
        live.turn(select, true);
        let mut held = Vec::new();
        live.frames(|view| {
            let selection = view.app.world().resource::<SelectionState>();
            let picture = selection.holds_item();
            held.push((picture, dragged.dragged_to(view).is_some()));
        });
        // A slider is held from its press on.
        let slides = dragged == Dragged::Slider;
        let expected = [(false, slides), (false, false), (true, false)];
        assert_eq!(held, expected, "{dragged:?}");
    }
}

/// Where the placeable is that a view shows.
fn item_at(view: &mut View) -> Vec3 {
    let world = view.app.world_mut();
    let mut items = world.query_filtered::<&Transform, With<Placeable>>();
    items.single(world).unwrap().translation
}

#[test]
fn clicks_and_drags_within_one_frame_are_what_they_were() {
    let mut view = view_with_draggers();
    let at = under_pointer(&mut view);
    let item = spawn_placeable(&mut view, at);
    let mut live = Live::of(view);
    let select = live.input(Action::Select);
    let clicks = |live: &mut Live| {
        let mut clicks = 0;
        live.frames(|view| {
            let pointer = view.app.world().resource::<ScenePointer>();
            clicks += usize::from(pointer.clicked());
        });
        clicks
    };
    for _ in 0..2 {
        live.turn(select, true);
        live.turn(select, false);
    }
    assert_eq!(clicks(&mut live), 2);
    assert_eq!(item_at(&mut live.view), at);

    live.turn(select, true);
    live.move_to(ASIDE + Vec2::X * 120.0);
    live.turn(select, false);
    assert_eq!(clicks(&mut live), 0, "it is a drag");
    let pose = GlobalTransform::from(*live.view.app.world().get::<Transform>(item).unwrap());
    let (origin, toward) = live
        .view
        .app
        .world()
        .resource::<ScenePointer>()
        .ray()
        .unwrap();
    let grabbed = ray_plane_hit(origin, toward, &pose).unwrap();
    assert!(grabbed.length() < 1e-2, "it came along: {grabbed}");
}

#[test]
fn a_press_ends_with_the_button_that_began_it() {
    let mut live = Live::over(&[]);
    let left = live.input(Action::Select);
    let [control, _] = Modifier::Ctrl.keys().map(Input::Key);
    let chord = Chord {
        modifiers: Modifiers::CTRL,
        ..Chord::plain(left)
    };
    let mut bindings = live.view.app.world_mut().resource_mut::<ControlBindings>();
    bindings.set_slot(Action::Select, 0, Some(chord)).unwrap();
    let holds = |live: &mut Live, input, down| {
        live.turn(input, down);
        live.view.frame().holds()
    };
    assert!(!holds(&mut live, control, true));
    assert!(holds(&mut live, left, true));
    assert!(holds(&mut live, control, false), "the button is still down");
    // Neither does it take another binding for it to end.
    let mut bindings = live.view.app.world_mut().resource_mut::<ControlBindings>();
    bindings.set_slot(Action::Select, 0, None).unwrap();
    assert!(live.view.frame().holds());
    assert!(!holds(&mut live, left, false));
    assert!(live.view.app.world().resource::<ScenePointer>().ended());
}

#[test]
fn shift_and_the_wheel_stay_with_their_click() {
    let mut view = view_with_draggers();
    let at = under_pointer(&mut view);
    spawn_picture(view.app.world_mut(), at, true);
    let mut live = Live::of(view);
    let select = live.input(Action::Select);
    let shift = Input::Key(Modifier::Shift.keys()[0]);
    let distance = |live: &mut Live| {
        let pose = picture_pose(live.view.app.world_mut());
        pose.translation.length()
    };
    let from = distance(&mut live);
    let mut selection = live.view.app.world_mut().resource_mut::<SelectionState>();
    selection.select_only([3], [], []);
    // Turned before the press, the wheel is not for the picture.
    live.scroll(5.0);
    live.turn(shift, true);
    live.turn(select, true);
    live.turn(shift, false);
    live.turn(select, false);
    live.frames(|_| {});
    let selection = live.view.app.world().resource::<SelectionState>();
    assert!(selection.is_selected(3) && selection.is_selected(1));
    assert!((distance(&mut live) - from).abs() < 1e-3);
    // And during it, it is.
    live.turn(select, true);
    live.scroll(5.0);
    live.turn(select, false);
    live.scroll(-20.0);
    live.frames(|_| {});
    assert!(distance(&mut live) > from * 1.5);
}

#[test]
fn a_drag_ends_and_settles_also_when_something_else_takes_the_pointer() {
    let ways_out: [fn(&mut View); 2] = [
        |view| {
            view.capture(|capture| capture.pointer_over_ui = true);
            view.button(Action::Select, false);
        },
        |view| view.capture(|capture| capture.menu_open = true),
    ];
    for way_out in ways_out {
        let mut view = view_with_draggers();
        let mut controls = view.app.world_mut().resource_mut::<BillboardControls>();
        controls.snap_to_grid = true;
        let at = under_pointer(&mut view);
        let item = spawn_placeable(&mut view, at);
        view.button(Action::Select, true);
        view.frame();
        view.move_mouse(40.0);
        view.point_at(ASIDE + Vec2::new(37.0, 19.0));
        view.frame();
        let settled = |view: &mut View| {
            let mut moves = view
                .app
                .world_mut()
                .resource_mut::<Messages<PlaceableMoved>>();
            let settled =
                |moved| matches!(moved, PlaceableMoved::Settled { entity, .. } if entity == item);
            moves.drain().filter(|moved| settled(*moved)).count()
        };
        let position = |view: &View| view.app.world().get::<Transform>(item).unwrap().translation;
        assert_eq!(settled(&mut view), 0);
        assert!(position(&view).distance(at) > 0.05, "it is dragged");

        way_out(&mut view);
        view.frame();
        assert_eq!(settled(&mut view), 1);
        let dropped_at = position(&view);
        let on_grid = (dropped_at / BILLBOARD_WORLD_SIZE).round() * BILLBOARD_WORLD_SIZE;
        assert!(dropped_at.distance(on_grid) < 1e-3, "{dropped_at}");

        view.move_mouse(200.0);
        view.point_at(ASIDE - Vec2::X * 200.0);
        view.frame();
        assert_eq!(settled(&mut view), 0);
        assert_eq!(position(&view), dropped_at);
        assert!(!view.app.world().resource::<SelectionState>().holds_item());
    }
}
