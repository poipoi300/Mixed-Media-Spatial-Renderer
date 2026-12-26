//! The right button over the live scene: dragged, it looks around, anywhere;
//! released before that, it is a [`WorldRightClick`].

use bevy::input::mouse::MouseMotion;
use bevy::prelude::*;
use bevy::window::{CursorGrabMode, CursorOptions, PrimaryWindow};
use spatial_viewer_ui::{Action, ControlInput, PauseMenuState, UiInputCapture, WorldRightClick};

use crate::live_windows::LivePassthrough;
use crate::manual_spacing::SelectionState;

/// Raw mouse motion (device pixels) a held right button must accumulate
/// before it counts as a look-drag; below this it is a plain right click and
/// the cursor is left alone.
const RIGHT_DRAG_MOTION_THRESHOLD: f32 = 4.0;

/// Tracks a potential right-button look-drag so the cursor is hidden and
/// pinned only once real drag motion happens — a plain right click never
/// touches the cursor.
#[derive(Resource)]
pub(crate) struct RightDragCursorState {
    /// Cursor position (logical pixels) when the right button went down while
    /// the scene was live; `None` while the button is up or a fullscreen modal
    /// (`menu_open`) was open.
    anchor: Option<Vec2>,
    /// Raw motion magnitude accumulated since the press, before the drag threshold.
    accumulated_motion: f32,
    /// Raw motion vector buffered while below the drag threshold, flushed as
    /// soon as the gesture classifies as a look-drag so no motion is lost and
    /// sub-threshold plain clicks never nudge the camera.
    pending_delta: Vec2,
    /// Camera-look pointer delta classified for this frame (including a fast
    /// flick that crosses the threshold on the release frame, or final motion
    /// arriving on the release frame of an established look-drag).
    look_delta: Vec2,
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
            anchor: None,
            accumulated_motion: 0.0,
            pending_delta: Vec2::ZERO,
            look_delta: Vec2::ZERO,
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

    /// True while the cursor is pinned for look-drag or waiting one frame for
    /// a deferred post-unlock restore, so active selection drags stay anchored
    /// instead of reading the center-warped pointer.
    pub(crate) fn cursor_locked_or_restoring(&self) -> bool {
        self.dragging || self.pending_cursor_restore.is_some()
    }

    /// Classified camera-look motion delta for this frame.
    pub(crate) fn look_delta(&self) -> Vec2 {
        self.look_delta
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
/// plain right click (no motion beyond `RIGHT_DRAG_MOTION_THRESHOLD`, including
/// release-frame motion) leaves the cursor untouched and emits
/// [`WorldRightClick`]. Only fullscreen modal overlays (`menu_open`) suspend
/// right-drag camera look.
pub(crate) fn manage_right_drag_cursor(
    input: ControlInput,
    mut mouse_motion: MessageReader<MouseMotion>,
    ui_capture: Option<Res<UiInputCapture>>,
    pause_menu: Option<Res<PauseMenuState>>,
    selection: Option<Res<SelectionState>>,
    mut state: ResMut<RightDragCursorState>,
    mut right_clicks: MessageWriter<WorldRightClick>,
    passthrough: Option<Res<LivePassthrough>>,
    mut windows: Query<(&mut Window, &mut CursorOptions), With<PrimaryWindow>>,
) {
    state.look_delta = Vec2::ZERO;
    let Ok((mut window, mut cursor_options)) = windows.single_mut() else {
        return;
    };
    if let Some(restore_pos) = state.pending_cursor_restore.take() {
        window.set_cursor_position(Some(restore_pos));
    }
    let menu_open =
        spatial_viewer_ui::pause_menu_captures_input(pause_menu.as_deref(), ui_capture.as_deref());
    let center = view_center(&window);
    let (frame_motion, frame_delta) = mouse_motion
        .read()
        .fold((0.0_f32, Vec2::ZERO), |(len, sum), motion| {
            (len + motion.delta.length(), sum + motion.delta)
        });

    // Right-drag camera look is built-in everywhere while the scene is live —
    // over the world, HUD panels, open context menus, live windows, and the 3D
    // Discover gallery, even while left-clicking/holding on them. A click
    // without a drag emits `WorldRightClick` on release so surfaces open menus
    // without capturing look.
    if input.just_pressed(Action::Look) && !menu_open {
        state.anchor = selection
            .as_deref()
            .and_then(SelectionState::drag_cursor_anchor)
            .or_else(|| {
                super::host_cursor_position(&window, Some(&cursor_options), passthrough.as_deref())
            });
        state.accumulated_motion = 0.0;
        state.pending_delta = Vec2::ZERO;
    }

    let drag_active = state.anchor.is_some() && input.pressed(Action::Look) && !menu_open;
    if drag_active {
        if !state.dragging {
            state.accumulated_motion += frame_motion;
            state.pending_delta += frame_delta;
            if state.accumulated_motion >= RIGHT_DRAG_MOTION_THRESHOLD {
                state.dragging = true;
                state.look_delta = state.pending_delta;
                state.pending_delta = Vec2::ZERO;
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
        } else {
            state.look_delta = frame_delta;
            window.set_cursor_position(Some(center));
        }
        return;
    }

    if state.dragging {
        if !menu_open {
            state.look_delta = frame_delta;
        }
        cursor_options.visible = true;
        cursor_options.grab_mode = CursorGrabMode::None;
        // While carrying a selection drag, the carried item stayed at its
        // pre-look screen position, so restore the cursor right back onto the
        // grabbed handle instead of detaching it at center.
        let restore_pos = selection
            .as_deref()
            .and_then(SelectionState::drag_cursor_anchor);
        if state.defer_cursor_restore {
            // On Windows, Bevy applies cursor position before grab mode in the
            // same frame, so an off-center drag anchor waits one frame until
            // native unlock finishes. Ordinary look releases (no item carried,
            // or anchor already at center) unlock at center naturally — do not
            // queue a next-frame center warp that would discard free pointer
            // movement after release.
            if let Some(anchor) = restore_pos.filter(|pos| pos.distance_squared(center) > 0.25) {
                state.pending_cursor_restore = Some(anchor);
            }
        } else {
            window.set_cursor_position(Some(restore_pos.unwrap_or(center)));
        }
    } else if !menu_open && state.anchor.is_some() && input.just_released(Action::Look) {
        if state.accumulated_motion + frame_motion < RIGHT_DRAG_MOTION_THRESHOLD {
            // Released before the drag threshold (including any motion arriving
            // in the release frame): a click, not a look.
            right_clicks.write(WorldRightClick);
        } else {
            // Fast flick crossed the drag threshold on the release frame:
            // suppress `WorldRightClick` and apply the flick to camera look.
            state.look_delta = state.pending_delta + frame_delta;
        }
    }
    if state.anchor.is_some()
        || state.accumulated_motion != 0.0
        || state.pending_delta != Vec2::ZERO
        || state.dragging
    {
        state.anchor = None;
        state.accumulated_motion = 0.0;
        state.pending_delta = Vec2::ZERO;
        state.dragging = false;
    }
}

/// The center of the window, in logical pixels.
pub(crate) fn view_center(window: &Window) -> Vec2 {
    Vec2::new(window.width(), window.height()) * 0.5
}
