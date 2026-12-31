//! Double-clicks, and what else is to be drawn at full speed for a press.

use spatial_viewer_ui::Modifier;

use super::press_tests::Live;
use super::*;
use crate::frame_pacing::Draw;

fn over_picture() -> (View, PointerTarget) {
    let mut view = View::over(&[]);
    let (picture, _) = view.place(Kind::LoadedPicture, FAR);
    (view, picture)
}

/// A click `frames` of 16 ms after the last one, and what it double-clicked.
fn click(view: &mut View, frames: usize, pixels: f32) -> Option<PointerTarget> {
    for _ in 0..frames {
        assert_eq!(view.frame().double_clicked(), None);
    }
    view.button(Action::Select, true);
    assert_eq!(view.frame().double_clicked(), None);
    view.move_mouse(pixels);
    assert_eq!(view.frame().double_clicked(), None);
    view.button(Action::Select, false);
    let pointer = view.frame();
    // Neither waits for the other.
    assert_eq!(pointer.clicked(), pixels == 0.0);
    pointer.double_clicked().cloned()
}

#[test]
fn two_quick_clicks_on_one_thing_are_a_double_click() {
    let (mut view, picture) = over_picture();
    assert_eq!(click(&mut view, 1, 0.0), None);
    assert_eq!(click(&mut view, 5, 0.0), Some(picture.clone()));
    // A third is the first of the next.
    assert_eq!(click(&mut view, 5, 0.0), None);
    assert_eq!(click(&mut view, 5, 0.0), Some(picture));

    // The first may select it, which puts the arrows over it.
    let (mut view, picture) = over_picture();
    click(&mut view, 1, 0.0);
    let arrow = view.place(Kind::GizmoArrow, NEAR);
    assert_eq!(spot(view.frame().owner()), Some(arrow));
    assert_eq!(click(&mut view, 5, 0.0), Some(picture));

    let (mut view, _) = over_picture();
    click(&mut view, 1, 0.0);
    assert_eq!(click(&mut view, 40, 0.0), None, "too long after");

    let (mut view, _) = over_picture();
    click(&mut view, 1, 0.0);
    assert_eq!(click(&mut view, 5, 9.0), None, "a drag");
    assert_eq!(click(&mut view, 5, 0.0), None, "after a drag");

    let (mut view, _) = over_picture();
    click(&mut view, 1, 0.0);
    view.place(Kind::Card, NEAR);
    assert_eq!(click(&mut view, 5, 0.0), None, "on something else");

    let (mut view, _) = over_picture();
    click(&mut view, 1, 0.0);
    view.capture(|capture| capture.menu_open = true);
    view.frame();
    view.capture(|capture| capture.menu_open = false);
    assert_eq!(click(&mut view, 5, 0.0), None, "a modal between");

    let mut view = View::over(&[]);
    click(&mut view, 1, 0.0);
    assert_eq!(click(&mut view, 5, 0.0), None, "on nothing");
}

/// Neither click may add to the selection, or move the picture with the wheel.
#[test]
fn shift_or_the_wheel_makes_a_click_no_part_of_a_double_click() {
    let [shift, _] = Modifier::Shift.keys();
    for special in 0..2 {
        let (mut view, _) = over_picture();
        for nth in 0..2 {
            if nth == special {
                let mut keys = view.app.world_mut().resource_mut::<ButtonInput<KeyCode>>();
                keys.press(shift);
            }
            view.button(Action::Select, true);
            view.frame();
            // It need not be held until the button is up.
            let mut keys = view.app.world_mut().resource_mut::<ButtonInput<KeyCode>>();
            keys.release(shift);
            view.button(Action::Select, false);
            assert_eq!(view.frame().double_clicked(), None, "Shift with {special}");
        }

        let (mut view, _) = over_picture();
        for nth in 0..2 {
            view.button(Action::Select, true);
            view.frame();
            if nth == special {
                scroll(view.app.world_mut(), 1.0);
            }
            view.frame();
            view.button(Action::Select, false);
            assert_eq!(view.frame().double_clicked(), None, "wheel in {special}");
        }
    }
}

#[test]
fn a_press_that_carried_something_is_no_click() {
    let (mut view, picture) = over_picture();
    let quiet = |view: &mut View| {
        view.button(Action::Select, true);
        view.frame();
        view.button(Action::Select, false);
        let pointer = view.frame();
        (pointer.clicked(), pointer.double_clicked().cloned())
    };
    // With the view turned while it is held, as by the other button.
    assert_eq!(quiet(&mut view), (true, None));
    view.button(Action::Select, true);
    view.frame();
    view.turn(0.05);
    view.frame();
    view.turn(-0.05);
    view.frame();
    view.button(Action::Select, false);
    let pointer = view.frame();
    assert!(pointer.ended() && !pointer.clicked());
    assert_eq!(pointer.double_clicked(), None);

    // The wheel, turned between two clicks, ends the first.
    for _ in 0..60 {
        view.frame();
    }
    assert_eq!(quiet(&mut view), (true, None));
    scroll(view.app.world_mut(), 1.0);
    view.frame();
    assert_eq!(quiet(&mut view), (true, None));
    assert_eq!(quiet(&mut view), (true, Some(picture)));
}

