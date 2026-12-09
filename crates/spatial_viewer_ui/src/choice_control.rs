//! Choice controls that adapt to how many options there are, and the
//! combobox they become past two.
//!
//! [`choice_form`] picks the control: nothing to pick shows a muted well, a
//! single option a checkbox, two options a two-segment switch, and three or
//! more a combobox. Every choice in the viewer follows the same rule, in the
//! control panel and in the menus alike.
//!
//! A combobox opens a pooled, filterable list ([`ComboList`]) sized to its
//! widest option, kept inside the HUD frame, with a hover tooltip
//! ([`ComboTip`]) for options that carry a description or whose label does
//! not fit. The menus' comboboxes share one popup through [`MenuCombobox`];
//! the control panel keeps its own list in its state.
//!
//! The decisions and the geometry are plain functions, so they are tested
//! without a window.

use bevy::input::keyboard::{Key, KeyboardInput};
use bevy::input::mouse::{MouseScrollUnit, MouseWheel};
use bevy::prelude::*;
use bevy::ui::{FocusPolicy, UiGlobalTransform};
use bevy::window::PrimaryWindow;
use spatial_api::{ControlOption, ControlValue};

use crate::control_panel::{ControlPanelState, PanelFill};
use crate::hud_frame::{hud_dock_rect, hud_safe_frame, HUD_GAP, HUD_INSET};
use crate::hud_style::{
    floating_drop_shadow, Chassis, HudIcon, HudKey, HudKeyLabel, HudKeyPip, HudSegmented,
    HudToggle, TextRole,
};
use crate::menu_style::{MenuInk, MenuText, SMALL_KEY_HEIGHT};
use crate::plugins_panel::{ConfigField, FieldKind};
use crate::{
    display_if, HudVisibility, PauseMenuState, PauseScreen, ViewerUiButton, ViewerUiPanel,
    ViewerUiText,
};

/// Option rows a combobox list shows at once.
pub const COMBO_VISIBLE_ROWS: usize = 9;
/// Longest filter a combobox takes.
const COMBO_FILTER_MAX_CHARS: usize = 24;
/// Narrowest a combobox popup gets.
pub const DROPDOWN_MIN_WIDTH: f32 = 268.0;
/// Gap between the opening control and its popup.
pub const DROPDOWN_GAP: f32 = 6.0;
/// Above the HUD's pills and the menus, below the context menu and prompts.
pub const DROPDOWN_Z_INDEX: i32 = 20;
/// Room a popup row needs around its label: the popup's padding, the row's
/// padding, the selection pip, the info dot and their gaps, and some air.
pub const COMBO_ROW_CHROME: f32 = 16.0 + 20.0 + 4.0 + 10.0 + 10.0 + 4.0 + 16.0;
/// Room a combobox trigger needs around its label: padding, chevron, gap.
pub const TRIGGER_CHROME: f32 = 24.0 + 12.0 + 8.0;
/// Narrowest a combobox trigger gets.
pub const TRIGGER_MIN_WIDTH: f32 = 96.0;
/// Widest a hover tooltip gets before its text wraps.
pub const TIP_MAX_WIDTH: f32 = 320.0;
/// Gap between a popup and its tooltip.
pub const TIP_GAP: f32 = 8.0;
/// How long the pointer rests on a row before its tooltip shows.
pub const TIP_DWELL_SECS: f32 = 0.35;
/// Height of a popup row.
const COMBO_ROW_HEIGHT: f32 = 28.0;
/// Pixels the wheel scrolls per row of a popup list.
const WHEEL_PIXELS_PER_ROW: f32 = 20.0;

// ---------------------------------------------------------------------------
// Form
// ---------------------------------------------------------------------------

/// The control a choice is drawn as.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChoiceForm {
    /// Nothing to pick: a muted, disabled well.
    Unavailable,
    /// One option: a checkbox labelled with it. A `clearable` choice may be
    /// left empty, so the box turns it on and off; otherwise the only option
    /// is required and the box shows it checked and disabled.
    Checkbox { clearable: bool },
    /// Two options: a two-segment switch.
    Toggle,
    /// Three or more: a key showing the choice, opening a filterable list.
    Combobox,
}

/// The control for a choice among `option_count` options. `clearable` is
/// whether the choice may be left empty, which only a single option needs.
pub fn choice_form(option_count: usize, clearable: bool) -> ChoiceForm {
    match option_count {
        0 => ChoiceForm::Unavailable,
        1 => ChoiceForm::Checkbox { clearable },
        2 => ChoiceForm::Toggle,
        _ => ChoiceForm::Combobox,
    }
}

/// How a settings field is drawn.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FieldForm {
    /// A well that takes typing.
    Text,
    /// A well with `−` and `+` steppers.
    Number,
    /// An on/off switch.
    Switch,
    /// A choice among options.
    Choice(ChoiceForm),
}

/// A part of a field's controls, shown only for the forms that use it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum FieldPart {
    /// The value well, for text, numbers and an unavailable choice.
    Well,
    /// The `−` and `+` steppers of a number.
    Steps,
    /// A switch, with the single option's label beside it.
    Check,
    /// The two-segment switch.
    Segments,
    /// The combobox key.
    Combo,
}

impl FieldForm {
    /// Whether this form shows `part`.
    pub fn shows(self, part: FieldPart) -> bool {
        matches!(
            (self, part),
            (Self::Text | Self::Number, FieldPart::Well)
                | (Self::Choice(ChoiceForm::Unavailable), FieldPart::Well)
                | (Self::Number, FieldPart::Steps)
                | (
                    Self::Switch | Self::Choice(ChoiceForm::Checkbox { .. }),
                    FieldPart::Check
                )
                | (Self::Choice(ChoiceForm::Toggle), FieldPart::Segments)
                | (Self::Choice(ChoiceForm::Combobox), FieldPart::Combo)
        )
    }
}

/// Whether a choice field may be left empty: its saved value is.
pub fn field_clearable(field: &ConfigField) -> bool {
    field.saved.as_text().is_empty()
}

/// How `field` is drawn.
pub fn field_form(field: &ConfigField) -> FieldForm {
    match &field.kind {
        FieldKind::Text => FieldForm::Text,
        FieldKind::Number { .. } => FieldForm::Number,
        FieldKind::Toggle => FieldForm::Switch,
        FieldKind::Choice(options) => {
            FieldForm::Choice(choice_form(options.len(), field_clearable(field)))
        }
    }
}

/// The value a press on choice key `index` gives `field`, which holds
/// `current`, or `None` when the press changes nothing: a required single
/// option, or a key the field does not have.
pub fn choice_press(
    field: &ConfigField,
    current: &ControlValue,
    index: usize,
) -> Option<ControlValue> {
    match (&field.kind, field_form(field)) {
        (FieldKind::Toggle, _) => Some(ControlValue::Bool(!current.as_bool())),
        (
            FieldKind::Choice(options),
            FieldForm::Choice(ChoiceForm::Checkbox { clearable: true }),
        ) => {
            let option = options.first()?;
            Some(ControlValue::Text(if current.as_text() == option.value {
                String::new()
            } else {
                option.value.clone()
            }))
        }
        (
            FieldKind::Choice(options),
            FieldForm::Choice(ChoiceForm::Toggle | ChoiceForm::Combobox),
        ) => options
            .get(index)
            .map(|option| ControlValue::Text(option.value.clone())),
        _ => None,
    }
}

/// Whether choice key `index` of `field`, which holds `current`, shows as
/// selected: a switch that is on, a checked box, or the picked segment. A
/// required single option always shows checked.
pub fn choice_active(field: &ConfigField, current: &ControlValue, index: usize) -> bool {
    match (&field.kind, field_form(field)) {
        (FieldKind::Toggle, _) => current.as_bool(),
        (FieldKind::Choice(_), FieldForm::Choice(ChoiceForm::Checkbox { clearable: false })) => {
            true
        }
        (FieldKind::Choice(options), _) => options
            .get(index)
            .is_some_and(|option| option.value == current.as_text()),
        _ => false,
    }
}

