//! Finds what a laid-out screen shows badly: text that is cut off or runs over
//! other text, controls that stick out of their panel, and targets too small
//! to hit. The UI gallery runs it on every page it captures.

use std::fmt;

use bevy::ecs::system::SystemParam;
use bevy::prelude::*;
use bevy::text::TextLayoutInfo;
use bevy::ui::UiGlobalTransform;

use crate::choice_control::{drawn_rect, ComboScrim};
use crate::hover_tip::HoverTip;
use crate::hud_style::{Chassis, ChassisSurface};
use crate::text_field_view::TextFieldText;

/// How far past an edge still counts as inside, for rounding and for glyphs
/// whose line box is a little taller than what is drawn.
const TOLERANCE_PX: f32 = 2.0;
/// The smallest target WCAG 2.2 asks for (2.5.8). A smaller one passes while
/// a circle this wide around it reaches no other target.
const MIN_TARGET_PX: f32 = 24.0;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum LayoutFaultKind {
    /// Part of a text is drawn outside what holds it, or off the window.
    CutText,
    /// Two texts of one layout are drawn over each other.
    OverlappingText,
    /// A control reaches past the panel it is on.
    OutsidePanel,
    /// A target is too small and too close to another.
    SmallTarget,
}

/// One thing a screen shows badly.
#[derive(Clone, Debug, PartialEq)]
pub struct LayoutFault {
    pub kind: LayoutFaultKind,
    /// The text, or what the control says.
    pub what: String,
    /// How far off it is, in logical pixels.
    pub by: f32,
}

impl fmt::Display for LayoutFault {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let kind = match self.kind {
            LayoutFaultKind::CutText => "text cut off",
            LayoutFaultKind::OverlappingText => "text over text",
            LayoutFaultKind::OutsidePanel => "control outside its panel",
            LayoutFaultKind::SmallTarget => "target too small",
        };
        write!(f, "{kind}: \"{}\" by {:.0} px", self.what, self.by)
    }
}

type NodeItem = (
    &'static Node,
    &'static ComputedNode,
    &'static UiGlobalTransform,
    &'static InheritedVisibility,
);

/// The screen as it was last laid out.
#[derive(SystemParam)]
pub struct LayoutAudit<'w, 's> {
    nodes: Query<'w, 's, NodeItem>,
    parents: Query<'w, 's, &'static ChildOf>,
    children: Query<'w, 's, &'static Children>,
    chassis: Query<'w, 's, &'static Chassis>,
    texts: Query<
        'w,
        's,
        (Entity, &'static Text, &'static TextLayoutInfo),
        // A text box scrolls to its caret.
        Without<TextFieldText>,
    >,
    words: Query<'w, 's, &'static Text>,
    tips: Query<'w, 's, &'static HoverTip>,
    controls: Query<'w, 's, Entity, (With<Button>, Without<ComboScrim>)>,
}

/// What is left of a node once everything around it has clipped it.
struct Shown {
    rect: Rect,
    /// The most it loses past an edge it cannot be scrolled back from.
    lost: f32,
}

impl LayoutAudit<'_, '_> {
    pub fn faults(&self) -> Vec<LayoutFault> {
        let mut faults = Vec::new();
        self.check_texts(&mut faults);
        self.check_controls(&mut faults);
        faults.sort_by(|a, b| (a.kind, &a.what).cmp(&(b.kind, &b.what)));
        faults
    }

    fn rect(&self, entity: Entity) -> Option<Rect> {
        let (_, node, transform, visibility) = self.nodes.get(entity).ok()?;
        (visibility.get() && node.size().min_element() > 0.0).then(|| drawn_rect(node, transform))
    }

