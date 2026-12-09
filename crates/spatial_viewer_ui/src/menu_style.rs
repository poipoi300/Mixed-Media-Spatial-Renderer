//! Themed building blocks for the pause menu, its pages, the start overlay
//! and the context menu: chassis panels over a scrim, engraved headers,
//! trays, wells, keys, toggles and dot-matrix sliders. Every color comes
//! from [`HudTheme`], so a theme change restyles them all.
//!
//! The helpers only change how things look. Each keeps the marker
//! components and `Interaction` nodes the menus' systems look up, and the
//! existing color systems drive key selection and disabled state through
//! [`ButtonFace`](crate::ButtonFace).

use bevy::input::mouse::{MouseScrollUnit, MouseWheel};
use bevy::prelude::*;
use bevy::ui::{FocusPolicy, RelativeCursorPosition, UiSystems};
use spatial_theme::Theme;

use crate::hud_frame::{HUD_DOCK_HEIGHT, HUD_GAP, HUD_INSET};
use crate::hud_style::{
    chassis_drop_shadow, ui_color, Chassis, Corner, DotMatrix, EngravedLabel, GrilleSlot, HudFonts,
    HudIcon, HudInteraction, HudKey, HudKeyLabel, HudLayoutSystems, HudSegmented, HudTheme,
    HudToggle, LabelInk, LampTone, StatusLamp, TextRole, MATRIX_PAD, NEEDLE_OVERHANG_PX,
};
use crate::{PauseMenuState, PauseScreen, Step, ViewerUiButton, ViewerUiPanel, ViewerUiText};

/// Opacity of the scrim over the scene behind an open menu.
const SCRIM_ALPHA: f32 = 0.6;
/// Height of a menu key.
pub(crate) const MENU_KEY_HEIGHT: f32 = 30.0;
/// Height of a small key inside a row, such as a stepper or remove key.
pub(crate) const SMALL_KEY_HEIGHT: f32 = 24.0;
/// Height of a well row listing one item.
pub(crate) const WELL_ROW_HEIGHT: f32 = 32.0;
/// Height of a slider's display glass.
const SLIDER_GLASS_HEIGHT: f32 = 20.0;
/// A toggle switch's size.
pub(crate) const TOGGLE_SIZE: Vec2 = Vec2::new(38.0, 20.0);
/// Gap between the parts of a panel.
pub(crate) const PANEL_GAP: f32 = 10.0;
/// Room the menus leave around them: the dock stays above the scrim, so
/// its Menu key can close the menu, and the menus stop short of it.
pub(crate) const MENU_AREA_PADDING: UiRect = UiRect {
    left: Val::Px(HUD_INSET),
    right: Val::Px(HUD_INSET),
    top: Val::Px(HUD_INSET),
    bottom: Val::Px(HUD_INSET + HUD_DOCK_HEIGHT + HUD_GAP),
};

/// Restyles the menus' text, scrims and sliders.
pub struct MenuStylePlugin;

impl Plugin for MenuStylePlugin {
    fn build(&self, app: &mut App) {
        app.add_systems(Update, scroll_menu_bodies).add_systems(
            PostUpdate,
            (style_menu_text, style_scrims, sync_menu_sliders)
                .before(HudLayoutSystems)
                .before(UiSystems::Prepare),
        );
    }
}

/// Where a menu text's color comes from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum MenuInk {
    /// One of the engraved label inks.
    Label(LabelInk),
    /// The dot-matrix readout color, for values.
    Readout,
    /// The selection gold, for bound inputs.
    Highlight,
    /// The error status color.
    Error,
}

impl MenuInk {
    pub(crate) const PRIMARY: Self = Self::Label(LabelInk::Primary);
    pub(crate) const SECONDARY: Self = Self::Label(LabelInk::Secondary);
    pub(crate) const MUTED: Self = Self::Label(LabelInk::Muted);

    /// The color under `theme`.
    pub(crate) fn color(self, theme: &Theme) -> Color {
        ui_color(match self {
            Self::Label(ink) => ink.color(theme),
            Self::Readout => theme.meter.matrix.readout,
            Self::Highlight => theme.search.highlight,
            Self::Error => theme.status.error,
        })
    }
}

/// A text node whose font follows its role under the theme, and whose color
/// follows `ink` when it has one. Text another system colors takes no ink.
#[derive(Component, Clone, Copy, Debug, PartialEq, Eq)]
#[require(Text)]
pub(crate) struct MenuText {
    pub(crate) role: TextRole,
    pub(crate) ink: Option<MenuInk>,
}

