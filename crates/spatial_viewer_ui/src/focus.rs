//! Using the menus from the keyboard: Tab and Shift+Tab go through the
//! controls, the arrows go to the nearest one, Enter and Space press it, and
//! the left and right arrows move a slider.
//!
//! There is one focus for every menu. A list, a page or a dialog takes part by
//! carrying a [`FocusRegion`]: whatever control it holds can then be reached,
//! in the order it was spawned, and nothing here knows which page it is. A
//! dialog keeps the focus until it closes, and it then returns to the control
//! that opened the dialog, as it does when a page closes over another.
//!
//! A press from the keyboard is written as the [`Interaction`] a click makes,
//! so a page handles both in one place. The ring shows only after a key moved
//! the focus, and hides on the next click.
//!
//! None of this runs while flying: the keys belong to the scene until a menu
//! that pauses it is open. Whatever is being typed into, and a binding being
//! captured, keep their keys.

use bevy::ecs::system::SystemParam;
use bevy::prelude::*;
use bevy::ui::UiGlobalTransform;

use crate::choice_control::{drawn_rect, logical_rect, ComboRow, ComboScrim, ComboSource};
use crate::hud_style::{DotMatrix, HudKey, HudToggle, MatrixFill};
use crate::input_bindings::{MenuKey, MenuKeys};
use crate::menu_style::{ActiveMenuSlider, FocusRing, MenuSlider, SliderDisplay};
use crate::{DiscoverInWorld, MenuCombobox, PauseMenuState, TextEntry, ViewerUiPanel};

/// How far an arrow moves a slider, and with Shift.
const SLIDER_STEP: f32 = 0.05;
const SLIDER_FINE_STEP: f32 = 0.01;
/// Room left around a control scrolled into view, for its ring.
const REVEAL_MARGIN: f32 = 8.0;

/// A part of a menu whose controls the keyboard reaches: a list of pages, a
/// page, or a dialog. Goes on the node that holds them.
#[derive(Component, Clone, Copy, Debug, PartialEq, Eq)]
pub struct FocusRegion {
    /// Where the region comes among those shown together, lowest first.
    order: i32,
    /// Holds the focus while it shows.
    modal: bool,
    keeps_arrows: bool,
}

impl FocusRegion {
    /// A list of pages, gone through before the page beside it.
    pub const fn list() -> Self {
        Self {
            order: 0,
            modal: false,
            keeps_arrows: false,
        }
    }

    pub const fn page() -> Self {
        Self {
            order: 10,
            ..Self::list()
        }
    }

    /// A question or a layer over a page: nothing outside it can be reached
    /// while it shows.
    pub const fn dialog() -> Self {
        Self {
            order: 20,
            modal: true,
            ..Self::list()
        }
    }

    /// The region has uses of its own for the arrows, Enter and Space, which
    /// it keeps until Tab is pressed.
    pub const fn keeping_arrows(mut self) -> Self {
        self.keeps_arrows = true;
        self
    }
}

/// A control that reads the arrows, Enter and Space itself while it has the
/// focus, such as a grid of pictures. Tab enters and leaves it, and does not
/// stop at what it holds.
#[derive(Component, Clone, Copy, Debug, Default)]
pub struct OwnKeys;

/// A control and where it was reached.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Spot {
    region: Entity,
    control: Entity,
    /// Its place among the region's controls when it got the focus, to land
    /// close by when it goes away.
    index: usize,
}

/// A press from the keyboard. It is made the frame after its key, so the key
/// that opens a text box is not typed into it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Press {
    Asked(Entity),
    Held(Entity),
}

/// A slider moved by keys. Its page may round the value it is given, so the
/// place asked for is kept: enough presses always reach the next value.
#[derive(Clone, Copy, Debug, PartialEq)]
struct SliderMove {
    slider: Entity,
    /// What it showed when it was last moved.
    shown: f32,
    asked: f32,
}

/// Which control of the menus has the keyboard.
#[derive(Resource, Clone, Debug, Default, PartialEq)]
pub struct MenuFocus {
    at: Option<Spot>,
    /// The ring shows: the keyboard was used last.
    is_shown: bool,
    /// The focus was placed when a page opened, and no key moved it yet.
    is_unvisited: bool,
    /// The focused control reads its keys itself.
    is_own_keys: bool,
    /// The row an open option list is at.
    option_row: Option<Entity>,
    /// What the open pages and dialogs were opened from.
    trail: Vec<Spot>,
    press: Option<Press>,
    slider: Option<SliderMove>,
}