/// Whether a press on choice key `index` of `field` does anything.
pub fn choice_key_enabled(field: &ConfigField, index: usize) -> bool {
    if field.disabled {
        return false;
    }
    match field_form(field) {
        FieldForm::Switch => index == 0,
        FieldForm::Choice(ChoiceForm::Checkbox { clearable }) => clearable && index == 0,
        FieldForm::Choice(ChoiceForm::Toggle) => index < 2,
        FieldForm::Choice(ChoiceForm::Combobox) => true,
        _ => false,
    }
}

/// The label of option `index` of a choice `field`.
pub fn choice_option_label(field: &ConfigField, index: usize) -> String {
    match &field.kind {
        FieldKind::Choice(options) => options
            .get(index)
            .map(|option| option.label.clone())
            .unwrap_or_default(),
        _ => String::new(),
    }
}

/// What a well shows for a choice with nothing to pick.
pub const NO_OPTIONS: &str = "No options";

// ---------------------------------------------------------------------------
// List
// ---------------------------------------------------------------------------

/// The filter and scroll position of an open combobox list. The options
/// themselves stay with their owner, so a list never holds stale copies.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ComboList {
    filter: String,
    start: usize,
}

impl ComboList {
    /// What has been typed to narrow the list.
    pub fn filter(&self) -> &str {
        &self.filter
    }

    /// Index, among the filtered options, of the first row shown.
    pub fn start(&self) -> usize {
        self.start
    }

    /// Back to no filter, scrolled to the top.
    pub fn reset(&mut self) {
        self.filter.clear();
        self.start = 0;
    }

    /// Whether `option` passes the filter, by label or by value.
    pub fn matches(&self, option: &ControlOption) -> bool {
        if self.filter.is_empty() {
            return true;
        }
        let needle = self.filter.to_lowercase();
        option.label.to_lowercase().contains(&needle)
            || option.value.to_lowercase().contains(&needle)
    }

    /// The options that pass the filter, in order.
    pub fn filtered<'a>(&self, options: &'a [ControlOption]) -> Vec<&'a ControlOption> {
        options
            .iter()
            .filter(|option| self.matches(option))
            .collect()
    }

    /// The option on visible row `row`, if the list reaches it.
    pub fn row<'a>(&self, options: &'a [ControlOption], row: usize) -> Option<&'a ControlOption> {
        if row >= COMBO_VISIBLE_ROWS {
            return None;
        }
        options
            .iter()
            .filter(|option| self.matches(option))
            .nth(self.start + row)
    }

    /// Types `character` into the filter, back at the top of the list.
    pub fn push_char(&mut self, character: char) {
        if self.filter.chars().count() < COMBO_FILTER_MAX_CHARS {
            self.filter.push(character);
            self.start = 0;
        }
    }

    /// Deletes the filter's last character, back at the top of the list.
    pub fn pop_char(&mut self) {
        self.filter.pop();
        self.start = 0;
    }

    /// Scrolls `rows` rows down (negative: up), within the filtered list.
    pub fn scroll(&mut self, rows: i32, options: &[ControlOption]) {
        let start = if rows < 0 {
            self.start.saturating_sub(rows.unsigned_abs() as usize)
        } else {
            self.start.saturating_add(rows as usize)
        };
        self.start = start.min(self.max_start(options));
    }

    /// Scrolls so the option whose value is `selected` sits mid-list.
    pub fn center_on(&mut self, options: &[ControlOption], selected: Option<&str>) {
        let position = selected
            .and_then(|selected| {
                self.filtered(options)
                    .iter()
                    .position(|option| option.value == selected)
            })
            .unwrap_or(0);
        self.start = position
            .saturating_sub(COMBO_VISIBLE_ROWS / 2)
            .min(self.max_start(options));
    }

    fn max_start(&self, options: &[ControlOption]) -> usize {
        self.filtered(options)
            .len()
            .saturating_sub(COMBO_VISIBLE_ROWS)
    }

    /// Which rows show, as "first-last of count".
    pub fn range_label(&self, options: &[ControlOption]) -> String {
        let count = self.filtered(options).len();
        if count == 0 {
            return "0 of 0".to_owned();
        }
        let first = self.start + 1;
        let last = (self.start + COMBO_VISIBLE_ROWS).min(count);
        format!("{first}-{last} of {count}")
    }

    /// The popup's two title lines: the choice's name and range, then the
    /// filter or how to use it.
    pub fn title(&self, label: &str, options: &[ControlOption]) -> String {
        let filter_line = if self.filter.is_empty() {
            "type to filter, scroll to browse".to_owned()
        } else {
            format!("filter: {}_", self.filter)
        };
        format!(
            "{}  {}\n{filter_line}",
            crate::truncate_ui_label(label, 14),
            self.range_label(options)
        )
    }
}

/// Every option label on its own line, for a hidden text whose laid-out
/// width is the widest label's.
pub fn measure_text(options: &[ControlOption]) -> String {
    options
        .iter()
        .map(|option| option.label.as_str())
        .collect::<Vec<_>>()
        .join("\n")
}

/// Whether an option carries a description worth a tooltip.
pub fn has_detail(option: &ControlOption) -> bool {
    option
        .detail
        .as_deref()
        .is_some_and(|detail| !detail.trim().is_empty())
}

// ---------------------------------------------------------------------------
// Geometry
// ---------------------------------------------------------------------------

/// The part of a window popups and tooltips stay inside: the HUD frame, less
/// its inset, above the dock.
pub fn combo_bounds(window: Vec2) -> Rect {
    let frame = hud_safe_frame(window);
    let top = HUD_INSET.min(window.y * 0.5);
    let bottom = (hud_dock_rect(window).min.y - HUD_GAP).max(top);
    let left = frame.min.x + HUD_INSET.min(frame.width() * 0.5);
    let right = (frame.max.x - HUD_INSET).max(left);
    Rect::new(left, top, right, bottom)
}

/// The width of a combobox trigger whose widest option label is `widest`,
/// inside a container `container` wide.
pub fn trigger_min_width(widest: f32, container: f32) -> f32 {
    (widest + TRIGGER_CHROME).clamp(TRIGGER_MIN_WIDTH, container.max(TRIGGER_MIN_WIDTH))
}

/// The width of a popup opened from a trigger `anchor_width` wide whose
/// widest option label is `widest`, in bounds `room` wide: wide enough for
/// every label (not only those scrolled into view, so it holds still while
/// scrolling), never narrower than the trigger or the minimum, and never
/// wider than the room.
pub fn popup_width(anchor_width: f32, widest: f32, room: f32) -> f32 {
    anchor_width
        .max(widest + COMBO_ROW_CHROME)
        .max(DROPDOWN_MIN_WIDTH)
        .min(room.max(0.0))
}

/// Where a popup of `size` opened from `anchor` goes: under it, or above it
/// when only that fits, shifted left to stay inside `bounds`.
pub fn popup_rect(anchor: Rect, size: Vec2, bounds: Rect) -> Rect {
    let width = size.x.min(bounds.width());
    let left = anchor.min.x.min(bounds.max.x - width).max(bounds.min.x);
    let below = anchor.max.y + DROPDOWN_GAP;
    let above = anchor.min.y - DROPDOWN_GAP - size.y;
    let fits_below = below + size.y <= bounds.max.y;
    let fits_above = above >= bounds.min.y;
    let top = if fits_below {
        below
    } else if fits_above {
        above
    } else {
        // Neither side holds it: as far up as it must go, never past the
        // top of the bounds; it scrolls inside its capped height.
        below.min(bounds.max.y - size.y).max(bounds.min.y)
    };
    Rect::from_corners(Vec2::new(left, top), Vec2::new(left + width, top + size.y))
}

