//! The right button over the live scene: dragged, it looks around, anywhere;
//! released before that, it is a [`WorldRightClick`].

use bevy::input::mouse::MouseMotion;
use bevy::prelude::*;
use bevy::window::{CursorGrabMode, CursorOptions, PrimaryWindow};
use spatial_viewer_ui::{
    Action, ControlInput, Input, PauseMenuState, UiInputCapture, WorldRightClick,
};

use super::{Press, ScenePointer};

/// Raw mouse motion (device pixels) a held right button must accumulate
/// before it counts as a look-drag; below this it is a plain right click and
/// the cursor is left alone.
const RIGHT_DRAG_MOTION_THRESHOLD: f32 = 4.0;

/// Tracks a potential right-button look-drag so the cursor is hidden and
/// pinned only once real drag motion happens: a plain right click never
/// touches the cursor.
#[derive(Resource)]
pub(crate) struct RightDragCursorState {
    /// What is held down to look around, over the live scene; `None` while
    /// nothing is, or a fullscreen modal (`menu_open`) is open.
    held: Option<Input>,
    /// Whose the mouse's motion is will only show: the view's when this
    /// becomes a look-drag, or else the pointer's. Until then it is held back.
    is_undecided: bool,
    held_back: Vec2,
    held_back_length: f32,
    /// As much of that as came while something in the scene was pressed.
    held_back_travel: f32,
    /// This frame's motion that turns the view.
    look_delta: Vec2,
    /// How far the mouse moved the pointer this frame, and where to.
    pointer_travel: f32,
    pointer_motion: Vec2,
    /// The pointer's place and motion are the view's this frame.
    has_pointer: bool,
    /// Where the cursor was when the last look-drag took it.
    began_at: Option<Vec2>,
    /// The threshold was crossed: the cursor is hidden and pinned to the
    /// center of the view, under the look crosshair, until release.
    dragging: bool,
    /// Cursor position queued to be applied one frame after `CursorGrabMode::None`
    /// on Windows, where Bevy applies `Window::set_cursor_position` before
    /// `CursorOptions::grab_mode` in the same frame and winit's Win32 lock still
    /// confines the physical pointer to one pixel until unlock completes.
    pending_cursor_restore: Option<Vec2>,
    /// Defer cursor restoration until the frame after unlock (true on Windows,
    /// false on Wayland/Linux/macOS where locked-cursor position hints must be
    /// submitted on the unlock frame).
    defer_cursor_restore: bool,
}

impl Default for RightDragCursorState {
    fn default() -> Self {
        Self {
            held: None,
            is_undecided: false,
            held_back: Vec2::ZERO,
            held_back_length: 0.0,
            held_back_travel: 0.0,
            look_delta: Vec2::ZERO,
            pointer_travel: 0.0,
            pointer_motion: Vec2::ZERO,
            has_pointer: false,
            began_at: None,
            dragging: false,
            pending_cursor_restore: None,
            defer_cursor_restore: cfg!(target_os = "windows"),
        }
    }
}

impl RightDragCursorState {
    /// The view is being dragged around: the pointer holds still at the
    /// center of the view while the scene sweeps under it.
    pub(crate) fn look_dragging(&self) -> bool {
        self.dragging
    }

    /// The button that looks around is down over the live scene, whether it
    /// has turned the view yet or not.
    pub(crate) fn is_held(&self) -> bool {
        self.held.is_some()
    }

    /// The pointer's place and motion are the view's this frame: it is being
    /// dragged around, up to and including the frame that puts the cursor
    /// back.
    pub(crate) fn has_pointer(&self) -> bool {
        self.has_pointer
    }

    /// Where the cursor was when the last look-drag took it.
    pub(super) fn began_at(&self) -> Option<Vec2> {
        self.began_at
    }

    /// The mouse's motion is held back, so nothing held follows it.
    pub(super) fn is_undecided(&self) -> bool {
        self.is_undecided
    }

    /// Classified camera-look motion delta for this frame.
    pub(crate) fn look_delta(&self) -> Vec2 {
        self.look_delta
    }

    /// How far the mouse moved the pointer this frame.
    pub(super) fn pointer_travel(&self) -> f32 {
        self.pointer_travel
    }

    /// Where the mouse moved the pointer this frame.
    pub(super) fn pointer_motion(&self) -> Vec2 {
        self.pointer_motion
    }

    #[cfg(test)]
    pub(crate) fn set_defer_cursor_restore_for_test(&mut self, defer: bool) {
        self.defer_cursor_restore = defer;
    }
}