#[test]
fn a_right_click_ends_the_click_before_it() {
    let (mut view, picture) = over_picture();
    click(&mut view, 1, 0.0);
    assert!(view.right_click().is_some());
    assert_eq!(click(&mut view, 1, 0.0), None);
    assert_eq!(click(&mut view, 1, 0.0), Some(picture));
}

#[test]
fn a_double_click_is_twice_on_the_same_part_of_a_thing() {
    let mut view = View::over(&[]);
    let (card, _) = view.place(Kind::Card, FAR);
    let on_body = view.cursor;
    let half = Vec2::splat(BILLBOARD_WORLD_SIZE * 0.5);
    let button = crate::discover_world::card_return_button_center(half, BILLBOARD_WORLD_SIZE);
    // The card is square to the view, and its middle under the pointer.
    let pixels = View::SIZE.y as f32 * 0.5 / (std::f32::consts::FRAC_PI_8.tan() * FAR);
    let on_button = on_body + button * Vec2::new(pixels, -pixels);
    view.point_at(on_button);
    let region = |view: &mut View| spot(view.frame().owner()).map(|(_, region)| region);
    assert_eq!(region(&mut view), Some(Region::Control));
    click(&mut view, 1, 0.0);
    view.point_at(on_body);
    assert_eq!(region(&mut view), Some(Region::Handle));
    assert_eq!(click(&mut view, 1, 0.0), None);
    assert_eq!(click(&mut view, 1, 0.0), Some(card));
}

#[test]
fn clicks_that_come_within_one_slow_frame_are_a_double_click_all_the_same() {
    /// What `input` double-clicks when one frame gets all of it, for each
    /// frame that tells a part of it.
    fn told(input: impl FnOnce(&mut Live)) -> Vec<bool> {
        let (view, picture) = over_picture();
        let mut live = Live::of(view);
        input(&mut live);
        let mut told = Vec::new();
        live.frames(|view| {
            let pointer = view.app.world().resource::<ScenePointer>();
            let double_clicked = pointer.double_clicked();
            assert!(double_clicked.is_none_or(|target| *target == picture));
            told.push(double_clicked.is_some());
        });
        told
    }
    fn click(live: &mut Live) {
        let select = live.input(Action::Select);
        live.turn(select, true);
        live.turn(select, false);
    }

    let two = |live: &mut Live| {
        click(live);
        click(live);
    };
    assert_eq!(told(two), [false, false, false, true]);

    // Two of another button are not two of this one.
    let other = |live: &mut Live| {
        let look = live.input(Action::Look);
        for down in [true, false, true, false] {
            live.turn(look, down);
        }
        click(live);
    };
    assert!(!told(other).contains(&true));

    let drag_first = |live: &mut Live| {
        let select = live.input(Action::Select);
        live.turn(select, true);
        live.move_to(View::SIZE.as_vec2() * 0.5 + Vec2::X * 15.0);
        live.turn(select, false);
        click(live);
    };
    assert!(!told(drag_first).contains(&true));

    let wheel_in_second = |live: &mut Live| {
        click(live);
        let select = live.input(Action::Select);
        live.turn(select, true);
        live.scroll(1.0);
        live.turn(select, false);
    };
    assert!(!told(wheel_in_second).contains(&true));
}

#[test]
fn a_held_press_and_waiting_input_are_drawn_at_full_speed() {
    #[derive(Resource, Default)]
    struct Wanted(bool);

    let (mut view, _) = over_picture();
    view.app
        .init_resource::<Wanted>()
        .add_observer(|_: On<Draw>, mut wanted: ResMut<Wanted>| wanted.0 = true);
    let mut live = Live::of(view);
    let select = live.input(Action::Select);
    let frame = |live: &mut Live| {
        live.view.frame();
        let mut wanted = live.view.app.world_mut().resource_mut::<Wanted>();
        std::mem::take(&mut wanted.0)
    };
    assert!(!frame(&mut live), "nothing goes on");
    live.turn(select, true);
    assert!(frame(&mut live) && frame(&mut live), "it is held");
    live.turn(select, false);
    let look = live.input(Action::Look);
    live.turn(look, true);
    assert!(frame(&mut live), "one more waits");
    frame(&mut live);
    assert!(!frame(&mut live), "nothing goes on");
}