impl MenuFocus {
    /// Whether `entity` is drawn with the ring.
    pub(crate) fn shows(&self, entity: Entity) -> bool {
        self.is_shown && self.option_row.or(self.at.map(|spot| spot.control)) == Some(entity)
    }

    /// Whether the arrows, Enter and Space go to the focused control rather
    /// than to the page's own shortcuts.
    pub(crate) fn takes_keys(&self) -> bool {
        self.is_shown && !self.is_own_keys
    }

    /// Hides the ring, which hands a page's own keys back to it. False when
    /// it did not show.
    pub fn leave(&mut self) -> bool {
        std::mem::take(&mut self.is_shown)
    }

    fn go(&mut self, spot: Spot) {
        self.at = Some(spot);
        self.is_shown = true;
        self.is_unvisited = false;
    }
}

type ControlItem = (
    Option<&'static HudKey>,
    Option<&'static HudToggle>,
    Option<&'static MenuSlider>,
    Has<OwnKeys>,
    &'static ComputedNode,
    &'static UiGlobalTransform,
    &'static InheritedVisibility,
);

type ControlFilter = (Or<(With<Button>, With<OwnKeys>)>, Without<ComboScrim>);

/// The regions on screen and the controls in them.
#[derive(SystemParam)]
pub(crate) struct MenuTree<'w, 's> {
    regions: Query<
        'w,
        's,
        (
            Entity,
            &'static FocusRegion,
            &'static ComputedNode,
            &'static InheritedVisibility,
        ),
    >,
    controls: Query<'w, 's, ControlItem, ControlFilter>,
    nodes: Query<'w, 's, &'static Node>,
    panels: Query<'w, 's, &'static ViewerUiPanel>,
    children: Query<'w, 's, &'static Children>,
    parents: Query<'w, 's, &'static ChildOf>,
    in_world: Option<Res<'w, DiscoverInWorld>>,
}

impl MenuTree<'_, '_> {
    /// The regions the keyboard can go to now, in order: the topmost dialog
    /// alone while one shows.
    fn regions(&self) -> Vec<(Entity, FocusRegion)> {
        let mut shown: Vec<_> = self
            .regions
            .iter()
            .filter(|(entity, _, node, visibility)| {
                node.size().min_element() > 0.0 && visibility.get() && !self.is_in_world(*entity)
            })
            .map(|(entity, region, node, _)| ((region.order, node.stack_index()), entity, *region))
            .collect();
        shown.sort_by_key(|(place, ..)| *place);
        if let Some(dialog) = shown.iter().rposition(|(.., region)| region.modal) {
            shown = vec![shown[dialog]];
        }
        shown
            .into_iter()
            .map(|(_, entity, region)| (entity, region))
            .collect()
    }

    /// Whether `entity` is drawn on Discover's gallery in the scene, which is
    /// flown past rather than opened as a menu.
    fn is_in_world(&self, entity: Entity) -> bool {
        self.in_world.as_deref().is_some_and(|world| world.enabled)
            && std::iter::once(entity)
                .chain(self.parents.iter_ancestors(entity))
                .any(|node| matches!(self.panels.get(node), Ok(ViewerUiPanel::Discover)))
    }

    fn region_of(&self, control: Entity) -> Option<Entity> {
        self.parents
            .iter_ancestors(control)
            .find(|&node| self.regions.contains(node))
    }

    /// Whether `control` can be reached: on screen and not switched off.
    fn is_usable(&self, control: Entity) -> bool {
        self.controls
            .get(control)
            .is_ok_and(|(key, toggle, slider, _, node, _, visibility)| {
                let is_disabled = key.is_some_and(|key| key.disabled)
                    || toggle.is_some_and(|toggle| toggle.disabled)
                    || slider.is_some_and(|slider| slider.disabled);
                !is_disabled && node.size().min_element() > 0.0 && visibility.get()
            })
    }

    fn has_own_keys(&self, control: Entity) -> bool {
        self.controls
            .get(control)
            .is_ok_and(|(_, _, _, own_keys, ..)| own_keys)
    }

    fn is_slider(&self, control: Entity) -> bool {
        self.controls
            .get(control)
            .is_ok_and(|(_, _, slider, ..)| slider.is_some())
    }

    fn rect(&self, control: Entity) -> Option<Rect> {
        self.controls
            .get(control)
            .ok()
            .map(|(.., node, transform, _)| drawn_rect(node, transform))
    }

