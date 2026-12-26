//! Who each key press belongs to.
//!
//! It is decided once, when the key goes down ([`KeyOwner`]), and holds until
//! the key is let go: the repeats of an Enter that opened a text box are not
//! typed into it, and a letter held while a box closes does not fly the
//! camera. [`drive_menu_focus`](crate::focus::drive_menu_focus) decides, since
//! only it knows where the menus' focus is; the keys come from [`KeyQueue`].
//!
//! Keys are taken in the order they came. The keys of one frame all go to one
//! owner, and one that may hand the keyboard on (Enter, a shortcut) is its
//! frame's last: what follows waits for the next frame, when it is clear who
//! has the keyboard. Until then [`ButtonInput`] does not show it either.

use std::collections::{HashMap, HashSet, VecDeque};

use bevy::ecs::message::MessageCursor;
use bevy::ecs::system::SystemParam;
use bevy::input::keyboard::{Key, KeyboardFocusLost, KeyboardInput};
use bevy::prelude::*;

use super::{
    Action, BindingEditor, ControlBindings, ControlInputState, Gesture, Input, MenuKey, Modifiers,
    PluginKeyboardFocus, TextModifierState, WindowKeyboardFocus,
};
use crate::ControlPanelState;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum KeyOwner {
    /// The binding being captured.
    Capture,
    /// The menus' open option list, but not its filter.
    List,
    /// Whatever text is being typed.
    Text,
    /// The control the menus' focus is at.
    Focus,
    /// The shortcuts of a page or of the scene, read as actions.
    Shortcut,
    /// Nobody: the pointer is holding something.
    Nobody,
}

/// Who has each key that is down, and the keys still to be handed out.
#[derive(Resource, Default)]
pub struct KeyRouter {
    owners: HashMap<KeyCode, KeyOwner>,
    /// Let go in this frame, which still belongs to their owners.
    released: Vec<KeyCode>,
    waiting: VecDeque<KeyboardInput>,
    /// What this frame types, with every modifier.
    typed: Vec<KeyboardInput>,
    /// Who has this frame's presses.
    frame_owner: Option<KeyOwner>,
    /// Pressed in this frame.
    pressed: HashSet<KeyCode>,
    modifiers: TextModifierState,
}

impl KeyRouter {
    /// Whether shortcuts may read `key`.
    pub(super) fn is_shortcut(&self, key: KeyCode) -> bool {
        (self.owners.get(&key)).is_none_or(|owner| *owner == KeyOwner::Shortcut)
    }

    /// The events for the text being typed, with every modifier's.
    pub(crate) fn typed(&self) -> &[KeyboardInput] {
        &self.typed
    }
}

/// A key press to be handed out.
#[derive(Clone, Copy, Debug)]
pub(crate) struct KeyStroke {
    /// What it does in a menu, with no Ctrl or Alt held.
    pub menu_key: Option<MenuKey>,
    pub is_repeat: bool,
    /// Who had it when it went down, for a repeat.
    pub owner: Option<KeyOwner>,
    /// It writes or edits text wherever text is typed.
    pub is_typing: bool,
    /// It is bound to the pause menu, the way back out of everything.
    pub is_pause: bool,
    /// It is bound to the controls sheet, which opens from everywhere.
    pub is_controls: bool,
    /// It is a shortcut that acts once, and may open something.
    acts: bool,
    ends_text: bool,
}

/// The keyboard's events, taken one by one and handed to an owner.
#[derive(SystemParam)]
pub(crate) struct KeyQueue<'w, 's> {
    events: MessageReader<'w, 's, KeyboardInput>,
    focus_lost: Option<Res<'w, Messages<KeyboardFocusLost>>>,
    focus_lost_cursor: Local<'s, MessageCursor<KeyboardFocusLost>>,
    buttons: Option<ResMut<'w, ButtonInput<KeyCode>>>,
    router: ResMut<'w, KeyRouter>,
    bindings: Option<Res<'w, ControlBindings>>,
    input_state: Option<Res<'w, ControlInputState>>,
    time: Option<Res<'w, Time<Real>>>,
    editor: Option<Res<'w, BindingEditor>>,
    control_panel: Option<Res<'w, ControlPanelState>>,
    window_focus: Option<Res<'w, WindowKeyboardFocus>>,
    plugin_focus: Option<Res<'w, PluginKeyboardFocus>>,
}

impl KeyQueue<'_, '_> {
    /// Takes in what the keyboard sent. Call [`Self::next`] until it has no
    /// more, then [`Self::finish`].
    pub(crate) fn begin(&mut self) {
        let router = &mut *self.router;
        for key in router.released.drain(..) {
            router.owners.remove(&key);
        }
        router.typed.clear();
        router.pressed.clear();
        router.frame_owner = None;
        router.waiting.extend(self.events.read().cloned());
        let is_focus_lost = self
            .focus_lost
            .as_deref()
            .is_some_and(|messages| self.focus_lost_cursor.read(messages).count() > 0);
        if is_focus_lost {
            *router = KeyRouter::default();
        }
    }

