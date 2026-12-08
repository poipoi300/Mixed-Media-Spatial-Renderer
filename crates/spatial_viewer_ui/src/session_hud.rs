use bevy::{prelude::*, ui::FocusPolicy};

use crate::hud_chrome::HudInk;
use crate::hud_frame::{HUD_DOCK_HEIGHT, HUD_INSET};
use crate::hud_style::{floating_drop_shadow, Chassis, LabelInk, TextRole};
use crate::ViewerUiPanel;

#[derive(Resource, Default)]
pub struct SessionHudState {
    pub status: Option<String>,
    pub tasks: Option<spatial_api::TaskSummary>,
    pub lend_gpu_to_plugins: bool,
    pub popover_open: bool,
    pub pending_task_controls: Vec<(String, spatial_api::TaskControlAction)>,
}

impl SessionHudState {
    pub fn drain_task_controls(&mut self) -> Vec<(String, spatial_api::TaskControlAction)> {
        std::mem::take(&mut self.pending_task_controls)
    }

    pub fn has_visible_tasks(&self) -> bool {
        self.tasks.as_ref().is_some_and(|summary| {
            summary.running > 0
                || summary.queued > 0
                || summary.paused > 0
                || !summary.tasks.is_empty()
        })
    }
}

#[derive(Component)]
pub struct SessionPill;

#[derive(Component)]
pub struct SessionPillText;

/// Space between the dock and gizmo, sized by the HUD frame.
#[derive(Component)]
pub(crate) struct SessionPillLane;

pub(crate) fn spawn_session_hud(parent: &mut ChildSpawnerCommands) {
    parent
        .spawn((
            SessionPillLane,
            Node {
                position_type: PositionType::Absolute,
                bottom: Val::Px(HUD_INSET),
                height: Val::Px(HUD_DOCK_HEIGHT),
                justify_content: JustifyContent::Center,
                align_items: AlignItems::Center,
                ..default()
            },
        ))
        .with_children(|center| {
            center
                .spawn((
                    SessionPill,
                    Node {
                        display: Display::None,
                        max_width: Val::Percent(100.0),
                        max_height: Val::Percent(100.0),
                        padding: UiRect::axes(Val::Px(12.0), Val::Px(5.0)),
                        overflow: Overflow::clip(),
                        ..default()
                    },
                    FocusPolicy::Pass,
                    Chassis::floating(),
                    floating_drop_shadow(),
                ))
                .with_child((
                    SessionPillText,
                    Text::default(),
                    TextFont::default(),
                    TextColor::default(),
                    HudInk::new(TextRole::Body, LabelInk::Secondary),
                ));
        });
}

pub fn update_session_hud(
    state: Res<SessionHudState>,
    mut pills: Query<&mut Node, With<SessionPill>>,
    mut labels: Query<&mut Text, With<SessionPillText>>,
) {
    if !state.is_changed() {
        return;
    }
    let status = state.status.as_deref().unwrap_or_default();
    for mut pill in &mut pills {
        pill.display = if status.is_empty() {
            Display::None
        } else {
            Display::Flex
        };
    }
    for mut label in &mut labels {
        status.clone_into(&mut label.0);
    }
}

// Notices live outside HudPanels so feedback still shows with the HUD hidden.
pub(crate) fn style_viewer_notices(
    mut commands: Commands,
    mut panels: Query<(Entity, &ViewerUiPanel, &Children, &mut Node), Added<ViewerUiPanel>>,
) {
    for (entity, kind, children, mut node) in &mut panels {
        if !matches!(kind, ViewerUiPanel::Notices) {
            continue;
        }
        node.top = Val::Px(HUD_INSET);
        node.max_width = Val::Percent(40.0);
        node.border = UiRect::ZERO;
        commands
            .entity(entity)
            .remove::<(BackgroundColor, BorderColor)>()
            .insert((Chassis::floating(), floating_drop_shadow()));
        for child in children.iter() {
            commands
                .entity(child)
                .insert(HudInk::new(TextRole::Body, LabelInk::Primary));
        }
    }
}
