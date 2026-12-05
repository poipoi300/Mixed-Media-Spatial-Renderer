use bevy::{prelude::*, ui::FocusPolicy};

#[derive(Resource, Default)]
pub struct SessionHudState {
    pub status: Option<String>,
}

#[derive(Component)]
pub struct SessionPill;

#[derive(Component)]
pub struct SessionPillText;

pub(crate) fn spawn_session_hud(parent: &mut ChildSpawnerCommands) {
    parent
        .spawn(Node {
            position_type: PositionType::Absolute,
            bottom: Val::Px(18.0),
            width: Val::Percent(100.0),
            justify_content: JustifyContent::Center,
            ..default()
        })
        .with_children(|center| {
            center
                .spawn((
                    SessionPill,
                    Node {
                        display: Display::None,
                        // Narrow enough to stay clear of the bottom-right gizmo.
                        max_width: Val::Percent(40.0),
                        padding: UiRect::axes(Val::Px(12.0), Val::Px(5.0)),
                        border_radius: BorderRadius::all(Val::Px(14.0)),
                        ..default()
                    },
                    FocusPolicy::Pass,
                    BackgroundColor(Color::srgba(0.08, 0.10, 0.13, 0.90)),
                ))
                .with_child((
                    SessionPillText,
                    Text::default(),
                    TextFont::from_font_size(13.0),
                    TextColor(Color::srgb(0.78, 0.83, 0.88)),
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