impl MenuText {
    pub(crate) const fn new(role: TextRole, ink: MenuInk) -> Self {
        Self {
            role,
            ink: Some(ink),
        }
    }

    /// Body text in `ink`.
    pub(crate) const fn body(ink: MenuInk) -> Self {
        Self::new(TextRole::Body, ink)
    }

    /// Text whose color another system sets.
    pub(crate) const fn font_only(role: TextRole) -> Self {
        Self { role, ink: None }
    }
}

fn style_menu_text(
    theme: Res<HudTheme>,
    fonts: Res<HudFonts>,
    mut texts: Query<(Ref<MenuText>, &mut TextFont, &mut TextColor)>,
) {
    for (spec, mut font, mut color) in &mut texts {
        if !theme.is_changed() && !spec.is_changed() {
            continue;
        }
        font.set_if_neq(fonts.text_font(&theme, spec.role));
        if let Some(ink) = spec.ink {
            color.set_if_neq(TextColor(ink.color(&theme)));
        }
    }
}

/// A full-window backdrop that dims the scene behind a menu.
#[derive(Component, Clone, Copy, Debug, Default)]
#[require(Node)]
pub(crate) struct MenuScrim;

fn style_scrims(theme: Res<HudTheme>, mut scrims: Query<(Ref<MenuScrim>, &mut BackgroundColor)>) {
    for (scrim, mut color) in &mut scrims {
        if theme.is_changed() || scrim.is_added() {
            let shade = theme.void.background.bottom.with_alpha(SCRIM_ALPHA);
            color.set_if_neq(BackgroundColor(ui_color(shade)));
        }
    }
}

/// The node of a menu chassis panel: centered content, a column of parts.
pub(crate) fn panel_node(width: f32) -> Node {
    Node {
        display: Display::None,
        width: Val::Px(width),
        max_width: Val::Percent(100.0),
        max_height: Val::Percent(100.0),
        padding: UiRect::new(Val::Px(16.0), Val::Px(16.0), Val::Px(12.0), Val::Px(16.0)),
        flex_direction: FlexDirection::Column,
        row_gap: Val::Px(PANEL_GAP),
        ..default()
    }
}

/// A pause-menu screen: a chassis panel, hidden until its screen shows. It
/// blocks the pointer so no click reaches the scene behind it.
pub(crate) type MenuPanel = (
    Node,
    Chassis,
    BoxShadow,
    ViewerUiPanel,
    Interaction,
    FocusPolicy,
);

pub(crate) fn menu_chassis(panel: ViewerUiPanel, width: f32) -> MenuPanel {
    (
        panel_node(width),
        Chassis::panel().with_chamfers(&[Corner::TopRight, Corner::BottomLeft]),
        chassis_drop_shadow(),
        panel,
        Interaction::default(),
        FocusPolicy::Block,
    )
}

/// A panel header: a lit lamp, the engraved title, the speaker grille and
/// any header keys at the right.
pub(crate) fn spawn_menu_head(
    parent: &mut ChildSpawnerCommands,
    title: &str,
    keys: &[(ViewerUiButton, &str)],
) {
    parent
        .spawn(Node {
            width: Val::Percent(100.0),
            min_height: Val::Px(26.0),
            align_items: AlignItems::Center,
            column_gap: Val::Px(10.0),
            padding: UiRect::left(Val::Px(2.0)),
            flex_shrink: 0.0,
            ..default()
        })
        .with_children(|head| {
            head.spawn((
                Node {
                    width: Val::Px(5.0),
                    height: Val::Px(5.0),
                    flex_shrink: 0.0,
                    ..default()
                },
                StatusLamp {
                    tone: LampTone::Hardware,
                    lit: true,
                },
            ));
            head.spawn(EngravedLabel::new(title).with_ink(LabelInk::Primary));
            head.spawn((
                Node {
                    flex_grow: 1.0,
                    height: Val::Px(12.0),
                    margin: UiRect::right(Val::Px(if keys.is_empty() { 30.0 } else { 4.0 })),
                    ..default()
                },
                GrilleSlot { edge_fade: 0.15 },
            ));
            for (action, label) in keys {
                spawn_key(
                    head,
                    HudKey::flat(),
                    Node {
                        width: Val::Px(SMALL_KEY_HEIGHT + 4.0),
                        height: Val::Px(SMALL_KEY_HEIGHT),
                        flex_shrink: 0.0,
                        ..key_node()
                    },
                    *action,
                    Text::new(*label),
                );
            }
        });
}