/// Hides the cursor and pins it to the center of the view while the right
/// button is dragged anywhere over the live scene (including over HUD panels,
/// live windows, open context menus, or the 3D Discover gallery), so hover
/// effects follow the look crosshair, and shows it there again on release. A
/// plain right click (no motion beyond `RIGHT_DRAG_MOTION_THRESHOLD`) leaves
/// the cursor untouched and emits [`WorldRightClick`], so surfaces open menus
/// without capturing the look. Only fullscreen modal overlays (`menu_open`)
/// suspend right-drag camera look.
///
/// All of a frame's motion came before its press or release
/// ([`InputFrames`](spatial_viewer_ui::InputFrames)).
pub(crate) fn manage_right_drag_cursor(
    input: ControlInput,
    mut mouse_motion: MessageReader<MouseMotion>,
    ui_capture: Option<Res<UiInputCapture>>,
    pause_menu: Option<Res<PauseMenuState>>,
    pointer: Res<ScenePointer>,
    mut state: ResMut<RightDragCursorState>,
    mut right_clicks: MessageWriter<WorldRightClick>,
    mut windows: Query<(&mut Window, &mut CursorOptions), With<PrimaryWindow>>,
) {
    let state = &mut *state;
    let (length, delta) = mouse_motion
        .read()
        .fold((0.0_f32, Vec2::ZERO), |(length, sum), motion| {
            (length + motion.delta.length(), sum + motion.delta)
        });
    state.look_delta = Vec2::ZERO;
    state.is_undecided = false;
    state.has_pointer = state.dragging || state.pending_cursor_restore.is_some();
    (state.pointer_travel, state.pointer_motion) = if state.has_pointer {
        (0.0, Vec2::ZERO)
    } else {
        (length, delta)
    };
    let Ok((mut window, mut cursor_options)) = windows.single_mut() else {
        return;
    };
    let menu_open =
        spatial_viewer_ui::pause_menu_captures_input(pause_menu.as_deref(), ui_capture.as_deref());
    // In a menu that opened meanwhile, the cursor is the user's again.
    if let Some(restore_pos) = state.pending_cursor_restore.take().filter(|_| !menu_open) {
        window.set_cursor_position(Some(restore_pos));
    }
    let center = view_center(&window);

    let Some(held) = state.held else {
        state.held = input.pressed_by(Action::Look).filter(|_| !menu_open);
        state.held_back = Vec2::ZERO;
        state.held_back_length = 0.0;
        state.held_back_travel = 0.0;
        return;
    };
    if input.is_down(held) && !menu_open {
        if state.dragging {
            state.look_delta = delta;
            window.set_cursor_position(Some(center));
            return;
        }
        state.pointer_travel = 0.0;
        state.pointer_motion = Vec2::ZERO;
        state.held_back += delta;
        state.held_back_length += length;
        state.held_back_travel = if pointer.holds() {
            state.held_back_travel + length
        } else {
            0.0
        };
        state.is_undecided = state.held_back_length < RIGHT_DRAG_MOTION_THRESHOLD;
        if !state.is_undecided {
            state.dragging = true;
            state.has_pointer = true;
            state.look_delta = state.held_back;
            state.began_at = window.cursor_position();
            // Move to the center before flipping grab/visibility: bevy's
            // window sync applies a cursor-position change before grab
            // mode changes within the same frame, so `Locked` captures
            // this position rather than wherever the threshold crossed.
            window.set_cursor_position(Some(center));
            cursor_options.visible = false;
            // `Locked` holds the cursor where it is on every platform;
            // `Confined` with a hidden cursor happens to clip to the
            // window's center on Windows only.
            cursor_options.grab_mode = CursorGrabMode::Locked;
        }
        return;
    }

    state.held = None;
    if std::mem::take(&mut state.dragging) {
        cursor_options.visible = true;
        cursor_options.grab_mode = CursorGrabMode::None;
        // What is held stayed at its place in the view, so the cursor goes
        // back onto it.
        let restore_pos = pointer.press.as_ref().and_then(Press::returns_to);
        // The window may have shrunk, and what is held be out of it.
        let last = (window.size() - Vec2::ONE).max(Vec2::ZERO);
        let restore_pos = restore_pos.map(|place| place.clamp(Vec2::ZERO, last));
        if state.defer_cursor_restore {
            // On Windows, Bevy applies cursor position before grab mode in the
            // same frame, so an off-center drag anchor waits one frame until
            // native unlock finishes. Ordinary look releases (no item carried,
            // or anchor already at center) unlock at center naturally — do not
            // queue a next-frame center warp that would discard free pointer
            // movement after release.
            state.pending_cursor_restore =
                restore_pos.filter(|pos| pos.distance_squared(center) > 0.25);
        } else {
            window.set_cursor_position(Some(restore_pos.unwrap_or(center)));
        }
    } else if !menu_open {
        // A click, not a look.
        state.pointer_travel += state.held_back_travel;
        state.pointer_motion += state.held_back;
        right_clicks.write(WorldRightClick);
    }
}

/// The center of the window, in logical pixels.
pub(crate) fn view_center(window: &Window) -> Vec2 {
    Vec2::new(window.width(), window.height()) * 0.5
}
