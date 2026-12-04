//! The keyboard is the system's own: a click into a window in the world
//! makes the application's window the real foreground window, which gets
//! every key from the system (typing, input methods, shortcuts). The viewer
//! marks that window as having the keyboard, and passthrough keeps the
//! release keys from it, which give the keyboard back to the viewer.

use bevy::prelude::*;
use desktop_windows::{Foreground, ScanCode};
use spatial_viewer_ui::{Action, ControlInput, Input};

use super::input::LivePassthrough;
use super::scan_codes::scan_code;
use super::LiveWindow;

#[derive(Resource, Default)]
pub(crate) struct LiveWindowKeyboard {
    /// The window that has the keyboard.
    pub(super) focused: Option<Entity>,
    /// The release keys passthrough was last given.
    release_keys: Vec<ScanCode>,
}

/// Marks the window that has the keyboard, and keeps passthrough's release
/// keys those the controls bind.
pub(super) fn follow_keyboard_focus(
    input: ControlInput,
    passthrough: Res<LivePassthrough>,
    mut keyboard: ResMut<LiveWindowKeyboard>,
    windows: Query<(Entity, &LiveWindow)>,
) {
    let Some(session) = passthrough.session() else {
        keyboard.focused = None;
        return;
    };
    let release_keys = release_keys(&input);
    if release_keys != keyboard.release_keys {
        session.set_release_keys(&release_keys);
        keyboard.release_keys = release_keys;
    }
    // While the user looks around, the keyboard is the viewer's: the keys
    // reach it through passthrough, whichever window has the system's.
    if passthrough.host_holds_input() {
        keyboard.focused = None;
        return;
    }
    keyboard.focused = match session.foreground() {
        Foreground::Window(foreground) => windows
            .iter()
            .find(|(_, window)| window.id == foreground)
            .map(|(entity, _)| entity),
        Foreground::Host | Foreground::None => None,
    };
}

/// The keys bound to taking the keyboard back. Each counts alone: what else
/// is held when it is pressed is the application's to know, not the
/// viewer's.
fn release_keys(input: &ControlInput) -> Vec<ScanCode> {
    let mut keys: Vec<ScanCode> = input
        .bindings()
        .chords(Action::ReleaseWindowKeyboard)
        .flat_map(|chord| match chord.input {
            Input::Key(key) => vec![key],
            Input::Modifier(modifier) => modifier.keys().to_vec(),
            Input::Mouse(_) | Input::Wheel => Vec::new(),
        })
        .filter_map(scan_code)
        .collect();
    keys.sort_by_key(|key| key.0);
    keys.dedup();
    keys
}