/// Pixels one line of a mouse wheel scrolls a menu body.
const WHEEL_LINE_PIXELS: f32 = 28.0;
/// Width of a menu body's scroll thumb.
const SCROLL_THUMB_WIDTH: f32 = 4.0;

/// The part of a pause screen between its header and its footer, which
/// scrolls when the screen is taller than the room above the dock; the
/// header and footer keep their size.
#[derive(Component, Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct MenuScrollBody(pub(crate) PauseScreen);

/// Everything a [`MenuScrollBody`] holds, as tall as all of it.
#[derive(Component, Clone, Copy, Debug, Default)]
struct MenuScrollContent;

/// Shows which part of a menu body is in view, while it scrolls.
#[derive(Component, Clone, Copy, Debug, PartialEq, Eq)]
enum MenuScrollBar {
    Track,
    Thumb,
}

/// The scrolling body of the pause screen `screen`, filled by `content`.
pub(crate) fn spawn_menu_body(
    panel: &mut ChildSpawnerCommands,
    screen: PauseScreen,
    content: impl FnOnce(&mut ChildSpawnerCommands),
) {
    panel
        .spawn(Node {
            width: Val::Percent(100.0),
            flex_shrink: 1.0,
            min_height: Val::Px(0.0),
            column_gap: Val::Px(6.0),
            ..default()
        })
        .with_children(|frame| {
            frame
                .spawn((
                    Node {
                        flex_grow: 1.0,
                        min_width: Val::Px(0.0),
                        flex_direction: FlexDirection::Column,
                        overflow: Overflow::scroll_y(),
                        ..default()
                    },
                    ScrollPosition::default(),
                    MenuScrollBody(screen),
                ))
                .with_children(|viewport| {
                    viewport
                        .spawn((
                            Node {
                                width: Val::Percent(100.0),
                                flex_shrink: 0.0,
                                flex_direction: FlexDirection::Column,
                                row_gap: Val::Px(PANEL_GAP),
                                ..default()
                            },
                            MenuScrollContent,
                        ))
                        .with_children(content);
                });
            frame
                .spawn((
                    Node {
                        display: Display::None,
                        width: Val::Px(SCROLL_THUMB_WIDTH),
                        flex_shrink: 0.0,
                        ..default()
                    },
                    Chassis::well().with_radius(SCROLL_THUMB_WIDTH * 0.5),
                    MenuScrollBar::Track,
                ))
                .with_child((
                    Node {
                        position_type: PositionType::Absolute,
                        width: Val::Percent(100.0),
                        ..default()
                    },
                    Chassis::raised().with_radius(SCROLL_THUMB_WIDTH * 0.5),
                    MenuScrollBar::Thumb,
                ));
        });
}

type MenuBodyQuery<'w, 's> = Query<
    'w,
    's,
    (
        &'static MenuScrollBody,
        &'static ComputedNode,
        &'static mut ScrollPosition,
        &'static Children,
        &'static ChildOf,
    ),
>;

type MenuScrollBarQuery<'w, 's> = Query<
    'w,
    's,
    (
        &'static MenuScrollBar,
        &'static mut Node,
        Option<&'static Children>,
    ),
    Without<MenuScrollContent>,
>;

