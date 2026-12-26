//! The controls every menu page and HUD panel is made of, one of each kind.
//!
//! A page says what a control is for, how it shares its row and what marks
//! it. Height, padding, colors and font are set here, so two pages cannot
//! draw the same control differently. Text boxes are in
//! [`text_field_view`](crate::text_field_view), sliders and scrolling bodies
//! in [`menu_style`](crate::menu_style), option lists in
//! [`choice_control`](crate::choice_control).

use bevy::prelude::*;
use bevy::text::TextLayoutInfo;

use crate::control_panel::PanelFill;
use crate::ellipsize::{ellipsize_for_fonts, measure_text_width_with_fonts, EllipsisMode};
use crate::hover_tip::HoverTip;
use crate::hud_style::{
    EngravedLabel, HudFonts, HudIcon, HudKey, HudKeyLabel, HudTheme, HudToggle, LabelInk, TextRole,
};
use crate::menu_style::{MenuInk, MenuText, MENU_KEY_HEIGHT, SMALL_KEY_HEIGHT};
use crate::Step;

// ---------------------------------------------------------------------------
// Keys
// ---------------------------------------------------------------------------

/// How big a key is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum KeySize {
    /// A key on a page's own line, such as Refresh.
    Page,
    /// A key in the catalog panel, beside its other controls.
    Control,
    /// A key in a HUD drawer, a plugin's panel or the menu's page list.
    Drawer,
    /// A key inside a row, beside a value or a name.
    Row,
    /// A key that fills a cell of a table.
    Cell,
}

impl KeySize {
    pub(crate) const fn height(self) -> f32 {
        match self {
            Self::Page => MENU_KEY_HEIGHT,
            Self::Control => 28.0,
            Self::Drawer => 26.0,
            Self::Row => SMALL_KEY_HEIGHT,
            Self::Cell => 22.0,
        }
    }

    const fn padding(self) -> f32 {
        match self {
            Self::Page | Self::Control => 12.0,
            Self::Drawer | Self::Row => 10.0,
            Self::Cell => 6.0,
        }
    }

    /// The node of a key as wide as its label.
    pub(crate) fn node(self) -> Node {
        Node {
            min_width: Val::Px(0.0),
            height: Val::Px(self.height()),
            padding: UiRect::horizontal(Val::Px(self.padding())),
            column_gap: Val::Px(6.0),
            justify_content: JustifyContent::Center,
            align_items: AlignItems::Center,
            overflow: Overflow::clip(),
            flex_shrink: 0.0,
            ..default()
        }
    }

    /// The node of a square key holding one glyph or icon.
    pub(crate) fn square(self) -> Node {
        Node {
            width: Val::Px(self.height()),
            padding: UiRect::ZERO,
            ..self.node()
        }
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
    spawn_readout_key(parent, key, node, marker, (label, HudKeyLabel))
}

/// A key showing something its page keeps current, such as a binding, in the
/// font and ink the page gives `readout`.
pub(crate) fn spawn_readout_key(
    parent: &mut ChildSpawnerCommands,
    key: HudKey,
    node: Node,
    marker: impl Bundle,
    readout: impl Bundle,
) -> Entity {
    spawn_key_with(parent, key, node, marker, |key| {
        key.spawn(readout);
    })
}

/// A key holding several parts, such as the line of a row that opens.
pub(crate) fn spawn_key_with(
    parent: &mut ChildSpawnerCommands,
    key: HudKey,
    node: Node,
    marker: impl Bundle,
    parts: impl FnOnce(&mut ChildSpawnerCommands),
) -> Entity {
    parent
        .spawn((Button, node, key, marker))
        .with_children(parts)
        .id()
}

/// The − and + keys that step a number.
pub(crate) fn spawn_step_keys<M: Bundle>(
    parent: &mut ChildSpawnerCommands,
    marker: impl Fn(Step) -> M,
) {
    for (step, glyph) in [(Step::Lower, "\u{2212}"), (Step::Higher, "+")] {
        parent
            .spawn((
                Button,
                KeySize::Row.square(),
                HudKey::raised(),
                marker(step),
            ))
            .with_child((Text::new(glyph), HudKeyLabel));
    }
}

// ---------------------------------------------------------------------------
// Text
// ---------------------------------------------------------------------------

/// Widths are added up letter by letter, and a font draws some pairs closer.
/// A text over its room by no more than this is drawn whole first, and cut if
/// that shows it to be too wide.
const KERNING_SLACK: f32 = 1.02;

/// Cuts a line of text with an ellipsis where its room ends. Whoever writes
/// the text writes all of it.
#[derive(Component, Clone, Debug)]
pub(crate) struct FitText {
    role: TextRole,
    room: TextRoom,
    /// The text as written, and what is shown of it.
    whole: String,
    shown: String,
    /// The room it was last fitted to.
    room_px: f32,
    /// Drawn whole, it turned out wider than its room.
    is_too_wide: bool,
}

/// How wide a [`FitText`] may get.
#[derive(Clone, Copy, Debug)]
enum TextRoom {
    /// Its own node, which the layout sizes without regard to the text.
    Node,
    /// The node `levels` above it, less `reserved` pixels for what is beside.
    Ancestor { levels: usize, reserved: f32 },
}

impl FitText {
    /// For a node that takes what its row leaves: it grows, and shrinks to
    /// nothing.
    pub(crate) fn to_node(role: TextRole) -> Self {
        Self {
            role,
            room: TextRoom::Node,
            whole: String::new(),
            shown: String::new(),
            room_px: 0.0,
            is_too_wide: false,
        }
    }

