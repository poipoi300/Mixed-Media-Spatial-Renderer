//! Who each key press belongs to.
//!
//! It is decided once, when the key goes down ([`KeyOwner`]), and holds until
//! the key is let go: the repeats of an Enter that opened a text box are not
//! typed into it, and a letter held while a box or a menu closes does not fly
//! the camera. Which actions a press may be is part of that ([`Lane`]).
//! [`drive_menu_focus`](crate::focus::drive_menu_focus) decides, since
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

use super::keys::{text_use, TextUse};
use super::{
    Action, ActionContext, BindingEditor, ControlBindings, ControlInputState, Gesture, Input,
    MenuKey, Modifiers, PluginKeyboardFocus, TextModifierState, WindowKeyboardFocus,
};
use crate::ControlPanelState;

/// What has the keyboard, which decides the actions a key can be.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Lane {
    /// Nothing but the scene, and whatever stands in it.
    Scene,
    /// An open menu, which covers the scene.
    Menu,
    /// The text being typed.
    Text,
    /// A plugin's panel.
    Plugin,
    /// A window in the world.
    Window,
}

/// What may have the keyboard now.
#[derive(Clone, Copy, Debug)]
pub(super) struct Holders {
    pub window: bool,
    pub text: bool,
    pub plugin: bool,
    pub menu: bool,
}

impl Lane {
    pub(super) fn of(holders: Holders) -> Self {
        match holders {
            Holders { window: true, .. } => Self::Window,
            Holders { text: true, .. } => Self::Text,
            Holders { plugin: true, .. } => Self::Plugin,
            Holders { menu: true, .. } => Self::Menu,
            _ => Self::Scene,
        }
    }