/// Where a tooltip of `tip` size for `row` of `popup` goes: to the right of
/// the popup at the row's height, flipped to its left when the right has no
/// room, and kept inside `bounds`.
pub fn tip_rect(popup: Rect, row: Rect, tip: Vec2, bounds: Rect) -> Rect {
    let right = popup.max.x + TIP_GAP;
    let left_side = popup.min.x - TIP_GAP - tip.x;
    let x = if right + tip.x <= bounds.max.x || left_side < bounds.min.x {
        right
    } else {
        left_side
    };
    let x = x.min(bounds.max.x - tip.x).max(bounds.min.x);
    let y = row.min.y.min(bounds.max.y - tip.y).max(bounds.min.y);
    Rect::from_corners(Vec2::new(x, y), Vec2::new(x, y) + tip)
}

/// A node's laid-out rectangle in logical pixels.
pub(crate) fn logical_rect(node: &ComputedNode, transform: &UiGlobalTransform) -> Rect {
    let scale = node.inverse_scale_factor();
    Rect::from_center_size(transform.translation * scale, node.size() * scale)
}

fn logical_width(node: &ComputedNode) -> f32 {
    node.size().x * node.inverse_scale_factor()
}

fn set_if_differs<T: PartialEq>(field: &mut T, value: T) {
    if *field != value {
        *field = value;
    }
}

// ---------------------------------------------------------------------------
// Pooled rows and the tooltip
// ---------------------------------------------------------------------------

/// Which popup a pooled row, label or measure belongs to.
#[derive(Component, Clone, Copy, Debug, PartialEq, Eq)]
pub enum ComboSource {
    /// The control panel's dropdown.
    Control,
    /// The menus' shared combobox.
    Menu,
}

/// A popup's row button, by visible row.
#[derive(Component, Clone, Copy, Debug, PartialEq, Eq)]
pub struct ComboRow {
    pub source: ComboSource,
    pub row: usize,
}

/// The clipped viewport around a row's label.
#[derive(Component, Clone, Copy, Debug, PartialEq, Eq)]
pub struct ComboRowViewport(pub ComboRow);

/// A row's label text.
#[derive(Component, Clone, Copy, Debug, PartialEq, Eq)]
pub struct ComboRowLabel(pub ComboRow);

/// A popup: its rect places the tooltip.
#[derive(Component, Clone, Copy, Debug, PartialEq, Eq)]
pub struct ComboPopup(pub ComboSource);

/// A hidden single-line text holding every option label, one per line, so
/// its laid-out width is the widest label's.
#[derive(Component, Clone, Copy, Debug, PartialEq, Eq)]
pub struct OptionMeasure;

/// The floating chip that describes the hovered row of an open popup.
#[derive(Component, Clone, Copy, Debug, Default)]
pub struct ComboTip;

/// The tooltip's lines: the full label when it was cut short, then the
/// option's description.
#[derive(Component, Clone, Copy, Debug, PartialEq, Eq)]
pub enum ComboTipText {
    Title,
    Body,
}

/// A hidden no-wrap text in `font`'s role, positioned out of the layout,
/// whose width the popup and trigger sizing read.
pub(crate) fn option_measure(font: impl Bundle) -> impl Bundle {
    (
        Text::default(),
        TextLayout::new_with_no_wrap(),
        Node {
            position_type: PositionType::Absolute,
            left: Val::Px(0.0),
            top: Val::Px(0.0),
            ..default()
        },
        Visibility::Hidden,
        OptionMeasure,
        font,
    )
}

/// One pooled popup row: the selection pip, the full label in a clipped
/// viewport, and a muted dot when the option has a tooltip. `markers` name
/// the row for its owner's systems, `label` its text.
pub(crate) fn spawn_combo_row(
    parent: &mut ChildSpawnerCommands,
    row: ComboRow,
    markers: impl Bundle,
    label: impl Bundle,
    info: impl Bundle,
) {
    parent
        .spawn((
            Node {
                display: Display::None,
                width: Val::Percent(100.0),
                min_width: Val::Px(0.0),
                height: Val::Px(COMBO_ROW_HEIGHT),
                padding: UiRect::horizontal(Val::Px(10.0)),
                column_gap: Val::Px(10.0),
                justify_content: JustifyContent::FlexStart,
                align_items: AlignItems::Center,
                overflow: Overflow::clip(),
                flex_shrink: 0.0,
                ..default()
            },
            HudKey::flat(),
            row,
            markers,
        ))
        .with_children(|key| {
            key.spawn((
                Node {
                    width: Val::Px(4.0),
                    height: Val::Px(4.0),
                    flex_shrink: 0.0,
                    ..default()
                },
                HudKeyPip,
            ));
            key.spawn((
                Node {
                    flex_grow: 1.0,
                    flex_basis: Val::Px(0.0),
                    min_width: Val::Px(0.0),
                    height: Val::Percent(100.0),
                    align_items: AlignItems::Center,
                    overflow: Overflow::clip(),
                    ..default()
                },
                ComboRowViewport(row),
            ))
            .with_child((
                Node {
                    flex_shrink: 0.0,
                    ..default()
                },
                Text::new(""),
                TextLayout::new_with_no_wrap(),
                HudKeyLabel,
                ComboRowLabel(row),
                label,
            ));
            key.spawn((
                Node {
                    display: Display::None,
                    width: Val::Px(4.0),
                    height: Val::Px(4.0),
                    flex_shrink: 0.0,
                    border_radius: BorderRadius::all(Val::Px(2.0)),
                    ..default()
                },
                BackgroundColor(Color::NONE),
                PanelFill::InfoDot,
                info,
            ));
        });
}

/// The tooltip chip, spawned once at the window root above every popup.
pub(crate) fn spawn_combo_tip(parent: &mut ChildSpawnerCommands) {
    parent
        .spawn((
            Node {
                display: Display::None,
                position_type: PositionType::Absolute,
                max_width: Val::Px(TIP_MAX_WIDTH),
                padding: UiRect::axes(Val::Px(10.0), Val::Px(7.0)),
                flex_direction: FlexDirection::Column,
                row_gap: Val::Px(3.0),
                ..default()
            },
            Chassis::floating(),
            floating_drop_shadow(),
            GlobalZIndex(DROPDOWN_Z_INDEX + 1),
            FocusPolicy::Pass,
            ComboTip,
        ))
        .with_children(|tip| {
            tip.spawn((
                Text::default(),
                MenuText::new(TextRole::Mono, MenuInk::PRIMARY),
                Node {
                    display: Display::None,
                    ..default()
                },
                ComboTipText::Title,
            ));
            tip.spawn((
                Text::default(),
                MenuText::body(MenuInk::SECONDARY),
                Node {
                    display: Display::None,
                    ..default()
                },
                ComboTipText::Body,
            ));
        });
}

/// The row under the pointer and how long it has been there.
#[derive(Default)]
pub(crate) struct TipDwell {
    key: Option<(ComboSource, usize, usize, String)>,
    elapsed: f32,
}

/// What the tooltip shows for an option: the full label when the row cut it
/// short, and the description. `None` when it has neither.
pub fn tip_content(option: &ControlOption, clamped: bool) -> Option<(String, String)> {
    let detail = option
        .detail
        .as_deref()
        .unwrap_or_default()
        .trim()
        .to_owned();
    if detail.is_empty() && !clamped {
        return None;
    }
    let title = if clamped {
        option.label.clone()
    } else {
        String::new()
    };
    Some((title, detail))
}

type TipQuery<'w, 's> = Query<
    'w,
    's,
    (&'static mut Node, &'static ComputedNode),
    (With<ComboTip>, Without<ComboTipText>),