    /// Clips `rect`, drawn at `entity`, by everything around it. `None` when
    /// it is scrolled out of view.
    fn shown(&self, entity: Entity, mut rect: Rect) -> Option<Shown> {
        let mut lost: f32 = 0.0;
        let around = std::iter::once(entity).chain(self.parents.iter_ancestors(entity));
        for ancestor in around {
            let Ok((node, computed, transform, _)) = self.nodes.get(ancestor) else {
                continue;
            };
            let is_root = !self.parents.contains(ancestor);
            let bounds = drawn_rect(computed, transform);
            for (axis, overflow) in [(0, node.overflow.x), (1, node.overflow.y)] {
                if overflow == OverflowAxis::Visible && !is_root {
                    continue;
                }
                let past =
                    (bounds.min[axis] - rect.min[axis]).max(rect.max[axis] - bounds.max[axis]);
                if overflow != OverflowAxis::Scroll {
                    lost = lost.max(past);
                }
                rect.min[axis] = rect.min[axis].max(bounds.min[axis]);
                rect.max[axis] = rect.max[axis].min(bounds.max[axis]);
                if rect.min[axis] >= rect.max[axis] {
                    return (lost > TOLERANCE_PX).then_some(Shown {
                        rect: Rect::EMPTY,
                        lost,
                    });
                }
            }
        }
        Some(Shown { rect, lost })
    }

    fn check_texts(&self, faults: &mut Vec<LayoutFault>) {
        let mut shown = Vec::new();
        for (entity, text, layout) in &self.texts {
            let (Some(node), Ok((_, _, transform, _))) =
                (self.rect(entity), self.nodes.get(entity))
            else {
                continue;
            };
            if text.0.trim().is_empty() {
                continue;
            }
            // Bevy keeps this size in logical pixels.
            let drawn = Rect::from_corners(
                node.min,
                node.min + layout.size * transform.to_scale_angle_translation().0,
            );
            let Some(visible) = self.shown(entity, drawn) else {
                continue;
            };
            if visible.lost > TOLERANCE_PX {
                faults.push(LayoutFault {
                    kind: LayoutFaultKind::CutText,
                    what: text.0.clone(),
                    by: visible.lost,
                });
            }
            shown.push((entity, &text.0, visible.rect));
        }
        // In reading order, so a pair is always named the same way.
        shown.sort_by(|(.., a), (.., b)| {
            (a.min.y.total_cmp(&b.min.y)).then(a.min.x.total_cmp(&b.min.x))
        });
        for (index, (a, a_text, a_rect)) in shown.iter().enumerate() {
            for (b, b_text, b_rect) in &shown[index + 1..] {
                let over = a_rect.intersect(*b_rect).size().min_element();
                if over > TOLERANCE_PX && self.are_side_by_side(*a, *b) {
                    faults.push(LayoutFault {
                        kind: LayoutFaultKind::OverlappingText,
                        what: format!("{a_text}\" and \"{b_text}"),
                        by: over,
                    });
                }
            }
        }
    }

    /// Whether the layout placed `a` and `b` beside each other, rather than
    /// one being laid over the other on purpose.
    fn are_side_by_side(&self, a: Entity, b: Entity) -> bool {
        let line = |entity| -> Vec<Entity> {
            std::iter::once(entity)
                .chain(self.parents.iter_ancestors(entity))
                .collect()
        };
        let (a, b) = (line(a), line(b));
        let Some(shared) = a.iter().find(|node| b.contains(node)) else {
            return false;
        };
        a.iter()
            .take_while(|node| *node != shared)
            .chain(b.iter().take_while(|node| *node != shared))
            .all(|node| {
                self.nodes
                    .get(*node)
                    .is_ok_and(|(node, ..)| node.position_type == PositionType::Relative)
            })
    }