    /// The controls of `region`, in the order they are spawned in. What a
    /// region inside it holds is that region's.
    fn controls_of(&self, region: Entity) -> Vec<Spot> {
        let mut found = Vec::new();
        let mut pending = vec![region];
        while let Some(node) = pending.pop() {
            let is_hidden = self
                .nodes
                .get(node)
                .is_ok_and(|node| node.display == Display::None);
            if is_hidden || (node != region && self.regions.contains(node)) {
                continue;
            }
            if self.is_usable(node) {
                found.push(Spot {
                    region,
                    control: node,
                    index: found.len(),
                });
            }
            if self.has_own_keys(node) {
                continue;
            }
            if let Ok(children) = self.children.get(node) {
                pending.extend(children.iter().rev());
            }
        }
        found
    }

    fn spot(&self, control: Entity) -> Option<Spot> {
        self.controls_of(self.region_of(control)?)
            .into_iter()
            .find(|spot| spot.control == control)
    }

    /// The control an arrow leads to from `from`. Up and down stay in its
    /// region, and so do left and right along its row; past the row's end they
    /// lead to the region beside it.
    fn beside(&self, from: Spot, key: MenuKey, regions: &[(Entity, FocusRegion)]) -> Option<Spot> {
        let start = self.rect(from.control)?;
        let is_sideways = matches!(key, MenuKey::Left { .. } | MenuKey::Right { .. });
        let mut nearest: Option<(f32, Spot)> = None;
        for &(region, _) in regions {
            if region != from.region && !is_sideways {
                continue;
            }
            for spot in self.controls_of(region) {
                let Some(rect) = self.rect(spot.control) else {
                    continue;
                };
                let ahead = match key {
                    MenuKey::Up => start.min.y - rect.max.y,
                    MenuKey::Down => rect.min.y - start.max.y,
                    MenuKey::Left { .. } => start.min.x - rect.max.x,
                    _ => rect.min.x - start.max.x,
                };
                let (aside, offset) = if is_sideways {
                    let gap = (rect.min.y - start.max.y).max(start.min.y - rect.max.y);
                    (gap, (rect.center().y - start.center().y).abs())
                } else {
                    let gap = (rect.min.x - start.max.x).max(start.min.x - rect.max.x);
                    (gap, (rect.min.x - start.min.x).abs())
                };
                // Neighbors may touch or overlap by a border.
                let is_ahead = ahead >= -2.0;
                let is_in_row = region != from.region || aside < 0.0;
                if spot.control == from.control || !is_ahead || (is_sideways && !is_in_row) {
                    continue;
                }
                let distance = ahead.max(0.0) + 4.0 * aside.max(0.0) + 0.01 * offset;
                if nearest.is_none_or(|(best, _)| distance < best) {
                    nearest = Some((distance, spot));
                }
            }
        }
        nearest.map(|(_, spot)| spot)
    }
}

/// Keeps the focus on something that is there: beside a control that went
/// away, in a page or dialog that opened, and back where it was opened from
/// once it closes.
fn settle(focus: &mut MenuFocus, tree: &MenuTree, regions: &[(Entity, FocusRegion)]) {
    let is_reachable = |region: Entity| regions.iter().any(|(entity, _)| *entity == region);
    let Some(&(top, _)) = regions.last() else {
        return;
    };
    match focus.at {
        Some(spot) if is_reachable(spot.region) => {
            if tree.is_usable(spot.control) {
                return;
            }
            let controls = tree.controls_of(spot.region);
            let index = spot.index.min(controls.len().saturating_sub(1));
            focus.at = controls.get(index).copied();
        }
        None if !focus.is_shown => {}
        left => {
            let opened_from = focus
                .trail
                .iter()
                .position(|spot| is_reachable(spot.region));
            focus.at = if let Some(index) = opened_from {
                let spot = focus.trail[index];
                focus.trail.truncate(index);
                tree.spot(spot.control)
                    .or_else(|| tree.controls_of(spot.region).first().copied())
            } else {
                focus.trail.extend(left);
                tree.controls_of(top).first().copied()
            };
            focus.is_unvisited = true;
        }
    }
}

type ScrollAreas<'w, 's> = Query<
    'w,
    's,
    (
        &'static mut ScrollPosition,
        &'static Node,
        &'static ComputedNode,
        &'static UiGlobalTransform,
    ),
>;

