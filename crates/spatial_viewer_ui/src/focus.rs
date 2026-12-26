//! Using the menus from the keyboard: Tab and Shift+Tab go through the
//! controls, the arrows go to the nearest one, Enter and Space press it, and
//! the left and right arrows move a slider.
//!
//! There is one focus for every menu. A list, a page or a dialog takes part by
//! carrying a [`FocusRegion`]: whatever control it holds can then be reached,
//! in the order it was spawned, and nothing here knows which page it is. A
//! dialog keeps the focus until it closes, and it then returns to the control
//! that opened the dialog, as it does when a page closes over another. It
//! opens at its [`SafeAnswer`], so a second Enter agrees to nothing.
//!
//! A press from the keyboard is written as the [`Interaction`] a click makes,
//! so a page handles both in one place. The ring shows only after a key moved
//! the focus, and hides on the next click.
//!
//! [`drive_menu_focus`] also decides who gets every other key: whatever is
//! being typed into, a binding being captured, or the shortcuts of the page or
//! the scene. While flying, the menus take none.

use bevy::ecs::system::SystemParam;
use bevy::prelude::*;
use bevy::ui::UiGlobalTransform;

use crate::choice_control::{drawn_rect, logical_rect, ComboRow, ComboScrim, ComboSource};
use crate::hud_style::{DotMatrix, HudKey, HudToggle, MatrixFill};
use crate::input_bindings::{KeyOwner, KeyQueue, KeyStroke, Lane, MenuKey, UiPointerInput};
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
    /// while it shows. The focus starts at the control marked [`SafeAnswer`],
    /// and shows there even when the pointer opened it: Enter presses it.
    /// Without one the ring stays hidden, and Enter presses nothing until
    /// another key brings it up.
    pub const fn dialog() -> Self {
        Self {
            order: 20,
            modal: true,
            ..Self::list()
        }
    }

    #[cfg(test)]
    pub(crate) const fn is_dialog(&self) -> bool {
        self.modal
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

/// Goes on an [`OwnKeys`] control that draws the ring on one of its parts, and
/// so gets none around itself.
#[derive(Component, Clone, Copy, Debug, Default)]
pub(crate) struct RingInside;

/// The answer to a [dialog](FocusRegion::dialog) that changes nothing, such as
/// Cancel or Back: the control its focus starts at.
#[derive(Component, Clone, Copy, Debug, Default)]
pub struct SafeAnswer;

/// A control that is switched off only for a moment. It keeps the focus and
/// can be reached, but takes no press.
#[derive(Component, Clone, Copy, Debug, Default)]
pub(crate) struct BrieflyOff;

/// A control and where it was reached.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Spot {
    region: Entity,
    control: Entity,
    /// Its place among the region's controls when it got the focus, to land
    /// close by when it goes away.
    index: usize,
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
    /// The control a key pressed in the last frame, still to be let go.
    pressed: Option<Entity>,
    slider: Option<SliderMove>,
}

impl MenuFocus {
    /// Whether `entity` is drawn with the ring.
    pub(crate) fn shows(&self, entity: Entity) -> bool {
        self.is_shown && self.option_row.or(self.at.map(|spot| spot.control)) == Some(entity)
    }

    /// Whether the focus is at `control`, which draws it itself.
    pub(crate) fn is_inside(&self, control: Entity) -> bool {
        self.is_shown && self.at.is_some_and(|spot| spot.control == control)
    }

    /// Whether the arrows, Enter and Space go to the focused control rather
    /// than to the page's own shortcuts.
    pub(crate) fn takes_keys(&self) -> bool {
        self.is_shown && !self.is_own_keys
    }

    /// With the ring on `control`, which a key has just pressed.
    #[cfg(test)]
    pub(crate) fn pressing(control: Entity) -> Self {
        Self {
            is_shown: true,
            pressed: Some(control),
            ..default()
        }
    }

