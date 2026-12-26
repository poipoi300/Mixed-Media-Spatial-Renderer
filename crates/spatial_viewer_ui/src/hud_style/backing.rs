//! A soft patch behind text whose surface lets the scene through.
//!
//! Floating chips are translucent, and some themes make every surface so. A
//! bright picture behind them would wash the letters out. The patch darkens
//! the surface around each text by as much as its ink needs and fades out
//! just past it, so the rest of the panel keeps its look.

use bevy::prelude::*;
use spatial_theme::{Rgba, Theme};

use super::chassis::{surface_fill, Chassis};
use super::color::ui_color;
use super::controls::{HudKey, HudSegmented, KeyStyle};
use super::label::{EngravedGlyph, EngravedLabel};
use super::theme::HudTheme;
use super::CapButton;

/// The contrast each text gets over a white picture. The letters' soft edges
/// take some of it away: this leaves at least 4.5 on screen.
const CONTRAST: f32 = 7.0;
/// How dark a patch gets for dim ink, of the light its surface gives off.
const MAX_DARKENING: f32 = 0.4;
/// Standard deviation of the patch's fading edge, in logical pixels.
const EDGE_BLUR_PX: f32 = 1.5;
/// How far the patch reaches past the text before it is half gone.
const SPREAD_PX: f32 = 1.5;
/// Corner radius of the patch, in logical pixels.
const CORNER_PX: f32 = 4.0;
/// Shadows stacked into the patch, for an edge that falls off late.
const LAYERS: i32 = 3;

/// Text that has a patch behind it.
#[derive(Component, Debug)]
pub struct TextBacking;

/// Something other than text that needs a patch, such as a line icon.
#[derive(Component, Debug, Default)]
pub struct BackedMark;

type Backed = (
    Or<(With<Text>, With<EngravedLabel>, With<BackedMark>)>,
    Without<EngravedGlyph>,
);
type Restyled = Or<(
    Changed<TextColor>,
    Changed<EngravedLabel>,
    (With<BackedMark>, Changed<ImageNode>),
    Added<BackedMark>,
    Changed<ChildOf>,
)>;
type Ink = (
    Option<&'static EngravedLabel>,
    Option<&'static TextColor>,
    Option<&'static ImageNode>,
);
type Surface = (
    Option<&'static Chassis>,
    Option<&'static HudKey>,
    Has<HudSegmented>,
    Has<CapButton>,
    Has<crate::menu_style::MenuScrim>,
);

/// Color and opacity of a surface halfway down.
fn middle(chassis: &Chassis, theme: &Theme) -> (LinearRgba, f32) {
    let (fill, alpha) = surface_fill(chassis.surface, theme);
    let [top, bottom] = [fill.top.0, fill.bottom.0];
    let [r, g, b, a] = std::array::from_fn(|i| (top[i] + bottom[i]) * 0.5);
    (ui_color(Rgba::new(r, g, b, 1.0)).to_linear(), alpha * a)
}

/// The patch for text of color `ink` under `surfaces`, nearest first: the
/// color of the nearest one, darker if the ink is too dim for it, as opaque as
/// a white picture behind them all calls for. None where they hide it.
fn patch(surfaces: &[&Chassis], ink: Color, theme: &Theme) -> Option<Color> {
    let (color, _) = middle(surfaces.first()?, theme);
    let own = color.luminance();
    let backdrop = surfaces.iter().rev().fold(1.0, |behind, chassis| {
        let (fill, alpha) = middle(chassis, theme);
        behind + (fill.luminance() - behind) * alpha
    });
    let ink = ink.to_linear();
    let wanted = (ink.luminance() * ink.alpha + 0.05) / CONTRAST - 0.05;
    // Below this the patch would not show.
    if backdrop <= wanted.max(own) + 0.002 {
        return None;
    }
    let wanted = wanted.max(own * MAX_DARKENING);
    let shade = (wanted / own).min(1.0);
    let opacity = (backdrop - wanted) / (backdrop - own * shade);
    Some((color * shade).with_alpha(opacity).into())
}