/// Scrolls the areas around `control` until it shows.
fn reveal(control: Entity, tree: &MenuTree, areas: &mut ScrollAreas) {
    let Ok((.., node, transform, _)) = tree.controls.get(control) else {
        return;
    };
    let mut rect = logical_rect(node, transform);
    for ancestor in tree.parents.iter_ancestors(control) {
        let Ok((mut scroll, style, node, transform)) = areas.get_mut(ancestor) else {
            continue;
        };
        if style.overflow.y != OverflowAxis::Scroll {
            continue;
        }
        let view = logical_rect(node, transform);
        let past_end = rect.max.y + REVEAL_MARGIN - view.max.y;
        let before_start = rect.min.y - REVEAL_MARGIN - view.min.y;
        // The start wins for a control taller than the view.
        let wanted = if before_start < 0.0 {
            before_start
        } else {
            past_end.max(0.0).min(before_start)
        };
        let farthest =
            (node.content_size().y - node.size().y).max(0.0) * node.inverse_scale_factor();
        let offset = (scroll.y + wanted).clamp(0.0, farthest);
        let moved = offset - scroll.y;
        if moved != 0.0 {
            scroll.y = offset;
            rect.min.y -= moved;
            rect.max.y -= moved;
        }
    }
}

/// Moves the focus, presses the focused control and moves sliders, from this
/// frame's keys. Runs once the pointer has been over the controls, and before
/// anything reads what was pressed.
#[allow(clippy::too_many_arguments)]
pub(crate) fn drive_menu_focus(
    mut commands: Commands,
    mut keys: MenuKeys,
    mouse: Option<Res<ButtonInput<MouseButton>>>,
    pause_menu: Option<Res<PauseMenuState>>,
    mut combo: Option<ResMut<MenuCombobox>>,
    mut text_entry: Option<ResMut<TextEntry>>,
    mut current: ResMut<MenuFocus>,
    mut active_slider: ResMut<ActiveMenuSlider>,
    tree: MenuTree,
    sliders: Query<(&DotMatrix, &ChildOf), With<SliderDisplay>>,
    option_rows: Query<(Entity, &ComboRow), With<Button>>,
    mut interactions: Query<&mut Interaction>,
    mut areas: ScrollAreas,
) {
    let pressed_keys = keys.read();
    let mut focus = current.clone();
    focus.press = match focus.press {
        Some(Press::Asked(control)) if tree.is_usable(control) => {
            if let Ok(mut interaction) = interactions.get_mut(control) {
                *interaction = Interaction::Pressed;
            }
            Some(Press::Held(control))
        }
        // Let go on the control, as a click is. The pointer is elsewhere, so
        // the next frame's hover check clears it.
        Some(Press::Held(control)) => {
            if let Ok(mut interaction) = interactions.get_mut(control) {
                interaction.set_if_neq(Interaction::Hovered);
            }
            None
        }
        _ => None,
    };
    let is_menu_open = pause_menu.as_deref().is_some_and(|menu| {
        menu.paused || crate::discover_modal_open(menu, tree.in_world.as_deref())
    });
    if !is_menu_open {
        focus = MenuFocus {
            press: focus.press,
            ..default()
        };
        current.set_if_neq(focus);
        return;
    }

    let regions = tree.regions();
    settle(&mut focus, &tree, &regions);

    let is_held = mouse
        .as_deref()
        .is_some_and(|mouse| mouse.pressed(MouseButton::Left));
    if mouse.is_some_and(|mouse| mouse.just_pressed(MouseButton::Left)) {
        focus.is_shown = false;
        let clicked = regions
            .iter()
            .flat_map(|(region, _)| tree.controls_of(*region))
            // The innermost of controls inside each other comes last.
            .rfind(|spot| interactions.get(spot.control) == Ok(&Interaction::Pressed));
        if let Some(spot) = clicked {
            focus.at = Some(spot);
            focus.is_unvisited = false;
        }
    }

    for key in pressed_keys {
        let open_list = combo.as_mut().filter(|combo| combo.is_open());
        if let Some(combo) = open_list {
            match key {
                MenuKey::Up | MenuKey::Down => {
                    combo.step_highlight(if key == MenuKey::Up { -1 } else { 1 });
                    focus.is_shown = true;
                    continue;
                }
                MenuKey::Enter => {
                    focus.press = option_row(combo, &option_rows).map(Press::Asked);
                    continue;
                }
                MenuKey::Next | MenuKey::Previous => combo.close(),
                // The rest edits the list's filter.
                _ => continue,
            }
        } else if keys.is_typing() {
            let is_leaving = matches!(key, MenuKey::Next | MenuKey::Previous)
                && text_entry
                    .as_deref_mut()
                    .is_some_and(TextEntry::leave_with_tab);
            if !is_leaving {
                continue;
            }
        }
        step(
            &mut focus,
            key,
            &tree,
            &regions,
            &sliders,
            (!is_held).then_some(&mut *active_slider),
        );
    }

    focus.option_row = combo
        .as_deref()
        .filter(|combo| combo.is_open())
        .and_then(|combo| option_row(combo, &option_rows));
    focus.is_own_keys = focus.at.is_some_and(|spot| tree.has_own_keys(spot.control));
    if focus.is_shown {
        for control in focus
            .at
            .map(|spot| spot.control)
            .into_iter()
            .chain(focus.option_row)
        {
            commands.entity(control).insert_if_new(FocusRing::default());
        }
        if let Some(spot) = focus.at.filter(|spot| !current.shows(spot.control)) {
            reveal(spot.control, &tree, &mut areas);
        }
    }
    current.set_if_neq(focus);
}