    /// For a node as wide as its text, inside the one `levels` above it.
    pub(crate) fn to_ancestor(role: TextRole, levels: usize, reserved: f32) -> Self {
        Self {
            room: TextRoom::Ancestor { levels, reserved },
            ..Self::to_node(role)
        }
    }
}

/// Gives its node a tip with the whole of each [`FitText`] that is cut, of the
/// node itself or right inside it, and none while all of them fit.
#[derive(Component, Clone, Copy, Debug)]
#[require(HoverTip)]
pub(crate) struct TipWhenCut;

pub(crate) fn tip_cut_texts(
    changed: Query<(), Changed<FitText>>,
    texts: Query<&FitText>,
    mut nodes: Query<(Entity, Option<&Children>, &mut HoverTip), With<TipWhenCut>>,
) {
    if changed.is_empty() {
        return;
    }
    for (node, children, mut tip) in &mut nodes {
        let inside = children.into_iter().flatten().copied();
        let cut: Vec<&str> = std::iter::once(node)
            .chain(inside)
            .filter_map(|text| texts.get(text).ok())
            .filter(|fit| fit.shown != fit.whole)
            .map(|fit| fit.whole.as_str())
            .collect();
        tip.set_if_neq(HoverTip(cut.join("\n")));
    }
}

/// Fits every [`FitText`] to the room it had in the last layout.
pub(crate) fn fit_texts(
    theme: Res<HudTheme>,
    fonts: Option<Res<HudFonts>>,
    nodes: Query<&ComputedNode>,
    parents: Query<&ChildOf>,
    mut texts: Query<(Entity, &mut FitText, &mut Text, &TextLayoutInfo)>,
) {
    for (entity, mut fit, mut text, drawn) in &mut texts {
        if text.0 != fit.shown && text.0 != fit.whole {
            fit.whole.clone_from(&text.0);
            fit.is_too_wide = false;
        }
        let (node, reserved) = match fit.room {
            TextRoom::Node => (Some(entity), 0.0),
            TextRoom::Ancestor { levels, reserved } => {
                (parents.iter_ancestors(entity).nth(levels - 1), reserved)
            }
        };
        let Some(node) = node.and_then(|node| nodes.get(node).ok()) else {
            continue;
        };
        let room = node.size().x * node.inverse_scale_factor() - reserved;
        // Not laid out yet.
        if room <= 0.0 {
            continue;
        }
        let width = measure_text_width_with_fonts(&fit.whole, fit.role, &theme, fonts.as_deref());
        if fit.room_px != room {
            fit.room_px = room;
            fit.is_too_wide = false;
        }
        let was_drawn_whole = fit.shown == fit.whole && text.0 == fit.whole;
        if width > room && was_drawn_whole && !fit.is_too_wide && drawn.size.x > room.ceil() {
            fit.is_too_wide = true;
        }
        let shown = if width <= room || (width <= room * KERNING_SLACK && !fit.is_too_wide) {
            fit.whole.clone()
        } else {
            let fonts = fonts.as_deref();
            ellipsize_for_fonts(&fit.whole, room, fit.role, &theme, fonts, EllipsisMode::End).0
        };
        if text.0 != shown {
            text.0.clone_from(&shown);
        }
        if fit.shown != shown {
            fit.shown = shown;
        }
    }
}

// ---------------------------------------------------------------------------
// Progress
// ---------------------------------------------------------------------------

/// Height of a progress bar inside a row.
pub(crate) const PROGRESS_HEIGHT: f32 = 2.0;

/// A thin bar showing how much is done; it takes no input. `node` gives its
/// height and how it shares its row. The page sets the `width` of the node
/// marked `fill`, in percent.
pub(crate) fn spawn_progress_bar(
    parent: &mut ChildSpawnerCommands,
    node: Node,
    track: impl Bundle,
    fill: impl Bundle,
) {
    let border_radius = node.border_radius;
    parent
        .spawn((
            Node {
                overflow: Overflow::clip(),
                ..node
            },
            BackgroundColor(Color::NONE),
            PanelFill::Track,
            track,
        ))
        .with_child((
            Node {
                position_type: PositionType::Absolute,
                top: Val::Px(0.0),
                bottom: Val::Px(0.0),
                left: Val::Percent(0.0),
                width: Val::Percent(0.0),
                border_radius,
                ..default()
            },
            BackgroundColor(Color::NONE),
            PanelFill::Progress,
            fill,
        ));
}

// ---------------------------------------------------------------------------
// Switches
// ---------------------------------------------------------------------------

/// How big a switch is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SwitchSize {
    /// On menu pages and in the catalog panel.
    Page,
    /// In HUD drawers, context menus and plugin panels.
    Drawer,
}