/// Scrolls the shown pause screen's body with the mouse wheel, sets its
/// thumb over the part in view, and returns hidden bodies to the top.
fn scroll_menu_bodies(
    mut wheel: MessageReader<MouseWheel>,
    pause_menu: Res<PauseMenuState>,
    combo: Option<Res<crate::choice_control::MenuCombobox>>,
    mut bodies: MenuBodyQuery,
    contents: Query<&ComputedNode, With<MenuScrollContent>>,
    frames: Query<&Children>,
    mut bars: MenuScrollBarQuery,
) {
    let pixels: f32 = wheel
        .read()
        .map(|event| match event.unit {
            MouseScrollUnit::Line => event.y * WHEEL_LINE_PIXELS,
            MouseScrollUnit::Pixel => event.y,
        })
        .sum();
    // An open combobox owns the wheel, so its key stays put under it.
    let pixels = if combo.is_some_and(|combo| combo.is_open()) {
        0.0
    } else {
        pixels
    };
    for (body, viewport, mut scroll, children, frame) in &mut bodies {
        let shown = pause_menu.paused && pause_menu.screen == body.0;
        let Some(content) = children.iter().find_map(|child| contents.get(child).ok()) else {
            continue;
        };
        let scale = viewport.inverse_scale_factor();
        let view = viewport.size().y * scale;
        let full = content.size().y * scale;
        let max_offset = (full - view).max(0.0);
        let offset = if shown {
            (scroll.y - pixels).clamp(0.0, max_offset)
        } else {
            0.0
        };
        if scroll.y != offset {
            scroll.y = offset;
        }
        let Ok(siblings) = frames.get(frame.parent()) else {
            continue;
        };
        for sibling in siblings.iter() {
            let Ok((MenuScrollBar::Track, mut track, thumbs)) = bars.get_mut(sibling) else {
                continue;
            };
            let display = crate::display_if(max_offset > 0.5);
            if track.display != display {
                track.display = display;
            }
            let Some(thumb) = thumbs.and_then(|thumbs| thumbs.first().copied()) else {
                continue;
            };
            if let Ok((_, mut thumb, _)) = bars.get_mut(thumb) {
                let (top, height) = if full > 0.0 {
                    (offset / full, view / full)
                } else {
                    (0.0, 1.0)
                };
                let (top, height) = (Val::Percent(top * 100.0), Val::Percent(height * 100.0));
                if thumb.top != top || thumb.height != height {
                    thumb.top = top;
                    thumb.height = height;
                }
            }
        }
    }
}

/// A recessed section tray with an engraved heading.
pub(crate) fn spawn_tray<'a>(
    parent: &'a mut ChildSpawnerCommands,
    heading: Option<&str>,
) -> EntityCommands<'a> {
    let mut tray = parent.spawn((
        Node {
            width: Val::Percent(100.0),
            flex_direction: FlexDirection::Column,
            padding: UiRect::all(Val::Px(12.0)),
            row_gap: Val::Px(8.0),
            ..default()
        },
        Chassis::tray(),
    ));
    if let Some(heading) = heading {
        tray.with_child(EngravedLabel::new(heading).with_ink(LabelInk::Header));
    }
    tray
}

/// The node every key starts from: its label centered.
pub(crate) fn key_node() -> Node {
    Node {
        height: Val::Px(MENU_KEY_HEIGHT),
        padding: UiRect::horizontal(Val::Px(12.0)),
        column_gap: Val::Px(7.0),
        justify_content: JustifyContent::Center,
        align_items: AlignItems::Center,
        overflow: Overflow::clip(),
        // Clipped, so flex layout would otherwise squash it to nothing
        // when its panel runs out of room.
        flex_shrink: 0.0,
        ..default()
    }
}

/// A key button carrying `marker`, labelled by the text bundle `label`,
/// which takes the key's ink and font.
pub(crate) fn spawn_key(
    parent: &mut ChildSpawnerCommands,
    key: HudKey,
    node: Node,
    marker: impl Bundle,
    label: impl Bundle,
) -> Entity {
    parent
        .spawn((Button, node, key, marker))
        .with_child((label, HudKeyLabel))
        .id()
}

/// A full-width raised menu key.
pub(crate) fn spawn_menu_key(
    parent: &mut ChildSpawnerCommands,
    action: ViewerUiButton,
    label: &str,
) {
    spawn_key(
        parent,
        HudKey::raised(),
        Node {
            width: Val::Percent(100.0),
            ..key_node()
        },
        action,
        Text::new(label),
    );
}

/// How a row of keys sits.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum KeyRow {
    /// Flat keys in a recessed track, for picking one of several.
    Segmented,
    /// Raised keys side by side, for separate actions.
    Raised,
}