/// Shadows that add up to `color` behind the text and fade out around it.
fn soft_edged(color: Color) -> BoxShadow {
    let layer = 1.0 - (1.0 - color.alpha()).powf(1.0 / LAYERS as f32);
    let shadow = ShadowStyle {
        color: color.with_alpha(layer),
        x_offset: Val::ZERO,
        y_offset: Val::ZERO,
        spread_radius: Val::Px(SPREAD_PX),
        blur_radius: Val::Px(EDGE_BLUR_PX),
    };
    BoxShadow(vec![shadow; LAYERS as usize])
}

/// Gives text on see-through surfaces its patch, and takes it away where the
/// theme makes them solid. Menus darken the whole scene behind them instead.
pub(super) fn back_text(
    mut commands: Commands,
    theme: Res<HudTheme>,
    new_surfaces: Query<(), Added<Chassis>>,
    restyled: Query<(), Restyled>,
    texts: Query<(Entity, Has<TextBacking>, Ink), Backed>,
    parents: Query<&ChildOf>,
    surfaces: Query<Surface>,
) {
    let all = theme.is_changed() || !new_surfaces.is_empty();
    if !all && restyled.is_empty() {
        return;
    }
    for (entity, backed, (label, text, icon)) in &texts {
        if !all && !restyled.contains(entity) {
            continue;
        }
        let mut behind = Vec::new();
        let mut covered = false;
        for ancestor in parents.iter_ancestors(entity) {
            let Ok((chassis, key, segmented, cap, scrim)) = surfaces.get(ancestor) else {
                continue;
            };
            let raised = key.is_some_and(|key| key.style == KeyStyle::Raised);
            covered |= raised || segmented || cap || scrim;
            behind.extend(chassis);
        }
        let ink = match (label, icon, text) {
            (Some(label), ..) => ui_color(label.ink.color(&theme)),
            (_, Some(icon), _) => icon.color,
            (_, _, Some(text)) => text.0,
            _ => continue,
        };
        let color = (!covered).then(|| patch(&behind, ink, &theme)).flatten();
        match color {
            Some(color) => {
                commands
                    .entity(entity)
                    .insert((TextBacking, soft_edged(color)))
                    .entry::<Node>()
                    .and_modify(|mut node| {
                        node.border_radius = BorderRadius::all(Val::Px(CORNER_PX));
                    });
            }
            None if backed => {
                commands.entity(entity).remove::<(TextBacking, BoxShadow)>();
            }
            None => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use spatial_theme::{ThemeRegistry, CLASSIC_PRESET_ID, DEFAULT_PRESET_ID};

    fn app(preset: &str) -> App {
        let mut app = App::new();
        app.insert_resource(HudTheme(ThemeRegistry::get(preset).expect("preset")))
            .add_systems(Update, back_text);
        app
    }

    fn text_in(app: &mut App, surfaces: impl IntoIterator<Item = Chassis>) -> Entity {
        let mut parent = app.world_mut().spawn(Node::default()).id();
        for chassis in surfaces {
            parent = app.world_mut().spawn((chassis, ChildOf(parent))).id();
        }
        let ink = app.world().resource::<HudTheme>().ink.muted;
        app.world_mut()
            .spawn((Text::new("a"), TextColor(ui_color(ink)), ChildOf(parent)))
            .id()
    }

    fn backed(app: &App, text: Entity) -> bool {
        app.world().entity(text).contains::<TextBacking>()
    }

    #[test]
    fn only_text_the_scene_shows_through_to_is_backed() {
        let cases = [
            (DEFAULT_PRESET_ID, vec![Chassis::floating()], true),
            (DEFAULT_PRESET_ID, vec![Chassis::panel()], false),
            (
                DEFAULT_PRESET_ID,
                vec![Chassis::floating(), Chassis::tray()],
                false,
            ),
            // Classic's surfaces are all translucent.
            (CLASSIC_PRESET_ID, vec![Chassis::dock()], true),
            (
                CLASSIC_PRESET_ID,
                vec![Chassis::panel(), Chassis::tray()],
                true,
            ),
        ];
        for (preset, surfaces, expected) in cases {
            let mut app = app(preset);
            let text = text_in(&mut app, surfaces.clone());
            app.update();
            assert_eq!(backed(&app, text), expected, "{preset}: {surfaces:?}");
        }
    }

    /// Bright text needs less of a patch than dim text, and all of it reads
    /// over a white picture.
    #[test]
    fn a_patch_is_as_strong_as_its_text_needs() {
        for preset in [DEFAULT_PRESET_ID, CLASSIC_PRESET_ID] {
            let theme = ThemeRegistry::get(preset).expect("preset");
            for chassis in [Chassis::floating(), Chassis::panel(), Chassis::dock()] {
                let (fill, alpha) = middle(&chassis, &theme);
                let mix = |behind: f32, front: f32, alpha: f32| behind + (front - behind) * alpha;
                let bare = mix(1.0, fill.luminance(), alpha);
                let mut opacity = 0.0;
                let inks = [theme.ink.primary, theme.section.header, theme.ink.secondary];
                let mut inks = inks.map(ui_color);
                inks.sort_by(|a, b| b.luminance().total_cmp(&a.luminance()));
                for ink in inks {
                    let patch = patch(&[&chassis], ink, &theme);
                    let (shade, strength) =
                        patch.map_or((0.0, 0.0), |patch| (patch.luminance(), patch.alpha()));
                    assert!(strength >= opacity, "{preset}: {ink:?}");
                    opacity = strength;
                    let behind = mix(bare, shade, strength);
                    let contrast = (ink.luminance() + 0.05) / (behind + 0.05);
                    assert!(contrast > 4.5, "{preset}: {ink:?} has {contrast}");
                }
            }
        }
    }

    #[test]
    fn the_patch_follows_the_ink_of_text_and_icons() {
        let mut app = app(CLASSIC_PRESET_ID);
        let theme = app.world().resource::<HudTheme>().clone();
        let [bright, dim] = [theme.ink.primary, theme.ink.muted].map(ui_color);
        let text = text_in(&mut app, [Chassis::floating()]);
        let icon = text_in(&mut app, [Chassis::floating()]);
        app.world_mut()
            .entity_mut(icon)
            .remove::<(Text, TextColor)>()
            .insert((BackedMark, ImageNode::default().with_color(dim)));
        app.update();
        let strength = |app: &App, entity: Entity| {
            let shadow = app.world().get::<BoxShadow>(entity);
            shadow.map_or(0.0, |shadow| shadow.0[0].color.alpha())
        };
        let before = [text, icon].map(|entity| strength(&app, entity));
        app.world_mut().get_mut::<TextColor>(text).unwrap().0 = bright;
        app.world_mut().get_mut::<ImageNode>(icon).unwrap().color = bright;
        app.update();
        let after = [text, icon].map(|entity| strength(&app, entity));
        assert!(before[0] > after[0] && before[1] > after[1]);
        assert_eq!((before[0], after[0]), (before[1], after[1]));
    }

    #[test]
    fn keys_and_menus_need_no_backing() {
        let mut app = app(CLASSIC_PRESET_ID);
        let text = text_in(&mut app, [Chassis::panel()]);
        let key = app.world().get::<ChildOf>(text).unwrap().parent();
        app.world_mut().entity_mut(key).insert(HudKey::raised());
        let in_menu = text_in(&mut app, [Chassis::panel()]);
        let panel = app.world().get::<ChildOf>(in_menu).unwrap().parent();
        let root = app.world().get::<ChildOf>(panel).unwrap().parent();
        app.world_mut()
            .entity_mut(root)
            .insert(crate::menu_style::MenuScrim);
        app.update();
        assert!(!backed(&app, text));
        assert!(!backed(&app, in_menu));
    }

    #[test]
    fn a_theme_change_adds_and_removes_the_backing() {
        let mut app = app(DEFAULT_PRESET_ID);
        let text = text_in(&mut app, [Chassis::panel()]);
        app.update();
        assert!(!backed(&app, text));
        for (preset, expected) in [(CLASSIC_PRESET_ID, true), (DEFAULT_PRESET_ID, false)] {
            app.insert_resource(HudTheme(ThemeRegistry::get(preset).expect("preset")));
            app.update();
            assert_eq!(backed(&app, text), expected, "{preset}");
            assert_eq!(app.world().entity(text).contains::<BoxShadow>(), expected);
        }
    }
}