/// The drawn row an open option list is at.
fn option_row(
    combo: &MenuCombobox,
    rows: &Query<(Entity, &ComboRow), With<Button>>,
) -> Option<Entity> {
    let highlighted = combo.highlighted_row()?;
    rows.iter()
        .find(|(_, row)| row.source == ComboSource::Menu && row.row == highlighted)
        .map(|(entity, _)| entity)
}

/// What one key does while nothing else reads it.
fn step(
    focus: &mut MenuFocus,
    key: MenuKey,
    tree: &MenuTree,
    regions: &[(Entity, FocusRegion)],
    sliders: &Query<(&DotMatrix, &ChildOf), With<SliderDisplay>>,
    active_slider: Option<&mut ActiveMenuSlider>,
) {
    let is_tab = matches!(key, MenuKey::Next | MenuKey::Previous);
    let is_press = matches!(key, MenuKey::Enter | MenuKey::Space);
    let keeps_arrows = regions.iter().any(|(_, region)| region.keeps_arrows);
    if !is_tab {
        let is_own = focus.is_shown && focus.at.is_some_and(|spot| tree.has_own_keys(spot.control));
        if is_own || (!focus.is_shown && (is_press || keeps_arrows)) {
            return;
        }
    }
    let Some(at) = focus.at else {
        let first = regions
            .iter()
            .flat_map(|(region, _)| tree.controls_of(*region));
        let start = if key == MenuKey::Previous {
            first.last()
        } else {
            let mut first = first;
            first.next()
        };
        if let Some(spot) = start {
            focus.go(spot);
        }
        return;
    };
    if !focus.is_shown && focus.is_unvisited {
        focus.go(at);
        return;
    }
    if is_press {
        if !tree.is_slider(at.control) {
            focus.press = Some(Press::Asked(at.control));
        }
        return;
    }
    if tree.is_slider(at.control) && !is_tab && !matches!(key, MenuKey::Up | MenuKey::Down) {
        focus.go(at);
        let shown = sliders
            .iter()
            .find(|(_, parent)| parent.parent() == at.control)
            .and_then(|(display, _)| match display.fill {
                MatrixFill::Fraction { fraction, .. } => Some(fraction),
                MatrixFill::Levels(_) => None,
            });
        let (Some(shown), Some(active_slider)) = (shown, active_slider) else {
            return;
        };
        let from = focus
            .slider
            .filter(|last| last.slider == at.control && last.shown == shown)
            .map_or(shown, |last| last.asked);
        let size = |fine| if fine { SLIDER_FINE_STEP } else { SLIDER_STEP };
        let asked = match key {
            MenuKey::Left { fine } => from - size(fine),
            MenuKey::Right { fine } => from + size(fine),
            MenuKey::First => 0.0,
            _ => 1.0,
        }
        .clamp(0.0, 1.0);
        active_slider.set_from_keys(at.control, asked);
        focus.slider = Some(SliderMove {
            slider: at.control,
            shown,
            asked,
        });
        return;
    }
    let next = match key {
        MenuKey::First => tree.controls_of(at.region).first().copied(),
        MenuKey::Last => tree.controls_of(at.region).last().copied(),
        MenuKey::Next | MenuKey::Previous => {
            let all: Vec<Spot> = regions
                .iter()
                .flat_map(|(region, _)| tree.controls_of(*region))
                .collect();
            let place = all.iter().position(|spot| spot.control == at.control);
            place.map(|place| {
                let forward = if key == MenuKey::Next {
                    1
                } else {
                    all.len() - 1
                };
                all[(place + forward) % all.len()]
            })
        }
        _ => tree.beside(at, key, regions),
    };
    focus.go(next.unwrap_or(at));
}