/// A row of keys sharing the width.
pub(crate) fn spawn_key_row(
    parent: &mut ChildSpawnerCommands,
    keys: &[(ViewerUiButton, &str)],
    style: KeyRow,
) {
    let (key, height) = match style {
        KeyRow::Segmented => (HudKey::flat(), MENU_KEY_HEIGHT - 6.0),
        KeyRow::Raised => (HudKey::raised(), MENU_KEY_HEIGHT),
    };
    let segmented = style == KeyRow::Segmented;
    let mut row = parent.spawn(Node {
        width: Val::Percent(100.0),
        flex_shrink: 0.0,
        padding: UiRect::all(Val::Px(if segmented { 3.0 } else { 0.0 })),
        column_gap: Val::Px(if segmented { 2.0 } else { 8.0 }),
        ..default()
    });
    if segmented {
        // Only the track: these keys are not segments, so the color
        // systems, not a press, decide which one shows as selected.
        row.insert(HudSegmented::default());
    }
    row.with_children(|row| {
        for (action, label) in keys {
            spawn_key(
                row,
                key,
                Node {
                    flex_grow: 1.0,
                    flex_basis: Val::Px(0.0),
                    height: Val::Px(height),
                    padding: UiRect::horizontal(Val::Px(8.0)),
                    ..key_node()
                },
                *action,
                Text::new(*label),
            );
        }
    });
}

/// A labelled on/off switch. The switch is the button; `mark` stays as a
/// hidden text so the systems that write it find it.
pub(crate) fn spawn_toggle_row(
    parent: &mut ChildSpawnerCommands,
    action: ViewerUiButton,
    mark: ViewerUiText,
    label: &str,
    label_bundle: impl Bundle,
) {
    parent
        .spawn(Node {
            width: Val::Percent(100.0),
            min_height: Val::Px(26.0),
            align_items: AlignItems::Center,
            justify_content: JustifyContent::SpaceBetween,
            column_gap: Val::Px(12.0),
            ..default()
        })
        .with_children(|row| {
            row.spawn((
                Text::new(label),
                MenuText::body(MenuInk::PRIMARY),
                Node {
                    flex_shrink: 1.0,
                    ..default()
                },
                label_bundle,
            ));
            row.spawn((
                Button,
                Node {
                    width: Val::Px(TOGGLE_SIZE.x),
                    height: Val::Px(TOGGLE_SIZE.y),
                    flex_shrink: 0.0,
                    ..default()
                },
                HudToggle::default(),
                action,
            ))
            .with_child((
                Text::default(),
                Node {
                    display: Display::None,
                    ..default()
                },
                mark,
            ));
        });
}

/// Body text written by the system that owns `kind`.
pub(crate) fn spawn_menu_text(parent: &mut ChildSpawnerCommands, kind: ViewerUiText, ink: MenuInk) {
    parent.spawn((Text::default(), MenuText::body(ink), kind));
}

/// A sunken well row listing one item, hidden until its item exists.
pub(crate) fn well_row(marker: impl Bundle) -> impl Bundle {
    (
        Node {
            display: Display::None,
            width: Val::Percent(100.0),
            min_height: Val::Px(WELL_ROW_HEIGHT),
            align_items: AlignItems::Center,
            justify_content: JustifyContent::SpaceBetween,
            column_gap: Val::Px(8.0),
            padding: UiRect::new(Val::Px(12.0), Val::Px(4.0), Val::Px(3.0), Val::Px(3.0)),
            ..default()
        },
        Chassis::well(),
        marker,
    )
}

/// A 16-pixel chevron icon for a pager key: left to go back a page, right
/// to go forward.
pub(crate) fn chevron(step: Step) -> (ImageNode, Node) {
    let icon = match step {
        Step::Lower => HudIcon::ChevronLeft,
        Step::Higher => HudIcon::ChevronRight,
    };
    (
        ImageNode::new(icon.handle()),
        Node {
            width: Val::Px(16.0),
            height: Val::Px(16.0),
            ..default()
        },
    )
}

/// A small square raised key, such as a stepper or a remove key.
pub(crate) fn spawn_small_key(
    parent: &mut ChildSpawnerCommands,
    action: ViewerUiButton,
    label: impl Into<String>,
) {
    spawn_small_key_content(parent, action, Text::new(label));
}

pub(crate) fn spawn_small_key_content(
    parent: &mut ChildSpawnerCommands,
    action: ViewerUiButton,
    label: impl Bundle,
) {
    spawn_key(
        parent,
        HudKey::raised(),
        Node {
            min_width: Val::Px(SMALL_KEY_HEIGHT + 6.0),
            height: Val::Px(SMALL_KEY_HEIGHT),
            padding: UiRect::horizontal(Val::Px(8.0)),
            flex_shrink: 0.0,
            ..key_node()
        },
        action,
        label,
    );
}

