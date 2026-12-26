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
    // After a look the cursor is where the viewer put it, or the system has
    // left it somewhere else.
    for (dragged, is_put) in Dragged::ALL
        .map(|dragged| [(dragged, true), (dragged, false)])
        .concat()
    {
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
        let put = windows.single(world).unwrap().cursor_position().unwrap();
        let mut cursor = if is_put { put } else { Vec2::new(150.0, 600.0) };
        let mut now = after;
        for _ in 0..2 {
            let again = drag(&mut view, cursor) - now;
            assert!(
                (0.7..1.4).contains(&(again / step)),
                "{dragged:?} went {again} on, and {step} before; cursor put: {is_put}"
            );
            cursor = view.cursor;
            now += again;
        }
    }
}

#[test]
fn a_held_press_has_no_pointer_while_the_user_looks_around() {
    // Windows gives the cursor back a frame later.
    for (kind, is_late) in Kind::ALL
        .map(Some)
        .into_iter()
        .chain([None])
        .flat_map(|kind| [(kind, false), (kind, true)])
    {
        let mut view = View::over(kind.as_slice());
        view.app
            .world_mut()
            .resource_mut::<RightDragCursorState>()
            .set_defer_cursor_restore_for_test(is_late);
        if kind != Some(Kind::AxisGizmo) {
            view.point_at(ASIDE);
        }
        if let Some(kind) = kind {
            view.place(kind, NEAR);
        }
        let context = format!("{kind:?}, cursor late: {is_late}");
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
        if is_late {
            view.frame();
        }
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
        let pointer = view.frame();
        assert!(pointer.ended(), "{context}");
        assert!(!pointer.clicked(), "{context}: the view turned");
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

#[derive(Clone, Copy, Debug, PartialEq)]
enum What {
    Press { selects: bool, on_card: bool },
    Release { clicks: bool },
    RightClick { on_card: bool },
    Nothing,
}

/// What was told, and all that led to it since the last time.
#[derive(Clone, Debug, PartialEq)]
struct Told {
    what: What,
    /// Where the pointer is to the right, for who has it.
    at: Option<f32>,
    with_shift: bool,
    scrolled: f32,
    looked: f32,
}

/// What the scene was told in the frames so far.
#[derive(Default)]
struct Heard {
    told: Vec<Told>,
    scrolled: f32,
    looked: f32,
}

impl Heard {
    fn tell(&mut self, what: What, at: Option<f32>, with_shift: bool) {
        let scrolled = std::mem::take(&mut self.scrolled);
        let looked = std::mem::take(&mut self.looked);
        self.told.push(Told {
            what,
            at,
            with_shift,
            scrolled,
            looked,
        });
    }

    fn listen(&mut self, view: &View, shift: Input) {
        let world = view.app.world();
        let pointer = world.resource::<ScenePointer>();
        self.scrolled += pointer.wheel();
        self.looked += world.resource::<RightDragCursorState>().look_delta().x;
        let Input::Key(shift) = shift else {
            unreachable!("Shift is a key");
        };
        let with_shift = world.resource::<ButtonInput<KeyCode>>().pressed(shift);
        let at = pointer.cursor().map(|cursor| cursor.x);
        let on_card = |owner: &PointerOwner| owner.target().is_some();
        if let Some(press) = &pointer.press {
            match press.phase {
                PressPhase::Began => {
                    let on_card = on_card(&press.owner);
                    let selects = press.selects;
                    self.tell(What::Press { selects, on_card }, at, with_shift);
                }
                PressPhase::Held => {}
                PressPhase::Ended => {
                    let clicks = pointer.clicked();
                    self.tell(What::Release { clicks }, at, with_shift);
                }
            }
        }
        if let Some(owner) = pointer.right_clicked() {
            let on_card = on_card(owner);
            self.tell(What::RightClick { on_card }, at, with_shift);
        }
    }
}

/// The rules of the pointer, one event after the other, along a line across
/// the view.
struct Model {
    /// The inputs that press, and whether they select.
    presses: Vec<(Input, bool)>,
    look: Input,
    shift: Input,
    card: std::ops::Range<f32>,
    center: f32,
    now: f64,
    cursor: f32,
    with_shift: bool,
    press: Option<ModelPress>,
    looking: Option<ModelLook>,
    /// Since the last button: how far the mouse went, the way it took, and
    /// where to, if it moved.
    motion: (f32, f32, Option<f32>),
    heard: Heard,
}

struct ModelPress {
    by: Input,
    on_card: bool,
    since: f64,
    at: f32,
    travelled: f32,
    has_scrolled: bool,
}

#[derive(Default)]
struct ModelLook {
    turns: bool,
    delta: f32,
    way: f32,
    way_of_press: f32,
}

impl Model {
    /// Takes in what the mouse did up to here.
    fn settle(&mut self) {
        let (delta, way, to) = std::mem::take(&mut self.motion);
        if self.is_turning() {
            self.heard.looked += delta;
            return;
        }
        self.cursor = to.unwrap_or(self.cursor);
        let Some(look) = &mut self.looking else {
            if let Some(press) = &mut self.press {
                press.travelled += way;
                press.at = self.cursor;
            }
            return;
        };
        look.delta += delta;
        look.way += way;
        if self.press.is_some() {
            look.way_of_press += way;
        }
        if look.way >= 4.0 {
            look.turns = true;
            self.heard.looked += look.delta;
            self.cursor = self.center;
        }
    }

    fn is_turning(&self) -> bool {
        self.looking.as_ref().is_some_and(|look| look.turns)
    }

    fn turn(&mut self, input: Input, down: bool) {
        if input == self.shift {
            self.with_shift = down;
            return;
        }
        let presses = self.presses.iter().find(|(by, _)| *by == input).copied();
        if input != self.look && presses.is_none() {
            return;
        }
        self.settle();
        let shift = self.with_shift;
        if input == self.look && down {
            self.looking = Some(ModelLook::default());
        } else if input == self.look {
            let look = self.looking.take().unwrap();
            if look.turns {
                self.cursor = self.press.as_ref().map_or(self.center, |press| press.at);
                return;
            }
            let mut on_card = self.card.contains(&self.cursor);
            if let Some(press) = &mut self.press {
                press.travelled += look.way_of_press;
                press.at = self.cursor;
                on_card = press.on_card;
            }
            let what = What::RightClick { on_card };
            self.heard.tell(what, Some(self.cursor), shift);
        } else if down && self.press.is_none() {
            let at = self.cursor;
            let on_card = self.card.contains(&at);
            self.press = Some(ModelPress {
                by: input,
                on_card,
                since: self.now,
                at,
                travelled: 0.0,
                has_scrolled: false,
            });
            if let Some(look) = &mut self.looking {
                look.way_of_press = 0.0;
            }
            let (_, selects) = presses.unwrap();
            let what = What::Press { selects, on_card };
            self.heard.tell(what, Some(at), shift);
        } else if let Some(press) = self.press.take_if(|press| !down && press.by == input) {
            let is_quick = self.now - press.since < 0.35;
            let clicks = press.travelled < 4.0 && is_quick && !press.has_scrolled;
            let at = (!self.is_turning()).then_some(press.at);
            self.heard.tell(What::Release { clicks }, at, shift);
        }
    }
}

/// Numbers below the one asked for, the same every run.
pub(super) fn numbers(seed: u64) -> impl FnMut(u64) -> u64 {
    let mut state = seed;
    move |below| {
        state = state.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mixed = (state ^ (state >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        let mixed = (mixed ^ (mixed >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        (mixed ^ (mixed >> 31)) % below
    }
}

/// Any input, in any number of frames, against [`Model`].
#[test]
fn whatever_comes_in_a_frame_is_told_as_it_happened() {
    let mut clicks = 0;
    let mut drags = 0;
    for seed in 0..48_u64 {
        let mut random = numbers(seed);
        let mut view = View::over(&[]);
        view.place(Kind::Card, NEAR);
        let mut live = Live::of(view);
        let (left, look) = (live.input(Action::Select), live.input(Action::Look));
        let other = Input::Key(key(&live.view.app, Action::PauseMenu));
        let shift = Input::Key(Modifier::Shift.keys()[0]);
        // The left button selects, both do, or the key alone does.
        let presses = match seed % 3 {
            0 => vec![(left, true)],
            1 => vec![(left, true), (other, true)],
            _ => vec![(left, false), (other, true)],
        };
        let world = live.view.app.world_mut();
        let mut bindings = world.resource_mut::<ControlBindings>();
        for (slot, by) in [left, other].into_iter().enumerate() {
            let bound = presses.contains(&(by, true)).then_some(Chord::plain(by));
            bindings.set_slot(Action::Select, slot, bound).unwrap();
        }
        world
            .resource_mut::<RightDragCursorState>()
            .set_defer_cursor_restore_for_test(false);
        let half_width = {
            let mut cameras =
                world.query_filtered::<(&Camera, &GlobalTransform), With<FlyCamera>>();
            let (camera, pose) = cameras.single(world).unwrap();
            let edge = Vec3::new(BILLBOARD_WORLD_SIZE * 0.5, 0.0, -NEAR);
            camera.world_to_viewport(pose, edge).unwrap().x - 640.0
        };
        let mut model = Model {
            presses,
            look,
            shift,
            card: 640.0 - half_width..640.0 + half_width,
            center: 640.0,
            now: 0.0,
            cursor: live.cursor().x,
            with_shift: false,
            press: None,
            looking: None,
            motion: default(),
            heard: Heard::default(),
        };
        let mut heard = Heard::default();
        let mut down: Vec<Input> = Vec::new();
        // What came, for reading a failure.
        let mut came = format!("seed {seed}:");
        for _ in 0..60 {
            let seconds = [0.016, 0.4][usize::from(random(4) == 0)];
            model.now += seconds;
            let frame_of = |seconds| {
                TimeUpdateStrategy::ManualDuration(std::time::Duration::from_secs_f64(seconds))
            };
            live.view.app.insert_resource(frame_of(seconds));
            let told = model.heard.told.len();
            let cursor = model.cursor;
            came += &format!("\n  {seconds} s, {told} told, at {cursor}:");
            let mut has_looked = false;
            for _ in 0..random(7) {
                match random(12) {
                    0 | 1 => {
                        live.scroll(1.0);
                        came += " wheel,";
                        // Before a press, it was for what the pointer was on.
                        model.heard.scrolled += 1.0;
                        if let Some(press) = &mut model.press {
                            press.has_scrolled = true;
                        }
                    }
                    // The cursor returns from a look as the viewer has a
                    // frame. Where it went before that says nothing.
                    2..=5 if has_looked => {}
                    2..=5 => {
                        let step = [1.0, 2.0, -1.0, -3.0, 37.0, -45.0][random(6) as usize];
                        let to = (live.cursor().x + step).clamp(3.0, 1277.0);
                        let step = to - live.cursor().x;
                        live.move_to(Vec2::new(to, 360.0));
                        came += &format!(" to {to},");
                        model.motion.0 += step;
                        model.motion.1 += step.abs();
                        model.motion.2 = Some(to);
                    }
                    which => {
                        let input = [left, left, other, look, look, shift][which as usize - 6];
                        let goes_down = !down.contains(&input);
                        if goes_down {
                            down.push(input);
                        } else {
                            down.retain(|held| *held != input);
                        }
                        live.turn(input, goes_down);
                        came += &format!(" {input:?} {goes_down},");
                        model.settle();
                        let was_turning = model.is_turning();
                        model.turn(input, goes_down);
                        has_looked |= was_turning && !model.is_turning();
                    }
                }
            }
            model.settle();
            let mut frames = 0;
            live.frames(|view| {
                heard.listen(view, shift);
                view.app.insert_resource(frame_of(0.0));
                frames += 1;
                assert!(frames < 20, "it is told in time");
            });
            model.motion = default();
        }
        for heard in [&mut heard, &mut model.heard] {
            heard.tell(What::Nothing, None, false);
        }
        assert_eq!(heard.told.len(), model.heard.told.len(), "{came}");
        for (index, (told, right)) in heard.told.iter().zip(&model.heard.told).enumerate() {
            assert_eq!(told, right, "{index} of {came}");
            clicks += usize::from(told.what == What::Release { clicks: true });
            drags += usize::from(told.what == What::Release { clicks: false });
        }
    }
    assert!(clicks > 50 && drags > 50, "{clicks} clicks, {drags} drags");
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
fn the_first_pixels_of_a_right_drag_go_to_what_is_held_or_to_the_view() {
    for dragged in Dragged::ALL {
        for looks in [false, true] {
            let mut view = view_with_draggers();
            dragged.place(&mut view);
            let mut live = Live::of(view);
            let (select, look) = (live.input(Action::Select), live.input(Action::Look));
            live.turn(select, true);
            live.move_to(ASIDE + Vec2::X * 20.0);
            live.frames(|_| {});
            let before = dragged.dragged_to(&mut live.view);
            assert!(before.is_some(), "{dragged:?} is dragged");
            let now = |live: &mut Live| match dragged.dragged_to(&mut live.view) {
                // It only tells when it moves.
                None if dragged == Dragged::Primitive => before,
                now => now,
            };

            live.turn(look, true);
            live.move_to(ASIDE + Vec2::X * 23.0);
            live.frames(|_| {});
            assert_eq!(now(&mut live), before, "{dragged:?}: it isn't clear yet");
            let turned = |live: &Live| {
                let look = live.view.app.world().resource::<RightDragCursorState>();
                look.look_delta().x
            };
            assert_eq!(turned(&live), 0.0);
            if looks {
                live.move_to(ASIDE + Vec2::X * 25.0);
                live.frames(|_| {});
                assert_eq!(turned(&live), 5.0, "the view has all of it");
            }
            live.turn(look, false);
            live.frames(|_| {});
            live.frames(|_| {});
            let after = now(&mut live);
            if looks {
                let slip = after.unwrap() - before.unwrap();
                assert!(slip.abs() < 1e-3, "{dragged:?} slipped by {slip}");
            } else {
                assert!(after > before, "{dragged:?} follows after all");
            }
        }
    }
}

/// Turns the view as the user looks around, in `Update` as the viewer does.
fn turn_by_look(
    look: Res<RightDragCursorState>,
    mut cameras: Query<&mut Transform, With<FlyCamera>>,
) {
    for mut camera in &mut cameras {
        camera.rotate_y(-0.002 * look.look_delta().x);
    }
}

#[test]
fn what_is_grabbed_while_looking_around_stays_where_it_was_grabbed() {
    let mut view = view_with_draggers();
    view.app
        .add_systems(Update, turn_by_look.before(handle_selection_and_drag))
        .add_plugins(TransformPlugin);
    let mut live = Live::of(view);
    let (select, look) = (live.input(Action::Select), live.input(Action::Look));
    live.turn(look, true);
    live.move_to(ASIDE + Vec2::X * 10.0);
    live.frames(|_| {});
    // Under the crosshair, and grabbed while the view turns.
    let pose = |live: &mut Live| {
        let world = live.view.app.world_mut();
        let mut cameras = world.query_filtered::<&Transform, With<FlyCamera>>();
        *cameras.single(world).unwrap()
    };
    let at = pose(&mut live).transform_point(Vec3::NEG_Z * NEAR);
    spawn_placeable(&mut live.view, at);
    live.frames(|_| {});
    live.send(MouseMotion {
        delta: Vec2::X * 60.0,
    });
    live.turn(select, true);
    live.send(MouseMotion {
        delta: Vec2::X * 60.0,
    });
    live.frames(|_| {});
    for _ in 0..3 {
        live.frames(|_| {});
        let seen = pose(&mut live).compute_affine().inverse();
        let place = item_at(&mut live.view);
        let place = seen.transform_point3(place).normalize();
        assert!(place.abs_diff_eq(Vec3::NEG_Z, 1e-3), "it is at {place}");
    }
}

#[test]
fn a_picture_is_held_by_the_spot_it_was_grabbed_at() {
    let middle = View::SIZE.as_vec2() * 0.5;
    let axes = [
        BillboardFacingAxis::All,
        BillboardFacingAxis::X,
        BillboardFacingAxis::Y,
    ];
    for (is_loaded, axis) in axes
        .into_iter()
        .flat_map(|axis| [true, false].map(|is_loaded| (is_loaded, axis)))
    {
        let context = format!("loaded: {is_loaded}, {axis:?}");
        let mut view = view_with_draggers();
        view.app.insert_resource(BillboardFacingSettings { axis });
        view.point_at(middle);
        let half = BILLBOARD_WORLD_SIZE * 0.5;
        let at = under_pointer(&mut view) - Vec3::new(half * 0.9, half * -0.6, 0.0);
        spawn_picture(view.app.world_mut(), at, is_loaded);

        let mut live = Live::of(view);
        let select = live.input(Action::Select);
        live.turn(select, true);
        let pointer = live.view.frame();
        let hit = pointer.target().expect("it is under the pointer").clone();
        assert_eq!(hit.target, PointerTarget::Picture(1), "{context}");
        let to_local = |pose: Transform| pose.compute_affine().inverse();
        let spot = to_local(picture_pose(live.view.app.world_mut())).transform_point3(hit.point);
        assert!(
            spot.x.hypot(spot.y) > half * 0.9,
            "{context}: near its edge"
        );
        let assert_under = |live: &mut Live, cursor: Vec2| {
            live.frames(|_| {});
            let world = live.view.app.world_mut();
            let grabbed = picture_pose(world).transform_point(spot);
            let mut cameras =
                world.query_filtered::<(&Camera, &GlobalTransform), With<FlyCamera>>();
            let (camera, drawn_from) = cameras.single(world).unwrap();
            let shown = camera.world_to_viewport(drawn_from, grabbed).unwrap();
            let beside = shown.distance(cursor);
            assert!(beside < 1.0, "{context}: {beside} pixels off");
        };
        assert_under(&mut live, middle);
        for notches in [4.0, 6.0, -5.0] {
            live.scroll(notches);
            assert_under(&mut live, middle);
        }
        live.move_to(middle + Vec2::new(150.0, 40.0));
        assert_under(&mut live, middle + Vec2::new(150.0, 40.0));
        let position = picture_pose(live.view.app.world_mut()).translation;
        assert!(position.length() > NEAR * 1.3, "{context}: it went away");
    }
}

#[test]
fn what_is_held_keeps_the_wheel_from_the_interface() {
    #[derive(Resource, Default)]
    struct Scrolled(f32);
    let scrolls = |mut wheel: MessageReader<MouseWheel>, mut scrolled: ResMut<Scrolled>| {
        scrolled.0 = wheel.read().map(|wheel| wheel.y).sum();
    };
    for (kind, held, reaches_it) in [
        (Kind::LoadedPicture, false, true),
        (Kind::LoadedPicture, true, false),
        (Kind::PanelBar, true, false),
        (Kind::PluginPrimitive, true, false),
        (Kind::PanelContent, true, true),
    ] {
        let mut view = View::over(&[kind]);
        view.app
            .init_resource::<Scrolled>()
            .add_systems(Update, scrolls);
        view.place(kind, NEAR);
        let mut live = Live::of(view);
        let select = live.input(Action::Select);
        live.turn(select, held);
        live.frames(|_| {});
        // Dragged over a panel of the interface, say.
        live.view.capture(|capture| capture.pointer_over_ui = held);
        live.scroll(1.0);
        live.frames(|_| {});
        let scrolled = live.view.app.world().resource::<Scrolled>().0;
        assert_eq!(scrolled != 0.0, reaches_it, "{kind:?}, held: {held}");
    }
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