>;
type TipTextQuery<'w, 's> =
    Query<'w, 's, (&'static ComboTipText, &'static mut Text, &'static mut Node), Without<ComboTip>>;

/// Shows the tooltip of the row the pointer has rested on, beside its open
/// popup, and hides it when the popup closes, the list filters or scrolls,
/// or the pointer leaves.
#[allow(clippy::too_many_arguments)]
pub fn update_combo_tip(
    time: Option<Res<Time<Real>>>,
    control: Option<Res<ControlPanelState>>,
    menu: Option<Res<MenuCombobox>>,
    hud: Option<Res<HudVisibility>>,
    windows: Query<&Window, With<PrimaryWindow>>,
    rows: Query<(&ComboRow, &Interaction, &ComputedNode, &UiGlobalTransform)>,
    viewports: Query<(&ComboRowViewport, &ComputedNode)>,
    labels: Query<(&ComboRowLabel, &ComputedNode)>,
    popups: Query<(&ComboPopup, &ComputedNode, &UiGlobalTransform)>,
    mut tips: TipQuery,
    mut texts: TipTextQuery,
    mut dwell: Local<TipDwell>,
) {
    let menu_open = menu.as_deref().is_some_and(MenuCombobox::is_open);
    let control_open = control
        .as_deref()
        .is_some_and(|state| state.pill_expanded && state.dropdown_active())
        && !hud.as_deref().is_some_and(|hud| hud.hidden);
    let source = if menu_open {
        Some(ComboSource::Menu)
    } else if control_open {
        Some(ComboSource::Control)
    } else {
        None
    };
    let hovered = source.and_then(|source| {
        rows.iter()
            .find(|(row, interaction, ..)| {
                row.source == source && **interaction == Interaction::Hovered
            })
            .map(|(row, _, node, transform)| (*row, logical_rect(node, transform)))
    });
    let list = |source: ComboSource| match source {
        ComboSource::Menu => menu.as_deref().map(|menu| menu.list.clone()),
        ComboSource::Control => control.as_deref().map(|state| state.combo_list().clone()),
    };
    let option = |row: ComboRow| -> Option<ControlOption> {
        match row.source {
            ComboSource::Menu => menu.as_deref()?.row_option(row.row).cloned(),
            ComboSource::Control => control.as_deref()?.dropdown_option(row.row).cloned(),
        }
    };
    let clamped = |row: ComboRow| {
        let view = viewports
            .iter()
            .find(|(viewport, _)| viewport.0 == row)
            .map(|(_, node)| logical_width(node));
        let text = labels
            .iter()
            .find(|(label, _)| label.0 == row)
            .map(|(_, node)| logical_width(node));
        matches!((view, text), (Some(view), Some(text)) if view > 0.0 && text > view + 0.5)
    };
    let content = hovered.and_then(|(row, rect)| {
        let option = option(row)?;
        let (title, body) = tip_content(&option, clamped(row))?;
        let list = list(row.source).unwrap_or_default();
        Some((row, rect, title, body, list))
    });

    let Some((row, row_rect, title, body, list)) = content else {
        dwell.key = None;
        dwell.elapsed = 0.0;
        for (mut node, _) in &mut tips {
            set_if_differs(&mut node.display, Display::None);
        }
        return;
    };
    let key = (row.source, row.row, list.start(), list.filter().to_owned());
    if dwell.key.as_ref() != Some(&key) {
        dwell.key = Some(key);
        dwell.elapsed = 0.0;
    } else if let Some(time) = time.as_deref() {
        dwell.elapsed += time.delta_secs();
    }
    let shown = dwell.elapsed >= TIP_DWELL_SECS;
    let popup = popups
        .iter()
        .find(|(popup, ..)| popup.0 == row.source)
        .map(|(_, node, transform)| logical_rect(node, transform));
    let bounds = windows
        .single()
        .ok()
        .map(|window| combo_bounds(window.resolution.size()));
    for (mut node, computed) in &mut tips {
        set_if_differs(&mut node.display, display_if(shown));
        if !shown {
            continue;
        }
        if let (Some(popup), Some(bounds)) = (popup, bounds) {
            let size = computed.size() * computed.inverse_scale_factor();
            let rect = tip_rect(popup, row_rect, size, bounds);
            set_if_differs(&mut node.left, Val::Px(rect.min.x));
            set_if_differs(&mut node.top, Val::Px(rect.min.y));
        }
    }
    if !shown {
        return;
    }
    for (part, mut text, mut node) in &mut texts {
        let value = match part {
            ComboTipText::Title => &title,
            ComboTipText::Body => &body,
        };
        set_if_differs(&mut node.display, display_if(!value.is_empty()));
        if text.0 != *value {
            text.0.clone_from(value);
        }
    }
}

// ---------------------------------------------------------------------------
// The menus' combobox
// ---------------------------------------------------------------------------

/// Which menu control opened the shared combobox.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ComboOwner {
    /// The source form's type picker.
    SourceType,
    /// A visible field of the source form.
    SourceField(usize),
    /// A field of the open plugin's settings form.
    PluginField(usize),
}

impl ComboOwner {
    /// The key that opens the combobox for this owner.
    fn opened_by(self, button: &ViewerUiButton) -> bool {
        match (self, *button) {
            (Self::SourceType, ViewerUiButton::SourceTypeOpen) => true,
            (Self::SourceField(owner), ViewerUiButton::SourceFieldOpen(index))
            | (Self::PluginField(owner), ViewerUiButton::PluginFieldOpen(index)) => owner == index,
            _ => false,
        }
    }

    /// Whether this owner's screen is on show.
    fn on_screen(self, pause_menu: &PauseMenuState) -> bool {
        match self {
            Self::SourceType | Self::SourceField(_) => pause_menu.catalog_options_open(),
            Self::PluginField(_) => pause_menu.paused && pause_menu.screen == PauseScreen::Plugins,
        }
    }
}

/// The one combobox popup the menus share: which control opened it, its
/// options, the value it holds and the list's filter and scroll.
#[derive(Resource, Default, Debug)]
pub struct MenuCombobox {
    owner: Option<ComboOwner>,
    title: String,
    options: Vec<ControlOption>,
    selected: String,
    list: ComboList,
}

impl MenuCombobox {
    /// Whether the popup is open.
    pub fn is_open(&self) -> bool {
        self.owner.is_some()
    }

    /// The control that opened it.
    pub fn owner(&self) -> Option<ComboOwner> {
        self.owner
    }

    /// Closes the popup. `Escape` calls this before anything else.
    pub fn close(&mut self) {
        self.owner = None;
        self.options.clear();
        self.list.reset();
    }

    /// Opens the popup for `owner`, or closes it when `owner` has it open.
    pub fn toggle(
        &mut self,
        owner: ComboOwner,
        title: impl Into<String>,
        options: Vec<ControlOption>,
        selected: impl Into<String>,
    ) {
        if self.owner == Some(owner) {
            self.close();
            return;
        }
        self.owner = Some(owner);
        self.title = title.into();
        self.options = options;
        self.selected = selected.into();
        self.list.reset();
        self.list.center_on(&self.options, Some(&self.selected));
    }

    /// The options.
    pub fn options(&self) -> &[ControlOption] {
        &self.options
    }

    /// The value the control holds.
    pub fn selected(&self) -> &str {
        &self.selected
    }

    /// The filter and scroll.
    pub fn list(&self) -> &ComboList {
        &self.list
    }

    /// The option on visible row `row`.
    pub fn row_option(&self, row: usize) -> Option<&ControlOption> {
        self.list.row(&self.options, row)
    }

    /// Picks the option on visible row `row` and closes: the owner and the
    /// picked value, for the owner's screen to apply.
    pub fn pick(&mut self, row: usize) -> Option<(ComboOwner, String)> {
        let owner = self.owner?;
        let value = self.row_option(row)?.value.clone();
        self.close();
        Some((owner, value))
    }

    /// Types `character` into the filter.
    pub fn push_char(&mut self, character: char) {
        if self.is_open() {
            self.list.push_char(character);
        }
    }

    /// Deletes the filter's last character.
    pub fn pop_char(&mut self) {
        if self.is_open() {
            self.list.pop_char();
        }
    }