    pub(super) fn allows(self, action: Action) -> bool {
        let context = action.context();
        match self {
            Self::Scene => context != ActionContext::TextEntry,
            Self::Menu => !matches!(context, ActionContext::TextEntry | ActionContext::World),
            Self::Text => context == ActionContext::TextEntry || action.reads_while_typing(),
            Self::Plugin => action.reads_while_plugin_has_keyboard(),
            Self::Window => action.reads_while_window_has_keyboard(),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum KeyOwner {
    /// The binding being captured.
    Capture,
    /// The menus' open option list, but not its filter.
    List,
    /// Whatever text is being typed.
    Text,
    /// The control the menus' focus is at, in this dialog if one is open.
    Focus(Option<Entity>),
    /// The shortcuts of what has the keyboard, read as actions.
    Shortcut(Lane),
    /// Nobody: the pointer is holding something, or what had it is gone.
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
    /// The modifiers held before the first of `typed`.
    typed_from: TextModifierState,
    /// Who has this frame's presses.
    frame_owner: Option<KeyOwner>,
    /// Pressed in this frame.
    pressed: HashSet<KeyCode>,
    modifiers: TextModifierState,
}

impl KeyRouter {
    /// Whether `action` may be read from `key`, going by where the key went
    /// down.
    pub(super) fn allows(&self, key: KeyCode, action: Action) -> bool {
        match self.owners.get(&key) {
            None => true,
            Some(KeyOwner::Shortcut(lane)) => action.qualifies() || lane.allows(action),
            Some(_) => false,
        }
    }

    /// Whether shortcuts may read `key`.
    pub(super) fn is_shortcut(&self, key: KeyCode) -> bool {
        matches!(self.owners.get(&key), None | Some(KeyOwner::Shortcut(_)))
    }

    /// The events for the text being typed, with every modifier's, and the
    /// modifiers held before them.
    pub(crate) fn typed(&self) -> (&[KeyboardInput], &TextModifierState) {
        (&self.typed, &self.typed_from)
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
    /// It is bound to a panel or the controls sheet, and would do nothing to
    /// text being typed.
    pub is_panel: bool,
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
    editor: Option<ResMut<'w, BindingEditor>>,
    control_panel: Option<Res<'w, ControlPanelState>>,
    window_focus: Option<Res<'w, WindowKeyboardFocus>>,
    plugin_focus: Option<Res<'w, PluginKeyboardFocus>>,
}

impl KeyQueue<'_, '_> {
    /// Takes in what the keyboard sent. Call [`Self::next`] until it has no
    /// more, then [`Self::finish`].
    pub(crate) fn begin(&mut self) {
        if let Some(editor) = self.editor.as_mut() {
            BindingEditor::begin_frame(editor);
        }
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
        router.typed_from.clone_from(&router.modifiers);
    }

    /// The next press nobody has yet, or the repeat of one the menus have.
    /// Hand it out with [`Self::give`]. Modifiers are everyone's, but as
    /// actions they are `lane`'s.
    pub(crate) fn next(&mut self, lane: Lane) -> Option<KeyStroke> {
        let modifiers_owner = if self.is_capturing() {
            KeyOwner::Capture
        } else {
            KeyOwner::Shortcut(lane)
        };
        loop {
            let event = self.router.waiting.front()?;
            let key = event.key_code;
            let owner = self.router.owners.get(&key).copied();
            let is_pressed = event.state.is_pressed();
            let event = event.clone();
            if TextModifierState::default().observe_key_event(&event) {
                // Actions are read with the modifiers of the frame's end.
                if matches!(self.router.frame_owner, Some(KeyOwner::Shortcut(_))) {
                    return None;
                }
                self.router.modifiers.observe_key_event(&event);
                self.router.typed.push(event);
                self.take(is_pressed, modifiers_owner);
                continue;
            }
            if !is_pressed {
                self.take(false, KeyOwner::Nobody);
                continue;
            }
            if !event.repeat {
                return Some(self.describe(&event, None));
            }
            match owner {
                Some(KeyOwner::List | KeyOwner::Focus(_)) => {
                    return Some(self.describe(&event, owner));
                }
                Some(KeyOwner::Text) => {
                    self.router.typed.push(event);
                    self.router.waiting.pop_front();
                }
                Some(KeyOwner::Capture | KeyOwner::Shortcut(_) | KeyOwner::Nobody) => {
                    self.router.waiting.pop_front();
                }
                // It went down while another application had the keyboard.
                None => self.take(true, KeyOwner::Nobody),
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
        let is_text_action = bindings
            .text_action_for_key(key, held, is_doubled)
            .is_some();
        let is_command = modifiers.blocks_character_input(None);
        let leaves_text_alone = !is_text_action
            && match text_use(key) {
                TextUse::None => true,
                TextUse::Edits => false,
                TextUse::Types => is_command,
            };
        let is_controls = is_bound(Action::ShowControls);
        KeyStroke {
            menu_key: MenuKey::of(key, held == Modifiers::SHIFT).filter(|_| is_plain),
            is_repeat: event.repeat,
            owner,
            is_typing: writes && !is_command || is_text_action,
            is_pause: is_bound(Action::PauseMenu),
            is_controls,
            is_panel: leaves_text_alone
                && (is_controls || Action::PANEL_KEYS.into_iter().any(is_bound)),
            acts: Action::ALL.iter().any(|&action| {
                action.default_binding().gesture == Gesture::Press && is_bound(action)
            }),
            ends_text: matches!(event.logical_key, Key::Enter | Key::Tab),
        }
    }

    /// Hands `stroke` to `owner`, who keeps it until it is let go. A repeat
    /// stays with who had it, or is nobody's from now on. False when
    /// this frame's presses are another owner's: it then waits its turn, and
    /// nothing more is to be taken.
    pub(crate) fn give(&mut self, stroke: KeyStroke, owner: KeyOwner) -> bool {
        let router = &mut *self.router;
        if stroke.owner.is_some() {
            let repeat = router.waiting.pop_front();
            if let Some(event) = repeat.filter(|_| stroke.owner != Some(owner)) {
                router.owners.insert(event.key_code, KeyOwner::Nobody);
            }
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
            KeyOwner::Shortcut(_) => stroke.acts,
            KeyOwner::Capture => true,
            KeyOwner::List | KeyOwner::Focus(_) | KeyOwner::Nobody => false,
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

    /// What has the keyboard, which a window in the world or a plugin's panel
    /// reads for itself.
    pub(crate) fn lane(&self, is_typing: bool, is_menu_open: bool) -> Lane {
        Lane::of(Holders {
            window: (self.window_focus.as_deref()).is_some_and(|focus| focus.holder.is_some()),
            text: is_typing,
            plugin: (self.plugin_focus.as_deref()).is_some_and(|focus| focus.holder.is_some()),
            menu: is_menu_open,
        })
    }
}