    fn check_controls(&self, faults: &mut Vec<LayoutFault>) {
        let mut targets = Vec::new();
        for entity in &self.controls {
            let Some(rect) = self.rect(entity) else {
                continue;
            };
            let Some(visible) = self.shown(entity, rect) else {
                continue;
            };
            let panel = self.parents.iter_ancestors(entity).find(|node| {
                self.chassis
                    .get(*node)
                    .is_ok_and(|chassis| chassis.surface == ChassisSurface::Panel)
            });
            let past = panel
                .and_then(|panel| self.rect(panel))
                .map_or(0.0, |panel| {
                    (panel.min - visible.rect.min)
                        .max(visible.rect.max - panel.max)
                        .max_element()
                })
                .max(visible.lost);
            if past > TOLERANCE_PX {
                faults.push(LayoutFault {
                    kind: LayoutFaultKind::OutsidePanel,
                    what: self.name(entity),
                    by: past,
                });
            }
            // Scrolled half out of view, a control is not smaller, and what
            // shows of it is not in the way of what is past the edge.
            if visible.rect.size().distance(rect.size()) < TOLERANCE_PX {
                targets.push((entity, panel, rect));
            }
        }
        for (entity, panel, rect) in &targets {
            let size = rect.size().min_element();
            if size >= MIN_TARGET_PX - 0.5 {
                continue;
            }
            let is_crowded = targets.iter().any(|(other, other_panel, other_rect)| {
                let is_inside = self
                    .parents
                    .iter_ancestors(*other)
                    .any(|node| node == *entity)
                    || self
                        .parents
                        .iter_ancestors(*entity)
                        .any(|node| node == *other);
                let closest = if other_rect.size().min_element() < MIN_TARGET_PX - 0.5 {
                    rect.center().distance(other_rect.center()) * 0.5
                } else {
                    rect.center()
                        .distance(rect.center().clamp(other_rect.min, other_rect.max))
                };
                // A menu over the HUD hides what is behind it.
                other != entity
                    && panel == other_panel
                    && !is_inside
                    && closest < MIN_TARGET_PX * 0.5 - 0.5
            });
            if is_crowded {
                faults.push(LayoutFault {
                    kind: LayoutFaultKind::SmallTarget,
                    what: self.name(*entity),
                    by: MIN_TARGET_PX - size,
                });
            }
        }
    }

    /// What `control` says: its texts, or its tip when it only has an icon, or
    /// what is written beside it.
    fn name(&self, control: Entity) -> String {
        if let Some(texts) = self.words_in(control) {
            return texts;
        }
        match self.tips.get(control) {
            Ok(tip) if !tip.0.is_empty() => tip.0.clone(),
            _ => self
                .parents
                .iter_ancestors(control)
                .find_map(|around| self.words_in(around))
                .unwrap_or_else(|| "unnamed".to_owned()),
        }
    }