    /// Scrolls the list.
    pub fn scroll(&mut self, rows: i32) {
        let options = std::mem::take(&mut self.options);
        self.list.scroll(rows, &options);
        self.options = options;
    }

    /// The popup's two title lines.
    pub fn title_text(&self) -> String {
        self.list.title(&self.title, &self.options)
    }
}

/// The shared popup the menus' comboboxes open, spawned once at the window
/// root above the menus.
pub(crate) fn spawn_menu_combobox(parent: &mut ChildSpawnerCommands) {
    parent
        .spawn((
            Node {
                display: Display::None,
                position_type: PositionType::Absolute,
                width: Val::Px(DROPDOWN_MIN_WIDTH),
                padding: UiRect::all(Val::Px(8.0)),
                flex_direction: FlexDirection::Column,
                row_gap: Val::Px(3.0),
                overflow: Overflow::clip(),
                ..default()
            },
            // Opaque, like the control panel's: Bevy UI cannot blur what is
            // behind it, so the menu would show through the options.
            Chassis::panel().with_chamfer(None).with_glow(false),
            floating_drop_shadow(),
            GlobalZIndex(DROPDOWN_Z_INDEX),
            ViewerUiPanel::MenuCombobox,
            ComboPopup(ComboSource::Menu),
            Interaction::default(),
            FocusPolicy::Block,
        ))
        .with_children(|popup| {
            popup.spawn((
                Text::default(),
                MenuText::new(TextRole::Label, MenuInk::SECONDARY),
                Node {
                    margin: UiRect::new(Val::Px(4.0), Val::Px(4.0), Val::Px(2.0), Val::Px(4.0)),
                    ..default()
                },
                ViewerUiText::MenuComboTitle,
            ));
            popup.spawn(option_measure((
                MenuText::font_only(TextRole::Control),
                ComboSource::Menu,
            )));
            for row in 0..COMBO_VISIBLE_ROWS {
                let combo_row = ComboRow {
                    source: ComboSource::Menu,
                    row,
                };
                spawn_combo_row(
                    popup,
                    combo_row,
                    (
                        ViewerUiButton::MenuComboOption(row),
                        ViewerUiPanel::MenuComboOption(row),
                    ),
                    ViewerUiText::MenuComboOption(row),
                    ViewerUiPanel::MenuComboOptionInfo(row),
                );
            }
        });
}

/// While the menus' combobox is open, typing filters it, the wheel
/// scrolls it, and a click anywhere but on it or its key closes it.
#[allow(clippy::too_many_arguments)]
pub fn handle_menu_combobox_input(
    mut combo: ResMut<MenuCombobox>,
    mut keyboard: MessageReader<KeyboardInput>,
    mut wheel: MessageReader<MouseWheel>,
    mouse: Option<Res<ButtonInput<MouseButton>>>,
    windows: Query<&Window, With<PrimaryWindow>>,
    popups: Query<(&ComboPopup, &ComputedNode, &UiGlobalTransform)>,
    anchors: Query<(&ViewerUiButton, &ComputedNode, &UiGlobalTransform)>,
    mut accumulated: Local<f32>,
) {
    if !combo.is_open() {
        keyboard.clear();
        wheel.clear();
        *accumulated = 0.0;
        return;
    }
    let clicked = mouse
        .as_deref()
        .is_some_and(|mouse| mouse.just_pressed(MouseButton::Left));
    let cursor = windows.single().ok().and_then(Window::cursor_position);
    if let (true, Some(cursor), Some(owner)) = (clicked, cursor, combo.owner()) {
        let on_popup = popups.iter().any(|(popup, node, transform)| {
            popup.0 == ComboSource::Menu && logical_rect(node, transform).contains(cursor)
        });
        let on_key = anchors.iter().any(|(button, node, transform)| {
            owner.opened_by(button) && logical_rect(node, transform).contains(cursor)
        });
        if !on_popup && !on_key {
            combo.close();
            keyboard.clear();
            wheel.clear();
            *accumulated = 0.0;
            return;
        }
    }
    for event in keyboard.read() {
        if !event.state.is_pressed() {
            continue;
        }
        match &event.logical_key {
            Key::Character(characters) => {
                for character in characters.chars().filter(|c| !c.is_control()) {
                    combo.push_char(character);
                }
            }
            Key::Space => combo.push_char(' '),
            Key::Backspace => combo.pop_char(),
            _ => {}
        }
    }
    for event in wheel.read() {
        *accumulated += match event.unit {
            MouseScrollUnit::Line => event.y,
            MouseScrollUnit::Pixel => event.y / WHEEL_PIXELS_PER_ROW,
        };
    }
    let rows = accumulated.trunc() as i32;
    if rows != 0 {
        *accumulated -= rows as f32;
        combo.scroll(-rows);
    }
}

type MeasureTextQuery<'w, 's> = Query<
    'w,
    's,
    (&'static ComboSource, &'static mut Text),
    (With<OptionMeasure>, Without<ViewerUiText>),
>;
type MenuPopupQuery<'w, 's> = Query<
    'w,
    's,
    (
        &'static mut Node,
        &'static ViewerUiPanel,
        &'static ComputedNode,
    ),
    Without<OptionMeasure>,
>;

/// Shows the menus' combobox under the key that opened it, sized to its
/// widest option, and fills in its rows; closes it when that key's screen
/// or the key itself is gone.
#[allow(clippy::too_many_arguments)]
pub fn update_menu_combobox(
    mut combo: ResMut<MenuCombobox>,
    pause_menu: Option<Res<PauseMenuState>>,
    windows: Query<&Window, With<PrimaryWindow>>,
    anchors: Query<(&ViewerUiButton, &ComputedNode, &UiGlobalTransform)>,
    measures: Query<(&ComboSource, &ComputedNode), With<OptionMeasure>>,
    mut measure_texts: MeasureTextQuery,
    mut panels: MenuPopupQuery,
    mut texts: Query<(&ViewerUiText, &mut Text), Without<OptionMeasure>>,
    mut keys: Query<(&ViewerUiButton, &mut HudKey), With<ComboRow>>,
) {
    if let Some(owner) = combo.owner() {
        let on_screen = pause_menu
            .as_deref()
            .is_none_or(|pause_menu| owner.on_screen(pause_menu));
        let anchored = anchors
            .iter()
            .any(|(button, node, _)| owner.opened_by(button) && node.size().x > 0.0);
        if !on_screen || !anchored {
            combo.close();
        }
    }
    let open = combo.is_open();
    let anchor = combo.owner().and_then(|owner| {
        anchors
            .iter()
            .find(|(button, ..)| owner.opened_by(button))
            .map(|(_, node, transform)| logical_rect(node, transform))
    });
    let widest = measures
        .iter()
        .find(|(source, _)| **source == ComboSource::Menu)
        .map_or(0.0, |(_, node)| logical_width(node));
    let bounds = windows
        .single()
        .ok()
        .map(|window| combo_bounds(window.resolution.size()));
    for (mut node, panel, computed) in &mut panels {
        match *panel {
            ViewerUiPanel::MenuCombobox => {
                set_if_differs(&mut node.display, display_if(open));
                if let (true, Some(anchor), Some(bounds)) = (open, anchor, bounds) {
                    let width = popup_width(anchor.width(), widest, bounds.width());
                    let height = computed.size().y * computed.inverse_scale_factor();
                    let rect = popup_rect(anchor, Vec2::new(width, height), bounds);
                    set_if_differs(&mut node.width, Val::Px(rect.width()));
                    set_if_differs(&mut node.left, Val::Px(rect.min.x));
                    set_if_differs(&mut node.top, Val::Px(rect.min.y));
                    set_if_differs(&mut node.max_height, Val::Px(bounds.height()));
                }
            }
            ViewerUiPanel::MenuComboOption(row) => {
                set_if_differs(
                    &mut node.display,
                    display_if(open && combo.row_option(row).is_some()),
                );
            }
            ViewerUiPanel::MenuComboOptionInfo(row) => {
                set_if_differs(
                    &mut node.display,
                    display_if(open && combo.row_option(row).is_some_and(has_detail)),
                );
            }
            _ => {}
        }
    }
    if !open {
        return;
    }
    for (source, mut text) in &mut measure_texts {
        if *source == ComboSource::Menu {
            let value = measure_text(combo.options());
            if text.0 != value {
                text.0 = value;
            }
        }
    }
    for (kind, mut text) in &mut texts {
        let value = match *kind {
            ViewerUiText::MenuComboTitle => combo.title_text(),
            ViewerUiText::MenuComboOption(row) => combo
                .row_option(row)
                .map(|option| option.label.clone())
                .unwrap_or_default(),
            _ => continue,
        };
        if text.0 != value {
            text.0 = value;
        }
    }
    for (button, mut key) in &mut keys {
        if let ViewerUiButton::MenuComboOption(row) = *button {
            let selected = combo
                .row_option(row)
                .is_some_and(|option| option.value == combo.selected());
            let next = key.with_selected(selected);
            key.set_if_neq(next);
        }
    }
}

