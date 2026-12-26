//! Presses and releases, and what those who drag something make of them.

use bevy::time::TimeUpdateStrategy;
use spatial_viewer_sandbox::PluginEvent;
use spatial_viewer_ui::{BillboardControls, Chord, ControlBindings, Input};

use super::*;
use crate::audio_stream::AudioPlaybackState;
use crate::manual_spacing::{handle_selection_and_drag, HeldFacing, Placeable, PlaceableMoved};
use crate::test_fixtures::key;
use crate::video_controls::{release_slider_drag, VideoControlsState};
use crate::video_stream::VideoPlaybackState;
use crate::video_strip::{handle_video_strip_input, strip_for_test};
use crate::viewer_plugins::scene_3d::handle_plugin_3d_interactions;

/// Off the middle of the view.
const ASIDE: Vec2 = Vec2::new(900.0, 250.0);

/// The pointer aside, with everyone there who drags something.
fn view_with_draggers() -> View {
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

/// Something a press drags.
#[derive(Clone, Copy, Debug)]
enum Dragged {
    Slider,
    Primitive,
}

impl Dragged {
    /// Puts it under the pointer.
    fn place(self, view: &mut View) {
        let at = under_pointer(view);
        match self {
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
fn every_press_and_release_is_told_in_its_order_and_place() {
    const PRESS: bool = true;
    const RELEASE: bool = false;
    /// What the button did in each frame, the next one 100 pixels further
    /// right and a second later; and what each told, in which frame's place.
    type Case = (&'static [&'static [bool]], &'static [(&'static str, usize)]);
    let cases: [Case; 4] = [
        (
            &[&[PRESS, RELEASE], &[], &[]],
            &[("press", 0), ("click", 0), ("", 2)],
        ),
        (
            &[&[PRESS], &[RELEASE, PRESS], &[], &[RELEASE], &[]],
            &[
                ("press", 0),
                ("release", 1),
                ("press", 1),
                ("release", 3),
                ("", 4),
            ],
        ),
        (
            &[&[PRESS, RELEASE, PRESS], &[RELEASE], &[], &[], &[]],
            &[
                ("press", 0),
                ("click", 0),
                ("press", 0),
                ("release", 1),
                ("", 4),
            ],
        ),
        (
            &[&[PRESS, RELEASE], &[PRESS, RELEASE], &[], &[], &[]],
            &[
                ("press", 0),
                ("click", 0),
                ("press", 1),
                ("click", 1),
                ("", 4),
            ],
        ),
    ];
    let place = |frame: usize| Vec2::new(300.0 + 100.0 * frame as f32, 400.0);
    for (frames, told) in cases {
        let mut view = View::over(&[]);
        view.frame();
        view.app.insert_resource(TimeUpdateStrategy::ManualDuration(
            std::time::Duration::from_secs(1),
        ));
        for (frame, turns) in frames.iter().enumerate() {
            view.point_at(place(frame));
            for down in *turns {
                view.button(Action::Select, *down);
            }
            let pointer = view.frame();
            let edge = match (pointer.pressed(), pointer.ended()) {
                (Some(_), false) => "press",
                (None, true) if pointer.clicked() => "click",
                (None, true) => "release",
                (None, false) => "",
                (Some(_), true) => unreachable!("one a frame"),
            };
            let (expected, of) = told[frame];
            assert_eq!(edge, expected, "frame {frame} of {frames:?}");
            assert_eq!(pointer.cursor(), Some(place(of)), "{frame} of {frames:?}");
        }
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
        view.button(Action::Select, true);
        view.button(Action::Select, false);
        view.frame();
        view.point_at(View::SIZE.as_vec2() * 0.5);
        view.place(Kind::LoadedPicture, NEAR);
        view.button(Action::Select, true);
        for (frame, picture_held) in [false, true, true].into_iter().enumerate() {
            view.frame();
            let context = format!("{dragged:?}, frame {frame}");
            assert_eq!(dragged.dragged_to(&mut view), None, "{context}");
            let selection = view.app.world().resource::<SelectionState>();
            assert_eq!(selection.holds_item(), picture_held, "{context}");
        }
    }
}

#[test]
fn a_drag_ends_and_settles_also_when_something_else_takes_the_pointer() {
    let ways_out: [fn(&mut View); 2] = [
        // Let go, and pressed on the interface, within one frame.
        |view| {
            view.capture(|capture| capture.pointer_over_ui = true);
            view.button(Action::Select, false);
            view.button(Action::Select, true);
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