/// An on/off switch. It shows `toggle`; its marker says what a press does.
pub(crate) fn switch(size: SwitchSize, toggle: HudToggle) -> impl Bundle {
    let size = match size {
        SwitchSize::Page => Vec2::new(38.0, 20.0),
        SwitchSize::Drawer => Vec2::new(28.0, 18.0),
    };
    (
        Button,
        Node {
            width: Val::Px(size.x),
            height: Val::Px(size.y),
            flex_shrink: 0.0,
            ..default()
        },
        toggle,
    )
}

// ---------------------------------------------------------------------------
// Choices
// ---------------------------------------------------------------------------

/// The only option of a choice that must have one: plain text, since there is
/// nothing to switch. `markers` go on the text.
pub(crate) fn fixed_choice(markers: impl Bundle) -> impl Bundle {
    (
        Text::default(),
        TextLayout::new_with_no_wrap(),
        MenuText::body(MenuInk::PRIMARY),
        markers,
    )
}

/// The key that shows a choice's value and opens its list. `node` says how it
/// shares its row; the rest is set here.
pub(crate) fn spawn_dropdown_key(
    parent: &mut ChildSpawnerCommands,
    size: KeySize,
    node: Node,
    markers: impl Bundle,
    value: impl Bundle,
) -> Entity {
    let base = size.node();
    parent
        .spawn((
            Button,
            Node {
                height: base.height,
                padding: UiRect::horizontal(Val::Px(12.0)),
                column_gap: Val::Px(8.0),
                justify_content: JustifyContent::SpaceBetween,
                align_items: AlignItems::Center,
                overflow: Overflow::clip(),
                ..node
            },
            HudKey::raised(),
            markers,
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
                FitText::to_ancestor(TextRole::Control, 1, 0.0),
                value,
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
        })
        .id()
}

/// The node of the recessed track around a group of keys of which one is lit.
/// `node` says how the track shares its row.
pub(crate) fn track_node(node: Node) -> Node {
    Node {
        padding: UiRect::all(Val::Px(3.0)),
        column_gap: Val::Px(2.0),
        align_items: AlignItems::Center,
        flex_shrink: 0.0,
        ..node
    }
}

/// The node of one key in such a track, which is as tall as keys of `size`
/// beside it. Equal keys share the track's width; others fit their labels.
pub(crate) fn segment_node(size: KeySize, equal: bool) -> Node {
    let node = Node {
        height: Val::Px(size.height() - 4.0),
        ..size.node()
    };
    if equal {
        Node {
            flex_grow: 1.0,
            flex_shrink: 1.0,
            flex_basis: Val::Px(0.0),
            padding: UiRect::horizontal(Val::Px(8.0)),
            ..node
        }
    } else {
        node
    }
}

// ---------------------------------------------------------------------------
// Text
// ---------------------------------------------------------------------------

/// The engraved name over a group of controls.
pub(crate) fn section_label(text: impl Into<String>) -> EngravedLabel {
    EngravedLabel::new(text).with_ink(LabelInk::Header)
}

/// What a list says while it has nothing to show.
pub(crate) fn empty_note(text: impl Into<String>) -> impl Bundle {
    (
        Text::new(text),
        MenuText::new(TextRole::Body, MenuInk::MUTED),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The letters' widths may add up to a little more than a font draws, so
    /// only the drawn text says whether one that barely misses its room fits.
    #[test]
    fn a_text_just_over_its_room_is_cut_only_if_it_is_drawn_too_wide() {
        const WHOLE: &str = "A name of some length";
        let theme = HudTheme::default();
        let width = measure_text_width_with_fonts(WHOLE, TextRole::Body, &theme, None);
        let room = width / (0.5 + 0.5 * KERNING_SLACK);
        for (drawn, is_cut) in [(width, true), (room - 2.0, false)] {
            let mut app = App::new();
            app.insert_resource(HudTheme::default())
                .add_systems(Update, fit_texts);
            let text = app
                .world_mut()
                .spawn((
                    Text::new(WHOLE),
                    FitText::to_node(TextRole::Body),
                    ComputedNode {
                        size: Vec2::new(room, 20.0),
                        inverse_scale_factor: 1.0,
                        ..ComputedNode::DEFAULT
                    },
                ))
                .id();
            app.update();
            let shown = |app: &App| app.world().get::<Text>(text).unwrap().0.clone();
            assert_eq!(shown(&app), WHOLE, "it may fit");
            app.world_mut()
                .get_mut::<TextLayoutInfo>(text)
                .unwrap()
                .size = Vec2::new(drawn, 20.0);
            for _ in 0..3 {
                app.update();
                assert_eq!(shown(&app) != WHOLE, is_cut, "drawn {drawn} in {room}");
                // Cut, it is drawn narrower, and must not go back.
                if is_cut {
                    app.world_mut()
                        .get_mut::<TextLayoutInfo>(text)
                        .unwrap()
                        .size
                        .x = room - 5.0;
                }
            }
        }
    }
}