/// Registers the menus' combobox and the popups' tooltip.
pub struct ComboboxPlugin;

impl Plugin for ComboboxPlugin {
    fn build(&self, app: &mut App) {
        app.init_resource::<MenuCombobox>().add_systems(
            Update,
            (
                handle_menu_combobox_input,
                update_menu_combobox,
                update_combo_tip,
            )
                .chain(),
        );
    }
}

// ---------------------------------------------------------------------------
// Menu choice parts
// ---------------------------------------------------------------------------

/// The markers one choice's parts carry in a menu form.
pub(crate) struct ChoiceKeys<'a> {
    /// The key of option or switch `index`.
    pub pick: &'a dyn Fn(usize) -> ViewerUiButton,
    /// The combobox key.
    pub open: ViewerUiButton,
    /// The panel of each part.
    pub part: &'a dyn Fn(FieldPart) -> ViewerUiPanel,
    /// The label of segment `index`.
    pub option_text: &'a dyn Fn(usize) -> ViewerUiText,
    /// The checkbox's label, and the combobox key's value.
    pub choice_text: ViewerUiText,
}

/// The switch, two-segment and combobox parts of a menu choice, each hidden
/// until the form shows it. The well and steppers, which text and numbers
/// share, are their owner's.
pub(crate) fn spawn_choice_parts(controls: &mut ChildSpawnerCommands, keys: &ChoiceKeys) {
    controls
        .spawn((
            Node {
                display: Display::None,
                align_items: AlignItems::Center,
                column_gap: Val::Px(8.0),
                ..default()
            },
            (keys.part)(FieldPart::Check),
        ))
        .with_children(|check| {
            check.spawn((
                Button,
                Node {
                    width: Val::Px(crate::menu_style::TOGGLE_SIZE.x),
                    height: Val::Px(crate::menu_style::TOGGLE_SIZE.y),
                    flex_shrink: 0.0,
                    ..default()
                },
                HudToggle::default(),
                (keys.pick)(0),
            ));
            check.spawn((
                Text::default(),
                MenuText::body(MenuInk::PRIMARY),
                keys.choice_text,
            ));
        });
    controls
        .spawn((
            Node {
                display: Display::None,
                min_width: Val::Px(180.0),
                padding: UiRect::all(Val::Px(3.0)),
                column_gap: Val::Px(2.0),
                ..default()
            },
            HudSegmented::default(),
            (keys.part)(FieldPart::Segments),
        ))
        .with_children(|track| {
            for index in 0..2 {
                track
                    .spawn((
                        Button,
                        Node {
                            flex_grow: 1.0,
                            flex_basis: Val::Px(0.0),
                            height: Val::Px(SMALL_KEY_HEIGHT - 2.0),
                            padding: UiRect::horizontal(Val::Px(10.0)),
                            justify_content: JustifyContent::Center,
                            align_items: AlignItems::Center,
                            overflow: Overflow::clip(),
                            ..default()
                        },
                        HudKey::flat(),
                        (keys.pick)(index),
                    ))
                    .with_child((
                        Text::default(),
                        TextLayout::new_with_no_wrap(),
                        HudKeyLabel,
                        (keys.option_text)(index),
                    ));
            }
        });
    controls
        .spawn((
            Button,
            Node {
                display: Display::None,
                min_width: Val::Px(180.0),
                max_width: Val::Px(360.0),
                height: Val::Px(SMALL_KEY_HEIGHT),
                padding: UiRect::horizontal(Val::Px(12.0)),
                column_gap: Val::Px(8.0),
                justify_content: JustifyContent::SpaceBetween,
                align_items: AlignItems::Center,
                overflow: Overflow::clip(),
                flex_shrink: 0.0,
                ..default()
            },
            HudKey::raised(),
            keys.open,
            (keys.part)(FieldPart::Combo),
        ))
        .with_children(|key| {
            key.spawn(Node {
                flex_grow: 1.0,
                min_width: Val::Px(0.0),
                overflow: Overflow::clip(),
                align_items: AlignItems::Center,
                ..default()
            })
            .with_child((
                Text::default(),
                TextLayout::new_with_no_wrap(),
                HudKeyLabel,
                keys.choice_text,
            ));
            key.spawn((
                ImageNode::new(HudIcon::ChevronDown.handle()),
                Node {
                    width: Val::Px(12.0),
                    height: Val::Px(12.0),
                    flex_shrink: 0.0,
                    ..default()
                },
                HudKeyLabel,
            ));
        });
}

/// Whether a menu key takes presses, and whether it shows as selected.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct KeyState {
    pub enabled: bool,
    pub active: bool,
}