    /// The next press nobody has yet, or the repeat of one the menus have.
    /// Hand it out with [`Self::give`].
    pub(crate) fn next(&mut self) -> Option<KeyStroke> {
        loop {
            let event = self.router.waiting.front()?;
            let key = event.key_code;
            let owner = self.router.owners.get(&key).copied();
            let is_pressed = event.state.is_pressed();
            let event = event.clone();
            if self.router.modifiers.observe_key_event(&event) {
                self.router.typed.push(event);
                self.take(is_pressed, KeyOwner::Shortcut);
                continue;
            }
            if !is_pressed {
                self.take(false, KeyOwner::Shortcut);
                continue;
            }
            match owner.filter(|_| event.repeat) {
                Some(KeyOwner::Text) => {
                    self.router.typed.push(event);
                    self.router.waiting.pop_front();
                }
                Some(KeyOwner::Capture | KeyOwner::Shortcut | KeyOwner::Nobody) => {
                    self.router.waiting.pop_front();
                }
                owner => return Some(self.describe(&event, owner)),
            }
        }
    }

    fn describe(&self, event: &KeyboardInput, owner: Option<KeyOwner>) -> KeyStroke {
        let defaults;
        let bindings = match self.bindings.as_deref() {
            Some(bindings) => bindings,
            None => {
                defaults = ControlBindings::default();
                &defaults
            }
        };
        let key = event.key_code;
        let modifiers = &self.router.modifiers;
        let held = modifiers.effective_modifiers(None);
        let now = self.time.as_deref().map_or(0.0, Time::elapsed_secs_f64);
        let is_doubled = !event.repeat
            && (self.input_state.as_deref())
                .is_some_and(|state| state.would_double(Input::Key(key), now));
        let is_bound = |action| bindings.is_pressed_by(action, key, held, is_doubled);
        let writes =
            matches!(event.logical_key, Key::Character(_) | Key::Space) || key == KeyCode::Space;
        let is_plain = held.is_empty() || held == Modifiers::SHIFT;
        KeyStroke {
            menu_key: MenuKey::of(key, held == Modifiers::SHIFT).filter(|_| is_plain),
            is_repeat: event.repeat,
            owner,
            is_typing: writes && !modifiers.blocks_character_input(None)
                || bindings
                    .text_action_for_key(key, held, is_doubled)
                    .is_some(),
            is_pause: is_bound(Action::PauseMenu),
            is_controls: is_bound(Action::ShowControls),
            acts: Action::ALL.iter().any(|&action| {
                action.default_binding().gesture == Gesture::Press && is_bound(action)
            }),
            ends_text: matches!(event.logical_key, Key::Enter | Key::Tab),
        }
    }

    /// Hands `stroke` to `owner`, who keeps it until it is let go. False when
    /// this frame's presses are another owner's: it then waits its turn, and
    /// nothing more is to be taken.
    pub(crate) fn give(&mut self, stroke: KeyStroke, owner: KeyOwner) -> bool {
        let router = &mut *self.router;
        if stroke.owner.is_some() {
            router.waiting.pop_front();
            return true;
        }
        if router.frame_owner.is_some_and(|had| had != owner) {
            return false;
        }
        router.frame_owner = Some(owner);
        if owner == KeyOwner::Text {
            router.typed.extend(router.waiting.front().cloned());
        }
        self.take(true, owner);
        true
    }

    /// Whether what comes after `stroke`, now `owner`'s, has to wait until it
    /// is known what it did.
    pub(crate) fn ends_frame(stroke: KeyStroke, owner: KeyOwner) -> bool {
        match owner {
            KeyOwner::Text => stroke.ends_text,
            KeyOwner::Shortcut => stroke.acts,
            KeyOwner::Capture => true,
            KeyOwner::List | KeyOwner::Focus | KeyOwner::Nobody => false,
        }
    }

    /// Removes the first event, now that it has been dealt with.
    fn take(&mut self, is_pressed: bool, owner: KeyOwner) {
        let router = &mut *self.router;
        let Some(event) = router.waiting.pop_front() else {
            return;
        };
        let key = event.key_code;
        if is_pressed {
            let was_let_go = router.released.contains(&key);
            router.released.retain(|released| *released != key);
            if router.owners.insert(key, owner).is_none() || was_let_go {
                router.pressed.insert(key);
            }
        } else {
            router.released.push(key);
        }
        // Already so, unless the event waited.
        if let Some(buttons) = self.buttons.as_deref_mut() {
            if is_pressed {
                buttons.press(key);
            } else {
                buttons.release(key);
            }
        }
    }

    /// Takes back from [`ButtonInput`] what is still waiting.
    pub(crate) fn finish(&mut self) {
        let Some(buttons) = self.buttons.as_deref_mut() else {
            return;
        };
        let router = &*self.router;
        for key in router.waiting.iter().map(|event| event.key_code) {
            buttons.reset(key);
            if router.owners.contains_key(&key) && !router.released.contains(&key) {
                buttons.press(key);
                if !router.pressed.contains(&key) {
                    buttons.clear_just_pressed(key);
                }
            }
        }
    }

    pub(crate) fn is_capturing(&self) -> bool {
        (self.editor.as_deref()).is_some_and(BindingEditor::holds_input)
    }

    /// The catalog panel is being typed into, or its list's filter is.
    pub(crate) fn is_panel_typing(&self) -> bool {
        (self.control_panel.as_deref()).is_some_and(ControlPanelState::input_focused)
    }

    /// A window in the world or a plugin's panel has the keyboard, and reads
    /// it for itself.
    pub(crate) fn is_elsewhere(&self) -> bool {
        (self.window_focus.as_deref()).is_some_and(|focus| focus.holder.is_some())
            || (self.plugin_focus.as_deref()).is_some_and(|focus| focus.holder.is_some())
    }
}