    fn words_in(&self, node: Entity) -> Option<String> {
        let texts: Vec<&str> = std::iter::once(node)
            .chain(self.children.iter_descendants(node))
            .filter_map(|node| self.words.get(node).ok())
            .map(|text| text.0.trim())
            .filter(|text| !text.is_empty())
            .collect();
        (!texts.is_empty()).then(|| texts.join(" "))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hud_style::HudKey;
    use crate::menu_layout_tests::{inherit_visibility, layout_camera, layout_fixture};
    use bevy::ecs::system::RunSystemOnce;

    /// The faults of a 300 px wide panel holding `content`.
    fn faults(content: impl FnOnce(&mut ChildSpawnerCommands)) -> Vec<(LayoutFaultKind, String)> {
        faults_at(1.0, content)
    }

    fn faults_at(
        scale: f32,
        content: impl FnOnce(&mut ChildSpawnerCommands),
    ) -> Vec<(LayoutFaultKind, String)> {
        let mut app = layout_fixture();
        app.add_systems(PostUpdate, inherit_visibility);
        let world = app.world_mut();
        let size = (Vec2::new(800.0, 600.0) * scale).as_uvec2();
        let mut camera = layout_camera(size);
        if let Some(target) = &mut camera.computed.target_info {
            target.scale_factor = scale;
        }
        world.spawn((Camera2d, camera));
        world
            .commands()
            .spawn(Node {
                width: Val::Percent(100.0),
                height: Val::Percent(100.0),
                ..default()
            })
            .with_children(|root| {
                root.spawn((
                    Node {
                        width: Val::Px(300.0),
                        height: Val::Px(200.0),
                        flex_direction: FlexDirection::Column,
                        align_items: AlignItems::FlexStart,
                        ..default()
                    },
                    Chassis::panel(),
                ))
                .with_children(content);
            });
        for _ in 0..4 {
            app.update();
        }
        app.world_mut()
            .run_system_once(|audit: LayoutAudit| audit.faults())
            .unwrap()
            .into_iter()
            .map(|fault| (fault.kind, fault.what))
            .collect()
    }

    fn key(width: f32, height: f32) -> impl Bundle {
        (
            Node {
                width: Val::Px(width),
                height: Val::Px(height),
                flex_shrink: 0.0,
                ..default()
            },
            HudKey::raised(),
        )
    }

    fn clip(overflow: Overflow) -> Node {
        Node {
            width: Val::Px(60.0),
            height: Val::Px(20.0),
            flex_direction: FlexDirection::Column,
            overflow,
            ..default()
        }
    }

    #[test]
    fn each_kind_of_fault_is_found() {
        use LayoutFaultKind::{CutText, OutsidePanel, OverlappingText, SmallTarget};

        let long = "A text far too long for its box";
        let one_line = || (Text::new(long), TextLayout::new_with_no_wrap());
        let cut = faults(|panel| {
            panel.spawn(clip(Overflow::clip())).with_child(one_line());
        });
        assert_eq!(cut, [(CutText, long.to_owned())]);

        let overlapping = faults(|panel| {
            panel.spawn(Text::new("One"));
            panel.spawn((
                Text::new("Two"),
                Node {
                    margin: UiRect::top(Val::Px(-12.0)),
                    ..default()
                },
            ));
        });
        assert_eq!(
            overlapping,
            [(OverlappingText, "One\" and \"Two".to_owned())]
        );

        let outside = faults(|panel| {
            panel.spawn(key(340.0, 30.0)).with_child(Text::new("Apply"));
        });
        assert_eq!(outside, [(OutsidePanel, "Apply".to_owned())]);

        let crowded = faults(|panel| {
            for name in ["Up", "Down"] {
                panel.spawn((key(14.0, 14.0), HoverTip::new(name)));
            }
        });
        assert_eq!(
            crowded,
            [(SmallTarget, "Down".into()), (SmallTarget, "Up".into())]
        );
    }

    #[test]
    fn a_cut_text_is_found_at_every_display_scale() {
        // Wider than its 60 px, but not twice as wide.
        let text = "Too wide";
        for scale in [1.0, 1.5, 2.0] {
            let found = faults_at(scale, |panel| {
                panel
                    .spawn(clip(Overflow::clip()))
                    .with_child((Text::new(text), TextLayout::new_with_no_wrap()));
            });
            assert_eq!(
                found,
                [(LayoutFaultKind::CutText, text.to_owned())],
                "{scale}"
            );
        }
    }

    #[test]
    fn a_switch_is_named_by_what_is_beside_it() {
        let found = faults(|panel| {
            for name in ["Snap to grid", "Grow on hover"] {
                panel
                    .spawn(Node {
                        height: Val::Px(14.0),
                        flex_shrink: 0.0,
                        ..default()
                    })
                    .with_children(|row| {
                        row.spawn(Node::default()).with_child(Text::new(name));
                        row.spawn(key(14.0, 14.0));
                    });
            }
        });
        let small: Vec<_> = found
            .iter()
            .filter(|(kind, _)| *kind == LayoutFaultKind::SmallTarget)
            .map(|(_, what)| what.as_str())
            .collect();
        assert_eq!(small, ["Grow on hover", "Snap to grid"]);
    }

    #[test]
    fn what_scrolls_floats_or_stands_alone_is_no_fault() {
        let found = faults(|panel| {
            panel
                .spawn(clip(Overflow::scroll_y()))
                .with_children(|area| {
                    for line in 0..5 {
                        area.spawn(Text::new(format!("Line {line}")));
                    }
                });
            panel.spawn(Node::default()).with_children(|label| {
                label.spawn(Text::new("Label"));
                label
                    .spawn(Node {
                        position_type: PositionType::Absolute,
                        ..default()
                    })
                    .with_child(Text::new("Badge"));
            });
            panel.spawn((key(14.0, 14.0), HoverTip::new("Alone")));
        });
        assert_eq!(found, []);
    }
}