impl KeyState {
    pub(crate) const fn enabled(enabled: bool) -> Self {
        Self {
            enabled,
            active: false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn option(value: &str, label: &str, detail: Option<&str>) -> ControlOption {
        ControlOption {
            value: value.to_owned(),
            label: label.to_owned(),
            detail: detail.map(str::to_owned),
        }
    }

    fn options(count: usize) -> Vec<ControlOption> {
        (0..count)
            .map(|index| option(&format!("v{index}"), &format!("Option {index}"), None))
            .collect()
    }

    fn choice_field(count: usize, saved: &str) -> ConfigField {
        ConfigField {
            id: "pick".to_owned(),
            label: "Pick".to_owned(),
            kind: FieldKind::Choice(options(count)),
            disabled: false,
            submit_on_enter: false,
            saved: ControlValue::Text(saved.to_owned()),
        }
    }

    #[test]
    fn the_form_follows_the_option_count() {
        assert_eq!(choice_form(0, false), ChoiceForm::Unavailable);
        assert_eq!(choice_form(0, true), ChoiceForm::Unavailable);
        assert_eq!(
            choice_form(1, true),
            ChoiceForm::Checkbox { clearable: true }
        );
        assert_eq!(
            choice_form(1, false),
            ChoiceForm::Checkbox { clearable: false }
        );
        assert_eq!(choice_form(2, false), ChoiceForm::Toggle);
        assert_eq!(choice_form(3, false), ChoiceForm::Combobox);
        assert_eq!(choice_form(40, true), ChoiceForm::Combobox);
    }

    #[test]
    fn a_field_shows_exactly_the_parts_its_form_uses() {
        let parts = [
            FieldPart::Well,
            FieldPart::Steps,
            FieldPart::Check,
            FieldPart::Segments,
            FieldPart::Combo,
        ];
        let shown = |form: FieldForm| -> Vec<FieldPart> {
            parts.into_iter().filter(|&part| form.shows(part)).collect()
        };
        assert_eq!(shown(FieldForm::Text), [FieldPart::Well]);
        assert_eq!(
            shown(FieldForm::Number),
            [FieldPart::Well, FieldPart::Steps]
        );
        assert_eq!(shown(FieldForm::Switch), [FieldPart::Check]);
        assert_eq!(
            shown(FieldForm::Choice(ChoiceForm::Unavailable)),
            [FieldPart::Well]
        );
        assert_eq!(
            shown(FieldForm::Choice(ChoiceForm::Checkbox { clearable: false })),
            [FieldPart::Check]
        );
        assert_eq!(
            shown(FieldForm::Choice(ChoiceForm::Toggle)),
            [FieldPart::Segments]
        );
        assert_eq!(
            shown(FieldForm::Choice(ChoiceForm::Combobox)),
            [FieldPart::Combo]
        );
    }

    #[test]
    fn a_clearable_checkbox_turns_its_option_on_and_off() {
        let field = choice_field(1, "");
        assert_eq!(
            field_form(&field),
            FieldForm::Choice(ChoiceForm::Checkbox { clearable: true })
        );
        let empty = ControlValue::Text(String::new());
        let on = choice_press(&field, &empty, 0).unwrap();
        assert_eq!(on, ControlValue::Text("v0".to_owned()));
        assert!(choice_active(&field, &on, 0));
        assert!(!choice_active(&field, &empty, 0));
        assert_eq!(choice_press(&field, &on, 0), Some(empty));
        assert!(choice_key_enabled(&field, 0));
    }

    #[test]
    fn a_required_single_option_shows_checked_and_takes_no_press() {
        let field = choice_field(1, "v0");
        let held = ControlValue::Text("v0".to_owned());
        assert_eq!(
            field_form(&field),
            FieldForm::Choice(ChoiceForm::Checkbox { clearable: false })
        );
        assert_eq!(choice_press(&field, &held, 0), None);
        assert!(choice_active(&field, &held, 0));
        assert!(!choice_key_enabled(&field, 0));
    }

    #[test]
    fn two_options_pick_by_segment_and_more_by_list() {
        let field = choice_field(2, "v0");
        let held = ControlValue::Text("v0".to_owned());
        assert_eq!(
            choice_press(&field, &held, 1),
            Some(ControlValue::Text("v1".to_owned()))
        );
        assert!(choice_active(&field, &held, 0));
        assert!(!choice_active(&field, &held, 1));
        assert_eq!(choice_press(&field, &held, 2), None);
        let field = choice_field(5, "v0");
        assert_eq!(field_form(&field), FieldForm::Choice(ChoiceForm::Combobox));
        assert_eq!(
            choice_press(&field, &held, 4),
            Some(ControlValue::Text("v4".to_owned()))
        );
        let none = choice_field(0, "");
        assert_eq!(choice_press(&none, &held, 0), None);
        assert!(!choice_key_enabled(&none, 0));
    }

    #[test]
    fn a_disabled_field_takes_no_choice_press() {
        let mut field = choice_field(2, "v0");
        field.disabled = true;
        assert!(!choice_key_enabled(&field, 0));
    }

    #[test]
    fn combo_list_filters_scrolls_and_labels_its_range() {
        let options = options(20);
        let mut list = ComboList::default();
        assert_eq!(list.range_label(&options), "1-9 of 20");
        list.scroll(5, &options);
        assert_eq!(list.start(), 5);
        assert_eq!(list.row(&options, 0).unwrap().value, "v5");
        list.scroll(100, &options);
        assert_eq!(list.start(), 11, "stops with the last row at the bottom");
        assert_eq!(list.range_label(&options), "12-20 of 20");
        list.scroll(-100, &options);
        assert_eq!(list.start(), 0);
        assert!(list.row(&options, COMBO_VISIBLE_ROWS).is_none());

        list.scroll(3, &options);
        list.push_char('1');
        assert_eq!(list.start(), 0, "typing returns to the top");
        let labels: Vec<_> = list
            .filtered(&options)
            .iter()
            .map(|option| option.value.as_str())
            .collect();
        assert_eq!(
            labels,
            ["v1", "v10", "v11", "v12", "v13", "v14", "v15", "v16", "v17", "v18", "v19"]
        );
        list.push_char('9');
        assert_eq!(list.filtered(&options).len(), 1);
        list.pop_char();
        list.pop_char();
        // No label holds "v1": these match by value.
        list.push_char('v');
        list.push_char('1');
        assert_eq!(list.filtered(&options).len(), 11, "matches values too");
        list.pop_char();
        list.pop_char();
        assert_eq!(list.filtered(&options).len(), 20);
        assert!(list
            .title("Shape", &options)
            .ends_with("type to filter, scroll to browse"));
        list.push_char('z');
        assert_eq!(list.range_label(&options), "0 of 0");
        assert!(list.title("Shape", &options).ends_with("filter: z_"));
    }

    #[test]
    fn combo_list_centers_the_selection() {
        let options = options(30);
        let mut list = ComboList::default();
        list.center_on(&options, Some("v15"));
        assert_eq!(list.start(), 15 - COMBO_VISIBLE_ROWS / 2);
        list.center_on(&options, Some("v29"));
        assert_eq!(list.start(), 30 - COMBO_VISIBLE_ROWS);
        list.center_on(&options, Some("missing"));
        assert_eq!(list.start(), 0);
    }

    #[test]
    fn the_filter_has_a_length_limit() {
        let mut list = ComboList::default();
        for _ in 0..100 {
            list.push_char('a');
        }
        assert_eq!(list.filter().chars().count(), COMBO_FILTER_MAX_CHARS);
    }

    #[test]
    fn popup_width_fits_the_widest_label_within_the_room() {
        assert_eq!(popup_width(100.0, 50.0, 1000.0), DROPDOWN_MIN_WIDTH);
        assert_eq!(popup_width(400.0, 50.0, 1000.0), 400.0);
        assert_eq!(popup_width(100.0, 300.0, 1000.0), 300.0 + COMBO_ROW_CHROME);
        assert_eq!(popup_width(100.0, 3000.0, 900.0), 900.0);
        assert_eq!(
            popup_width(100.0, 50.0, 200.0),
            200.0,
            "never wider than the room"
        );
    }

    #[test]
    fn trigger_width_tracks_the_widest_label_within_its_container() {
        assert_eq!(trigger_min_width(10.0, 500.0), TRIGGER_MIN_WIDTH);
        assert_eq!(trigger_min_width(120.0, 500.0), 120.0 + TRIGGER_CHROME);
        assert_eq!(trigger_min_width(900.0, 500.0), 500.0);
        assert_eq!(trigger_min_width(900.0, 40.0), TRIGGER_MIN_WIDTH);
    }

    #[test]
    fn a_popup_opens_below_shifts_left_and_flips_above_when_only_that_fits() {
        let bounds = Rect::new(18.0, 18.0, 1262.0, 600.0);
        let anchor = Rect::new(100.0, 100.0, 220.0, 128.0);
        let below = popup_rect(anchor, Vec2::new(300.0, 200.0), bounds);
        assert_eq!(below.min, Vec2::new(100.0, 128.0 + DROPDOWN_GAP));
        assert_eq!(below.width(), 300.0);

        let near_right = Rect::new(1100.0, 100.0, 1220.0, 128.0);
        let shifted = popup_rect(near_right, Vec2::new(300.0, 200.0), bounds);
        assert_eq!(shifted.max.x, bounds.max.x);

        let near_bottom = Rect::new(100.0, 500.0, 220.0, 528.0);
        let above = popup_rect(near_bottom, Vec2::new(300.0, 200.0), bounds);
        assert_eq!(above.max.y, 500.0 - DROPDOWN_GAP);

        let huge = popup_rect(near_bottom, Vec2::new(5000.0, 5000.0), bounds);
        assert!(huge.min.x >= bounds.min.x && huge.max.x <= bounds.max.x);
        assert!(huge.min.y >= bounds.min.y);
    }

    #[test]
    fn a_tip_sits_right_of_the_popup_and_flips_left_at_the_frame_edge() {
        let bounds = Rect::new(18.0, 18.0, 1262.0, 600.0);
        let popup = Rect::new(100.0, 100.0, 400.0, 400.0);
        let row = Rect::new(108.0, 160.0, 392.0, 188.0);
        let tip = Vec2::new(240.0, 60.0);
        let right = tip_rect(popup, row, tip, bounds);
        assert_eq!(right.min, Vec2::new(400.0 + TIP_GAP, 160.0));
        assert_eq!(right.size(), tip);

        let popup = Rect::new(900.0, 100.0, 1200.0, 400.0);
        let row = Rect::new(908.0, 160.0, 1192.0, 188.0);
        let left = tip_rect(popup, row, tip, bounds);
        assert_eq!(left.max.x, 900.0 - TIP_GAP);

        let low_row = Rect::new(908.0, 580.0, 1192.0, 608.0);
        let clamped = tip_rect(popup, low_row, tip, bounds);
        assert_eq!(clamped.max.y, bounds.max.y, "kept above the dock");

        let wide = Rect::new(20.0, 100.0, 1250.0, 400.0);
        let squeezed = tip_rect(wide, row, tip, bounds);
        assert!(squeezed.min.x >= bounds.min.x && squeezed.max.x <= bounds.max.x);
    }

    #[test]
    fn combo_bounds_stay_inside_the_frame_and_above_the_dock() {
        let window = Vec2::new(1920.0, 1080.0);
        let bounds = combo_bounds(window);
        let frame = hud_safe_frame(window);
        assert_eq!(bounds.min.x, frame.min.x + HUD_INSET);
        assert_eq!(bounds.max.x, frame.max.x - HUD_INSET);
        assert_eq!(bounds.max.y, hud_dock_rect(window).min.y - HUD_GAP);
        let tiny = combo_bounds(Vec2::new(10.0, 10.0));
        assert!(tiny.width() >= 0.0 && tiny.height() >= 0.0);
    }

    #[test]
    fn a_tip_shows_a_cut_label_and_any_description() {
        let plain = option("a", "Sphere", None);
        assert_eq!(tip_content(&plain, false), None);
        assert_eq!(
            tip_content(&plain, true),
            Some(("Sphere".to_owned(), String::new()))
        );
        let described = option("a", "Sphere", Some("Fibonacci lattice on a sphere"));
        assert_eq!(
            tip_content(&described, false),
            Some((String::new(), "Fibonacci lattice on a sphere".to_owned()))
        );
        assert_eq!(tip_content(&option("a", "A", Some("  ")), false), None);
        assert!(has_detail(&described) && !has_detail(&plain));
    }

    #[test]
    fn the_menu_combobox_opens_picks_and_closes() {
        let mut combo = MenuCombobox::default();
        assert!(!combo.is_open());
        combo.toggle(ComboOwner::SourceField(2), "Shape", options(12), "v10");
        assert!(combo.is_open());
        assert_eq!(combo.owner(), Some(ComboOwner::SourceField(2)));
        assert_eq!(combo.list().start(), 12 - COMBO_VISIBLE_ROWS);
        combo.push_char('1');
        assert_eq!(combo.row_option(0).unwrap().value, "v1");
        assert_eq!(
            combo.pick(1),
            Some((ComboOwner::SourceField(2), "v10".to_owned()))
        );
        assert!(!combo.is_open());
        assert_eq!(combo.list().filter(), "", "closing resets the filter");

        combo.toggle(ComboOwner::SourceType, "Type", options(3), "v0");
        combo.toggle(ComboOwner::SourceType, "Type", options(3), "v0");
        assert!(!combo.is_open(), "the same key closes it again");
        combo.toggle(ComboOwner::PluginField(0), "Mode", options(3), "v0");
        combo.toggle(ComboOwner::PluginField(1), "Mode", options(3), "v0");
        assert_eq!(combo.owner(), Some(ComboOwner::PluginField(1)));
        combo.close();
        assert_eq!(combo.pick(0), None);
        combo.push_char('x');
        assert_eq!(combo.list().filter(), "", "a closed list takes no typing");
    }

    #[test]
    fn the_measure_text_holds_every_label_on_its_own_line() {
        assert_eq!(measure_text(&options(3)), "Option 0\nOption 1\nOption 2");
        assert_eq!(measure_text(&[]), "");
    }
}

#[cfg(test)]
mod tip_tests {
    use super::*;
    use bevy::time::TimeUpdateStrategy;
    use std::time::Duration;

    fn tip_app() -> App {
        let mut app = App::new();
        app.add_plugins(MinimalPlugins)
            .insert_resource(TimeUpdateStrategy::ManualDuration(Duration::from_millis(
                50,
            )))
            .init_resource::<MenuCombobox>()
            .add_systems(Update, update_combo_tip);
        let world = app.world_mut();
        world.spawn((
            Window {
                resolution: (1280, 720).into(),
                ..default()
            },
            PrimaryWindow,
        ));
        let row = ComboRow {
            source: ComboSource::Menu,
            row: 0,
        };
        world.spawn((ComboPopup(ComboSource::Menu), Node::default()));
        world.spawn((row, Interaction::None, Node::default()));
        world.spawn((ComboRowViewport(row), Node::default()));
        world.spawn((ComboRowLabel(row), Node::default()));
        world
            .commands()
            .spawn(Node::default())
            .with_children(spawn_combo_tip);
        world.flush();
        world.resource_mut::<MenuCombobox>().toggle(
            ComboOwner::SourceType,
            "Type",
            vec![
                ControlOption {
                    value: "a".to_owned(),
                    label: "Alpha".to_owned(),
                    detail: Some("The first type".to_owned()),
                },
                ControlOption {
                    value: "b".to_owned(),
                    label: "Beta".to_owned(),
                    detail: None,
                },
                ControlOption {
                    value: "c".to_owned(),
                    label: "Gamma".to_owned(),
                    detail: None,
                },
            ],
            "a",
        );
        app.update();
        app
    }

    fn hover(app: &mut App, interaction: Interaction) {
        let world = app.world_mut();
        let mut rows = world.query::<&mut Interaction>();
        for mut row in rows.iter_mut(world) {
            *row = interaction;
        }
    }

    fn tip(app: &mut App) -> (Display, String) {
        let world = app.world_mut();
        let display = world
            .query_filtered::<&Node, With<ComboTip>>()
            .single(world)
            .unwrap()
            .display;
        let body = world
            .query::<(&ComboTipText, &Text)>()
            .iter(world)
            .find(|(part, _)| **part == ComboTipText::Body)
            .map(|(_, text)| text.0.clone())
            .unwrap();
        (display, body)
    }

    #[test]
    fn a_tip_shows_after_the_dwell_and_hides_when_the_list_changes() {
        let mut app = tip_app();
        hover(&mut app, Interaction::Hovered);
        app.update();
        assert_eq!(tip(&mut app).0, Display::None, "not before the dwell");
        for _ in 0..8 {
            app.update();
        }
        assert_eq!(tip(&mut app), (Display::Flex, "The first type".to_owned()));

        // Filtering moves another option under the pointer: the dwell starts
        // over, and an option with nothing to say shows no tip.
        app.world_mut()
            .resource_mut::<MenuCombobox>()
            .push_char('e');
        app.update();
        assert_eq!(tip(&mut app).0, Display::None);

        app.world_mut().resource_mut::<MenuCombobox>().pop_char();
        for _ in 0..9 {
            app.update();
        }
        assert_eq!(tip(&mut app).0, Display::Flex);
        hover(&mut app, Interaction::None);
        app.update();
        assert_eq!(tip(&mut app).0, Display::None, "hides when hover leaves");

        hover(&mut app, Interaction::Hovered);
        for _ in 0..9 {
            app.update();
        }
        assert_eq!(tip(&mut app).0, Display::Flex);
        app.world_mut().resource_mut::<MenuCombobox>().close();
        app.update();
        assert_eq!(tip(&mut app).0, Display::None, "hides when the list closes");
    }
}