/// The button of a dot-matrix slider. Its rect is the LED area, so the
/// pointer's position across it is the value the slider shows there.
#[derive(Component, Clone, Copy, Debug, Default, PartialEq, Eq)]
#[require(Node)]
pub(crate) struct MenuSlider {
    /// Takes no input: the display dims and shows no hover.
    pub(crate) disabled: bool,
}

/// How far a disabled slider's display fades into the tray behind it,
/// matching the opacity disabled keys and switches take.
const DISABLED_SLIDER_FADE: f32 = 0.45;

/// Covers a disabled slider's display with the tray color, dimming it.
#[derive(Component, Clone, Copy, Debug, Default)]
struct SliderCover;

/// The LED display of a [`MenuSlider`].
#[derive(Component, Clone, Copy, Debug, Default)]
struct SliderDisplay;

/// The hidden node whose width the settings systems set to the slider's
/// value, as a percentage; the display shows that value.
#[derive(Component, Clone, Copy, Debug, Default)]
struct SliderFill;

/// A setting's value line above a dot-matrix slider. The slider's value
/// comes from `fill`, the node the setting's system sizes to it.
pub(crate) fn spawn_slider(
    parent: &mut ChildSpawnerCommands,
    summary: ViewerUiText,
    slider: ViewerUiButton,
    fill: ViewerUiPanel,
) {
    parent
        .spawn(Node {
            width: Val::Percent(100.0),
            flex_direction: FlexDirection::Column,
            row_gap: Val::Px(6.0 - NEEDLE_OVERHANG_PX),
            ..default()
        })
        .with_children(|column| {
            column.spawn((
                Text::default(),
                MenuText::new(TextRole::Control, MenuInk::SECONDARY),
                summary,
            ));
            column
                .spawn((
                    Button,
                    Node {
                        height: Val::Px(SLIDER_GLASS_HEIGHT + 2.0 * NEEDLE_OVERHANG_PX),
                        margin: UiRect::horizontal(Val::Px(MATRIX_PAD.x)),
                        ..default()
                    },
                    RelativeCursorPosition::default(),
                    MenuSlider::default(),
                    slider,
                ))
                .with_children(|slider| {
                    slider.spawn((
                        Node {
                            position_type: PositionType::Absolute,
                            left: Val::Px(-MATRIX_PAD.x),
                            right: Val::Px(-MATRIX_PAD.x),
                            top: Val::Px(0.0),
                            bottom: Val::Px(0.0),
                            ..default()
                        },
                        DotMatrix::slider(0.0),
                        HudInteraction::default(),
                        SliderDisplay,
                    ));
                    // After the display, so it draws over it.
                    slider.spawn((
                        Node {
                            display: Display::None,
                            position_type: PositionType::Absolute,
                            left: Val::Px(-MATRIX_PAD.x),
                            right: Val::Px(-MATRIX_PAD.x),
                            top: Val::Px(0.0),
                            bottom: Val::Px(0.0),
                            ..default()
                        },
                        SliderCover,
                    ));
                    slider.spawn((
                        Node {
                            display: Display::None,
                            ..default()
                        },
                        SliderFill,
                        fill,
                    ));
                });
        });
}

type SliderDisplayQuery<'w, 's> =
    Query<'w, 's, (&'static mut DotMatrix, &'static mut HudInteraction), With<SliderDisplay>>;

/// Fill nodes a setting resized since the last frame.
type ChangedFillQuery<'w, 's> =
    Query<'w, 's, (&'static Node, &'static ChildOf), (With<SliderFill>, Changed<Node>)>;

/// The covers that dim disabled sliders.
type SliderCoverQuery<'w, 's> = Query<
    'w,
    's,
    (&'static mut Node, &'static mut BackgroundColor),
    (With<SliderCover>, Without<SliderFill>),
>;