    /// Whether `control` is pressed by a key, not by the pointer.
    pub(crate) fn presses(&self, control: Entity) -> bool {
        self.pressed == Some(control)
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
    (Has<OwnKeys>, Has<BrieflyOff>, Has<SafeAnswer>),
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

    /// Whether `control` is on screen and not switched off, or only briefly.
    fn is_usable(&self, control: Entity) -> bool {
        self.controls.get(control).is_ok_and(
            |(key, toggle, slider, (_, is_briefly_off, _), node, _, visibility)| {
                let is_disabled = key.is_some_and(|key| key.disabled)
                    || toggle.is_some_and(|toggle| toggle.disabled)
                    || slider.is_some_and(|slider| slider.disabled);
                (!is_disabled || is_briefly_off)
                    && node.size().min_element() > 0.0
                    && visibility.get()
            },
        )
    }

    fn has_own_keys(&self, control: Entity) -> bool {
        self.controls
            .get(control)
            .is_ok_and(|(_, _, _, (own_keys, ..), ..)| own_keys)
    }

    fn is_briefly_off(&self, control: Entity) -> bool {
        self.controls
            .get(control)
            .is_ok_and(|(_, _, _, (_, briefly_off, _), ..)| briefly_off)
    }

    /// Where a dialog's focus starts.
    fn safe_answer(&self, dialog: Entity) -> Option<Spot> {
        self.controls_of(dialog).into_iter().find(|spot| {
            (self.controls.get(spot.control)).is_ok_and(|(_, _, _, (.., is_safe), ..)| is_safe)
        })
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
    let Some(&(top, top_region)) = regions.last() else {
        return;
    };
    match focus.at {
        Some(spot) if is_reachable(spot.region) => {
            if tree.is_usable(spot.control) {
                return;
            }
            if top_region.modal {
                start_dialog(focus, tree, top, top_region);
                return;
            }
            let controls = tree.controls_of(spot.region);
            let index = spot.index.min(controls.len().saturating_sub(1));
            focus.at = controls.get(index).copied();
        }
        None if !focus.is_shown && !top_region.modal => {}
        left => {
            let opened_from = focus
                .trail
                .iter()
                .position(|spot| is_reachable(spot.region));
            if let Some(index) = opened_from {
                let spot = focus.trail[index];
                focus.trail.truncate(index);
                focus.at = tree
                    .spot(spot.control)
                    .or_else(|| tree.controls_of(spot.region).first().copied());
            } else {
                focus.trail.extend(left);
                if top_region.modal {
                    start_dialog(focus, tree, top, top_region);
                } else {
                    focus.at = tree.controls_of(top).first().copied();
                }
            }
            focus.is_unvisited = true;
        }
    }
}

/// Puts the focus of `dialog` where Enter agrees to nothing, and shows it
/// there, unless Enter is the dialog's own until Tab is pressed.
fn start_dialog(focus: &mut MenuFocus, tree: &MenuTree, dialog: Entity, region: FocusRegion) {
    let safe = tree.safe_answer(dialog);
    focus.is_shown = safe.is_some() && (focus.is_shown || !region.keeps_arrows);
    focus.is_unvisited = true;
    focus.at = safe.or_else(|| tree.controls_of(dialog).first().copied());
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

/// Whether at least half of `control` shows in the areas that scroll it.
fn is_in_view(control: Entity, tree: &MenuTree, areas: &ScrollAreas) -> bool {
    let Ok((.., node, transform, _)) = tree.controls.get(control) else {
        return false;
    };
    let whole = logical_rect(node, transform);
    let mut shown = whole;
    let mut most = whole.height();
    for ancestor in tree.parents.iter_ancestors(control) {
        let Ok((_, style, node, transform)) = areas.get(ancestor) else {
            continue;
        };
        if style.overflow.y == OverflowAxis::Scroll {
            let view = logical_rect(node, transform);
            shown.min.y = shown.min.y.max(view.min.y);
            shown.max.y = shown.max.y.min(view.max.y);
            most = most.min(view.height());
        }
    }
    shown.max.y - shown.min.y >= 0.5 * most
}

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
        // One taller than the view shows as much as it can already.
        if before_start < 0.0 && past_end > 0.0 {
            continue;
        }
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

/// A scroll area and its size.
type SizedArea = (Entity, Vec2);

/// The area `control` scrolls in.
fn area_around(control: Entity, tree: &MenuTree, areas: &ScrollAreas) -> Option<SizedArea> {
    tree.parents.iter_ancestors(control).find_map(|ancestor| {
        let (_, style, node, _) = areas.get(ancestor).ok()?;
        (style.overflow.y == OverflowAxis::Scroll).then_some((ancestor, node.size()))
    })
}

/// Hands out this frame's keys, and moves the focus, presses the focused
/// control and moves sliders with those the menus get. Runs once the pointer
/// has been over the controls, and before anything reads what was pressed.
#[allow(clippy::too_many_arguments)]
pub(crate) fn drive_menu_focus(
    mut commands: Commands,
    mut keys: KeyQueue,
    pointer: UiPointerInput,
    pause_menu: Option<Res<PauseMenuState>>,
    mut combo: Option<ResMut<MenuCombobox>>,
    mut text_entry: Option<ResMut<TextEntry>>,
    mut current: ResMut<MenuFocus>,
    mut active_slider: ResMut<ActiveMenuSlider>,
    tree: MenuTree,
    sliders: Query<(&DotMatrix, &ChildOf), With<SliderDisplay>>,
    option_rows: Query<(Entity, &ComboRow), With<Button>>,
    mut interactions: Query<&mut Interaction>,
    rings_inside: Query<(), With<RingInside>>,
    mut areas: ScrollAreas,
    mut last_area: Local<Option<(Entity, Option<SizedArea>)>>,
) {
    let mut focus = current.clone();
    // Let go on the control, as a click is. The pointer is elsewhere, so the
    // next frame's hover check clears it.
    if let Some(control) = focus.pressed.take() {
        if let Ok(mut interaction) = interactions.get_mut(control) {
            interaction.set_if_neq(Interaction::Hovered);
        }
    }
    let is_menu_open = pause_menu.as_deref().is_some_and(|menu| {
        menu.paused || crate::discover_modal_open(menu, tree.in_world.as_deref())
    });
    let regions = if is_menu_open {
        tree.regions()
    } else {
        focus = MenuFocus::default();
        Vec::new()
    };
    settle(&mut focus, &tree, &regions);

    let is_held = pointer.primary_pressed();
    if is_menu_open && pointer.primary_just_pressed() {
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

    let mut is_revealed = false;
    let dialog = (regions.last()).and_then(|(top, region)| region.modal.then_some(*top));
    keys.begin();
    loop {
        let is_list_open = combo.as_deref().is_some_and(MenuCombobox::is_open);
        let is_typing = is_list_open
            || text_entry.as_deref().is_some_and(TextEntry::is_active)
            || keys.is_panel_typing();
        let lane = keys.lane(is_typing, is_menu_open);
        let Some(stroke) = keys.next(lane) else {
            break;
        };
        let wanted = wanted_by(
            stroke,
            &keys,
            Reading {
                lane,
                dialog,
                is_menu_open,
                is_typing,
                is_held,
                is_list_open,
                text_entry: text_entry.as_deref(),
                focus: &focus,
                tree: &tree,
                regions: &regions,
            },
        );
        if !keys.give(stroke, wanted) {
            break;
        }
        // Held, a key goes on only while what it works is still there.
        let is_stale = stroke.owner.is_some_and(|owner| owner != wanted);
        let is_press = matches!(stroke.menu_key, Some(MenuKey::Enter | MenuKey::Space));
        let mut pressed = None;
        match (wanted, stroke.menu_key) {
            _ if is_stale || (is_press && stroke.is_repeat) => {}
            (KeyOwner::List, Some(key)) => {
                if let Some(combo) = combo.as_deref_mut() {
                    if key == MenuKey::Enter {
                        pressed = option_row(combo, &option_rows);
                    } else {
                        combo.step_highlight(if key == MenuKey::Up { -1 } else { 1 });
                        focus.is_shown = true;
                    }
                }
            }
            (KeyOwner::Focus(_), Some(key)) => {
                if is_list_open {
                    if let Some(combo) = combo.as_deref_mut() {
                        combo.close();
                    }
                } else if let Some(entry) = (text_entry.as_mut()).filter(|entry| entry.is_active())
                {
                    entry.leave_with_tab();
                }
                let acts_in_place = is_press
                    || matches!(
                        key,
                        MenuKey::Left { .. }
                            | MenuKey::Right { .. }
                            | MenuKey::First
                            | MenuKey::Last
                    );
                let unseen = focus.at.filter(|spot| {
                    acts_in_place
                        && focus.is_shown
                        && (is_press || tree.is_slider(spot.control))
                        && !is_in_view(spot.control, &tree, &areas)
                });
                if unseen.is_some() {
                    is_revealed = true;
                } else if is_press {
                    pressed = (focus.at)
                        .filter(|_| focus.is_shown)
                        .map(|spot| spot.control)
                        .filter(|&at| !tree.is_slider(at) && !tree.is_briefly_off(at));
                } else {
                    step(
                        &mut focus,
                        key,
                        &tree,
                        &regions,
                        &sliders,
                        &mut active_slider,
                    );
                }
            }
            _ => {}
        }
        if let Some(control) = pressed {
            if let Ok(mut interaction) = interactions.get_mut(control) {
                *interaction = Interaction::Pressed;
                focus.pressed = Some(control);
            }
        }
        // What comes next may belong to what this opens or closes.
        if pressed.is_some() || KeyQueue::ends_frame(stroke, wanted) {
            break;
        }
    }
    keys.finish();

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
            .filter(|control| !rings_inside.contains(*control))
        {
            commands.entity(control).insert_if_new(FocusRing::default());
        }
        let is_new = |spot: &Spot| is_revealed || !current.shows(spot.control);
        if let Some(spot) = focus.at.filter(is_new) {
            reveal(spot.control, &tree, &mut areas);
        }
    }
    // In a window of another size it may be somewhere else on its page.
    let area = (focus.at).map(|spot| (spot.control, area_around(spot.control, &tree, &areas)));
    let is_used = focus.is_shown || text_entry.as_deref().is_some_and(TextEntry::is_active);
    if let (Some((was, before)), Some((control, now)), true) = (*last_area, area, is_used) {
        if was == control && before != now {
            reveal(control, &tree, &mut areas);
        }
    }
    *last_area = area;
    current.set_if_neq(focus);
}

/// What decides who a key goes to.
struct Reading<'a, 'w, 's> {
    lane: Lane,
    /// The dialog that keeps the focus.
    dialog: Option<Entity>,
    is_menu_open: bool,
    /// Into a text box, the catalog panel or a list's filter.
    is_typing: bool,
    /// The left button is down.
    is_held: bool,
    is_list_open: bool,
    text_entry: Option<&'a TextEntry>,
    focus: &'a MenuFocus,
    tree: &'a MenuTree<'w, 's>,
    regions: &'a [(Entity, FocusRegion)],
}

/// Who `stroke` goes to if its key goes down now.
fn wanted_by(stroke: KeyStroke, keys: &KeyQueue, now: Reading) -> KeyOwner {
    if keys.is_capturing() {
        return KeyOwner::Capture;
    }
    let shortcut = KeyOwner::Shortcut(now.lane);
    let focus = KeyOwner::Focus(now.dialog);
    let is_tab = matches!(stroke.menu_key, Some(MenuKey::Next | MenuKey::Previous));
    // The way out wins over what else its key does, but text can be typed
    // whatever it is bound to.
    let is_everywhere = if now.is_typing {
        (stroke.is_pause && !stroke.is_typing) || stroke.is_panel
    } else {
        stroke.is_pause || stroke.is_controls
    };
    if is_everywhere {
        return shortcut;
    }
    if now.is_typing {
        let owner = match stroke.menu_key {
            Some(MenuKey::Up | MenuKey::Down | MenuKey::Enter) if now.is_list_open => {
                KeyOwner::List
            }
            _ if is_tab
                && now.is_menu_open
                && (now.is_list_open
                    || now.text_entry.is_some_and(TextEntry::is_left_with_tab)) =>
            {
                focus
            }
            _ => KeyOwner::Text,
        };
        return if now.is_held && owner != KeyOwner::Text {
            KeyOwner::Nobody
        } else {
            owner
        };
    }
    let Some(key) = stroke.menu_key.filter(|_| now.lane == Lane::Menu) else {
        return shortcut;
    };
    if !is_tab {
        let is_press = matches!(key, MenuKey::Enter | MenuKey::Space);
        let keeps_arrows = now.regions.iter().any(|(_, region)| region.keeps_arrows);
        let is_own = (now.focus.at).is_some_and(|spot| now.tree.has_own_keys(spot.control));
        let is_pages = if now.focus.is_shown {
            is_own
        } else {
            is_press || keeps_arrows
        };
        if is_pages {
            return shortcut;
        }
    }
    if now.is_held {
        KeyOwner::Nobody
    } else {
        focus
    }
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

/// Moves the focus, or the slider it is at.
fn step(
    focus: &mut MenuFocus,
    key: MenuKey,
    tree: &MenuTree,
    regions: &[(Entity, FocusRegion)],
    sliders: &Query<(&DotMatrix, &ChildOf), With<SliderDisplay>>,
    active_slider: &mut ActiveMenuSlider,
) {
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
    let moves_slider = !matches!(
        key,
        MenuKey::Next | MenuKey::Previous | MenuKey::Up | MenuKey::Down
    );
    if tree.is_slider(at.control) && moves_slider {
        focus.go(at);
        let shown = sliders
            .iter()
            .find(|(_, parent)| parent.parent() == at.control)
            .and_then(|(display, _)| match display.fill {
                MatrixFill::Fraction { fraction, .. } => Some(fraction),
                MatrixFill::Levels(_) => None,
            });
        let Some(shown) = shown else {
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