/// Show each slider's value and hover on its display, and dim a disabled
/// one, which shows no hover.
fn sync_menu_sliders(
    theme: Res<HudTheme>,
    fills: ChangedFillQuery,
    sliders: Query<(Ref<Interaction>, Ref<MenuSlider>, &Children)>,
    mut displays: SliderDisplayQuery,
    mut covers: SliderCoverQuery,
) {
    for (fill, parent) in &fills {
        let Val::Percent(percent) = fill.width else {
            continue;
        };
        let Ok((_, _, children)) = sliders.get(parent.parent()) else {
            continue;
        };
        for child in children.iter() {
            if let Ok((mut display, _)) = displays.get_mut(child) {
                crate::hud_style::set_slider_fraction(&mut display, percent / 100.0);
            }
        }
    }
    let fade = ui_color(theme.surface.tray.bottom.with_alpha(DISABLED_SLIDER_FADE));
    for (interaction, slider, children) in &sliders {
        if !interaction.is_changed() && !slider.is_changed() && !theme.is_changed() {
            continue;
        }
        let state = if slider.disabled {
            HudInteraction::default()
        } else {
            HudInteraction::from_interaction(*interaction)
        };
        for child in children.iter() {
            if let Ok((_, mut shown)) = displays.get_mut(child) {
                shown.set_if_neq(state);
            }
            if let Ok((mut node, mut color)) = covers.get_mut(child) {
                let display = crate::display_if(slider.disabled);
                if node.display != display {
                    node.display = display;
                }
                color.set_if_neq(BackgroundColor(fade));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hud_style::MatrixFill;

    fn fraction(app: &App, entity: Entity) -> f32 {
        match app.world().get::<DotMatrix>(entity).expect("display").fill {
            MatrixFill::Fraction { fraction, .. } => fraction,
            MatrixFill::Levels(_) => panic!("a slider shows a fraction"),
        }
    }

    /// A slider's entities: the button, its display, fill and cover.
    struct Slider {
        app: App,
        button: Entity,
        display: Entity,
        fill: Entity,
        cover: Entity,
    }

    fn slider() -> Slider {
        let mut app = App::new();
        app.add_plugins(MinimalPlugins)
            .init_resource::<HudTheme>()
            .add_systems(Update, sync_menu_sliders);
        let world = app.world_mut();
        let button = world
            .spawn((MenuSlider::default(), Interaction::default()))
            .id();
        let display = world
            .spawn((
                DotMatrix::slider(0.0),
                HudInteraction::default(),
                SliderDisplay,
                ChildOf(button),
            ))
            .id();
        let cover = world
            .spawn((
                Node {
                    display: Display::None,
                    ..default()
                },
                SliderCover,
                ChildOf(button),
            ))
            .id();
        let fill = world
            .spawn((
                Node {
                    width: Val::Percent(40.0),
                    ..default()
                },
                SliderFill,
                ChildOf(button),
            ))
            .id();
        Slider {
            app,
            button,
            display,
            fill,
            cover,
        }
    }

    impl Slider {
        fn hover(&mut self) {
            *self
                .app
                .world_mut()
                .get_mut::<Interaction>(self.button)
                .expect("slider") = Interaction::Hovered;
        }

        fn set_disabled(&mut self, disabled: bool) {
            *self
                .app
                .world_mut()
                .get_mut::<MenuSlider>(self.button)
                .expect("slider") = MenuSlider { disabled };
        }

        fn hovered(&self) -> bool {
            self.app
                .world()
                .get::<HudInteraction>(self.display)
                .expect("state")
                .engaged()
        }

        fn dimmed(&self) -> bool {
            let world = self.app.world();
            let cover = world.get::<Node>(self.cover).expect("cover");
            let color = world.get::<BackgroundColor>(self.cover).expect("cover");
            cover.display != Display::None && color.0.alpha() > 0.0
        }
    }

    #[test]
    fn a_slider_shows_the_width_its_setting_gives_its_fill() {
        let mut slider = slider();
        slider.app.update();
        assert!((fraction(&slider.app, slider.display) - 0.4).abs() < 1e-6);

        slider
            .app
            .world_mut()
            .get_mut::<Node>(slider.fill)
            .expect("fill")
            .width = Val::Percent(75.0);
        slider.hover();
        slider.app.update();
        assert!((fraction(&slider.app, slider.display) - 0.75).abs() < 1e-6);
        assert!(slider.hovered());
        assert!(!slider.dimmed());
    }

    #[test]
    fn a_disabled_slider_dims_and_shows_no_hover() {
        let mut slider = slider();
        slider.set_disabled(true);
        slider.app.update();
        assert!(slider.dimmed());

        slider.hover();
        slider.app.update();
        assert!(!slider.hovered(), "a disabled slider lit up on hover");
        assert!(slider.dimmed());

        // Enabled again under a pointer that is still there.
        slider.set_disabled(false);
        slider.app.update();
        assert!(slider.hovered());
        assert!(!slider.dimmed());
    }
}
