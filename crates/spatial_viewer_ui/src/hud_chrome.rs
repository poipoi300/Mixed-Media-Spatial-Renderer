use bevy::prelude::*;
use bevy::ui::{FocusPolicy, UiSystems, UiTransform, Val2};
use bevy::window::PrimaryWindow;

use crate::hud_frame::{hud_dock_rect, HUD_DOCK_HEIGHT, HUD_GAP, HUD_INSET};
use crate::hud_style::{
    chassis_drop_shadow, floating_drop_shadow, ui_color, CapButton, CapLed, Chassis, Corner,
    DotMatrix, EngravedLabel, GrilleSlot, HudAccent, HudFonts, HudKey, HudKeyLabel,
    HudLayoutSystems, HudTheme, HudToggle, LabelInk, LampTone, StatusLamp, TextRole,
};
use crate::session_hud::SessionPillLane;
use crate::{
    display_if, hud_gizmo_rect, hud_safe_frame, ControlPanelState, EditControls,
    ExperimentalSettings, FolderControls, NavigationSettings, PauseMenuState, PerformanceMetrics,
    SearchControls, ViewerUiButton, ViewerUiPanel, ViewerUiText,
};

/// Fits and updates the themed chrome spawned by the viewer UI.
pub struct HudFramePlugin;

/// The camera whose orientation the HUD reports.
#[derive(Component)]
pub struct HudViewCamera;

impl Plugin for HudFramePlugin {
    fn build(&self, app: &mut App) {
        app.add_systems(
            PostUpdate,
            (
                fit_dock,
                (sync_caps, fit_drawers).chain(),
                sync_readout,
                sync_heading,
                (crate::session_hud::style_viewer_notices, style_ink).chain(),
            )
                .before(HudLayoutSystems)
                .before(UiSystems::Prepare),
        );
    }
}

#[derive(Component)]
pub(crate) struct HudInk {
    role: TextRole,
    source: Ink,
}

#[derive(Clone, Copy)]
enum Ink {
    Label(LabelInk),
    Accent,
    Readout,
}

impl HudInk {
    pub(crate) fn new(role: TextRole, ink: LabelInk) -> Self {
        Self {
            role,
            source: Ink::Label(ink),
        }
    }

    fn readout(role: TextRole) -> Self {
        Self {
            role,
            source: Ink::Readout,
        }
    }
}

pub(crate) fn spawn_hud_text(
    parent: &mut ChildSpawnerCommands,
    marker: impl Bundle,
    role: TextRole,
    ink: LabelInk,
) {
    parent.spawn((
        Text::default(),
        TextColor::default(),
        HudInk::new(role, ink),
        marker,
    ));
}

pub(crate) fn spawn_hud_key(
    parent: &mut ChildSpawnerCommands,
    action: ViewerUiButton,
    label: &str,
    key: HudKey,
) -> Entity {
    parent
        .spawn((
            Button,
            Node {
                min_height: Val::Px(26.0),
                padding: UiRect::horizontal(Val::Px(10.0)),
                justify_content: JustifyContent::Center,
                align_items: AlignItems::Center,
                ..default()
            },
            action,
            key,
        ))
        .with_child((Text::new(label), HudKeyLabel))
        .id()
}

pub(crate) fn spawn_hud_key_row(
    parent: &mut ChildSpawnerCommands,
    actions: &[(ViewerUiButton, &str)],
) {
    parent
        .spawn(Node {
            column_gap: Val::Px(5.0),
            ..default()
        })
        .with_children(|row| {
            for &(action, label) in actions {
                spawn_hud_key(row, action, label, HudKey::raised());
            }
        });
}

pub(crate) fn spawn_hud_toggle(
    parent: &mut ChildSpawnerCommands,
    action: ViewerUiButton,
    mark: ViewerUiText,
    label: &str,
) {
    parent
        .spawn(Node {
            min_height: Val::Px(24.0),
            align_items: AlignItems::Center,
            column_gap: Val::Px(7.0),
            ..default()
        })
        .with_children(|row| {
            row.spawn((
                Button,
                Node {
                    width: Val::Px(28.0),
                    height: Val::Px(18.0),
                    flex_shrink: 0.0,
                    ..default()
                },
                HudToggle::default(),
                action,
                mark,
            ));
            row.spawn((
                Text::new(label),
                TextColor::default(),
                HudInk::new(TextRole::Body, LabelInk::Primary),
            ));
        });
}

fn style_ink(
    theme: Res<HudTheme>,
    fonts: Res<HudFonts>,
    mut text: Query<(Ref<HudInk>, &mut TextFont, &mut TextColor)>,
    mut shapes: Query<(Ref<HudInk>, &mut BackgroundColor), Without<Text>>,
) {
    let color = |spec: &HudInk| {
        ui_color(match spec.source {
            Ink::Label(ink) => ink.color(&theme),
            Ink::Accent => theme.hardware.domain.accent,
            Ink::Readout => theme.meter.matrix.readout,
        })
    };
    for (spec, mut font, mut ink) in &mut text {
        if spec.is_changed() || theme.is_changed() {
            let mut next_font = fonts.text_font(&theme, spec.role);
            if matches!(spec.source, Ink::Readout) {
                next_font.font = fonts.family_or_default(theme.typography.display_family);
            }
            font.set_if_neq(next_font);
            ink.set_if_neq(TextColor(color(&spec)));
        }
    }
    for (spec, mut ink) in &mut shapes {
        if spec.is_changed() || theme.is_changed() {
            ink.set_if_neq(BackgroundColor(color(&spec)));
        }
    }
}

#[derive(Component)]
enum Readout {
    Catalog,
    Speed,
    Fps,
}

#[derive(Component)]
struct Heading;

fn spawn_readout_text(parent: &mut ChildSpawnerCommands, kind: Readout, ink: HudInk) {
    parent.spawn((
        Text::default(),
        TextFont::default(),
        TextColor::default(),
        ink,
        kind,
    ));
}

pub(crate) fn spawn_title_block(parent: &mut ChildSpawnerCommands) {
    parent
        .spawn(Node {
            align_items: AlignItems::Center,
            column_gap: Val::Px(9.0),
            ..default()
        })
        .with_children(|title| {
            icon(title, &BRAND, 2.0);
            title
                .spawn(Node {
                    flex_direction: FlexDirection::Column,
                    row_gap: Val::Px(2.0),
                    ..default()
                })
                .with_children(|label| {
                    label.spawn((
                        EngravedLabel::new("Mixed Media Spatial Renderer")
                            .with_role(TextRole::Title)
                            .with_ink(LabelInk::Primary),
                        Node::default(),
                    ));
                    spawn_readout_text(
                        label,
                        Readout::Catalog,
                        HudInk::new(TextRole::Mono, LabelInk::Secondary),
                    );
                });
        });
}

pub(crate) const READOUT_WIDTH: f32 = 356.0;

pub(crate) fn spawn_heading(parent: &mut ChildSpawnerCommands) {
    parent.spawn((
        Heading,
        EngravedLabel::new("").with_ink(LabelInk::Secondary),
        Node {
            margin: UiRect::right(Val::Px(14.0)),
            ..default()
        },
    ));
}

fn sync_heading(
    camera: Query<&Transform, With<HudViewCamera>>,
    mut labels: Query<&mut EngravedLabel, With<Heading>>,
) {
    let Ok(camera) = camera.single() else { return };
    let forward = camera.forward();
    let heading = forward
        .x
        .atan2(-forward.z)
        .to_degrees()
        .round()
        .rem_euclid(360.0);
    let pitch = forward.y.clamp(-1.0, 1.0).asin().to_degrees();
    let next = format!("HDG {heading:03.0}   PITCH {pitch:+03.0}");
    for mut label in &mut labels {
        if label.text != next {
            label.text.clone_from(&next);
        }
    }
}

pub(crate) fn spawn_cruise_readout(parent: &mut ChildSpawnerCommands) {
    spawn_readout_text(parent, Readout::Speed, HudInk::readout(TextRole::Display));
    parent
        .spawn(Node {
            flex_direction: FlexDirection::Column,
            ..default()
        })
        .with_children(|units| {
            units.spawn(EngravedLabel::new("u/s").with_ink(LabelInk::Primary));
            units.spawn(EngravedLabel::new("Cruise"));
        });
    parent.spawn((
        Node {
            width: Val::Px(80.0),
            height: Val::Px(20.0),
            ..default()
        },
        DotMatrix::meter(0.0),
        CruiseMeter,
    ));
    parent.spawn((
        Node {
            width: Val::Px(8.0),
            height: Val::Px(8.0),
            ..default()
        },
        StatusLamp {
            tone: LampTone::Live,
            lit: true,
        },
    ));
    spawn_readout_text(parent, Readout::Fps, HudInk::readout(TextRole::Mono));
    parent.spawn(EngravedLabel::new("fps"));
    parent
        .spawn((
            Button,
            ViewerUiButton::TogglePerformancePill,
            cap_seat(32.0),
            CapButton::default(),
        ))
        .with_children(|face| icon(face, &PERFORMANCE, 1.0));
}

fn sync_readout(
    controls: Res<ControlPanelState>,
    folders: Res<FolderControls>,
    navigation: Res<NavigationSettings>,
    performance: Res<PerformanceMetrics>,
    mut text: Query<(&Readout, &mut Text)>,
    mut matrices: Query<&mut DotMatrix, With<CruiseMeter>>,
    mut perf_cap: Query<&mut CapButton, (With<ViewerUiButton>, Without<DockCap>)>,
) {
    for (kind, mut shown) in &mut text {
        let next = match kind {
            Readout::Catalog if controls.is_changed() || folders.is_changed() => {
                let projection = controls
                    .panel()
                    .stats
                    .iter()
                    .find(|stat| {
                        ["model", "projection", "shape"]
                            .iter()
                            .any(|label| stat.label.eq_ignore_ascii_case(label))
                    })
                    .map(|stat| stat.value.as_str())
                    .unwrap_or(&controls.panel().title);
                let counts = format!(
                    "{} items / {} folders",
                    controls.projected_total, folders.folder_count
                );
                if projection.is_empty() {
                    counts
                } else {
                    format!("{counts} / {}", crate::truncate_ui_label(projection, 26))
                }
            }
            Readout::Speed => format!("{:.1}", navigation.status.effective_speed),
            Readout::Fps => format!("{:.0}", performance.fps),
            Readout::Catalog => continue,
        };
        if shown.0 != next {
            shown.0 = next;
        }
    }
    for mut cap in &mut perf_cap {
        if cap.open != performance.metrics_pill_expanded {
            cap.open = performance.metrics_pill_expanded;
        }
    }
    for mut matrix in &mut matrices {
        matrix.set_if_neq(DotMatrix::meter(navigation.status.cruise_pressure));
    }
}

#[derive(Component)]
struct CruiseMeter;

#[derive(Component)]
struct Dock;

#[derive(Component)]
struct DockDrawers;

#[derive(Component)]
pub(crate) struct DockDrawer(pub(crate) DockCap);

#[derive(Component, Clone, Copy)]
pub(crate) enum DockCap {
    Billboards,
    Folders,
    Search,
    Undo,
    Menu,
}

impl DockCap {
    pub(crate) fn drawer(action: ViewerUiButton) -> Option<Self> {
        match action {
            ViewerUiButton::ToggleBillboardsPill => Some(Self::Billboards),
            ViewerUiButton::ToggleFolderPill => Some(Self::Folders),
            ViewerUiButton::ToggleSearchPill => Some(Self::Search),
            _ => None,
        }
    }
}

pub(crate) fn spawn_dock(parent: &mut ChildSpawnerCommands) {
    parent
        .spawn((
            Dock,
            Chassis::dock(),
            chassis_drop_shadow(),
            Node {
                position_type: PositionType::Absolute,
                left: Val::Px(HUD_INSET),
                bottom: Val::Px(HUD_INSET),
                height: Val::Px(HUD_DOCK_HEIGHT),
                align_items: AlignItems::Center,
                padding: UiRect::horizontal(Val::Px(16.0)),
                column_gap: Val::Px(5.0),
                ..default()
            },
            Interaction::default(),
            FocusPolicy::Block,
        ))
        .with_children(|dock| {
            dock.spawn((
                Node {
                    width: Val::Px(24.0),
                    height: Val::Px(48.0),
                    ..default()
                },
                GrilleSlot::default(),
            ));
            for (kind, action, label, image) in [
                (
                    DockCap::Billboards,
                    ViewerUiButton::ToggleBillboardsPill,
                    "Billboards",
                    &BILLBOARDS,
                ),
                (
                    DockCap::Folders,
                    ViewerUiButton::ToggleFolderPill,
                    "Folders",
                    &FOLDERS,
                ),
                (
                    DockCap::Search,
                    ViewerUiButton::ToggleSearchPill,
                    "Search",
                    &SEARCH,
                ),
                (
                    DockCap::Undo,
                    ViewerUiButton::UndoArrangement,
                    "Undo",
                    &UNDO,
                ),
                (DockCap::Menu, ViewerUiButton::PauseMenu, "Menu", &MENU),
            ] {
                dock.spawn(Node {
                    flex_direction: FlexDirection::Column,
                    align_items: AlignItems::Center,
                    row_gap: Val::Px(4.0),
                    flex_basis: Val::Px(0.0),
                    flex_grow: 1.0,
                    min_width: Val::Px(0.0),
                    ..default()
                })
                .with_children(|unit| {
                    let mut seat =
                        unit.spawn((Button, action, kind, cap_seat(52.0), CapButton::default()));
                    if matches!(kind, DockCap::Menu) {
                        // The same cap must stay clickable over the pause scrim.
                        seat.insert(GlobalZIndex(1));
                    }
                    seat.with_children(|face| icon(face, image, 1.75));
                    unit.spawn((
                        Text::new(label),
                        TextFont::default(),
                        TextColor::default(),
                        HudInk::new(TextRole::Control, LabelInk::Primary),
                    ));
                });
            }
        });
}

pub(crate) fn spawn_dock_drawers(
    parent: &mut ChildSpawnerCommands,
    contents: impl FnOnce(&mut ChildSpawnerCommands),
) {
    parent
        .spawn((
            DockDrawers,
            Node {
                position_type: PositionType::Absolute,
                left: Val::Px(HUD_INSET),
                bottom: Val::Px(HUD_INSET + HUD_DOCK_HEIGHT + HUD_GAP),
                align_items: AlignItems::FlexEnd,
                column_gap: Val::Px(HUD_GAP),
                ..default()
            },
        ))
        .with_children(contents);
}

fn cap_seat(side: f32) -> Node {
    Node {
        width: Val::Px(side),
        max_width: Val::Percent(100.0),
        height: Val::Px(side),
        align_items: AlignItems::Center,
        justify_content: JustifyContent::Center,
        ..default()
    }
}

fn fit_dock(
    windows: Query<&Window, With<PrimaryWindow>>,
    mut dock: Query<&mut Node, With<Dock>>,
    mut status: Query<&mut Node, (With<SessionPillLane>, Without<Dock>)>,
) {
    let Ok(window) = windows.single() else { return };
    let size = window.resolution.size();
    let frame = hud_safe_frame(size);
    let rect = hud_dock_rect(size);
    let (left, bottom) = (
        Val::Px(rect.min.x - frame.min.x),
        Val::Px(size.y - rect.max.y),
    );
    let (width, height) = (Val::Px(rect.width()), Val::Px(rect.height()));
    for mut node in &mut dock {
        if (node.left, node.bottom, node.width, node.height) != (left, bottom, width, height) {
            (node.left, node.bottom, node.width, node.height) = (left, bottom, width, height);
        }
    }
    let status_left = rect.max.x + HUD_GAP;
    let status_right =
        hud_gizmo_rect(size).map_or(frame.max.x - HUD_INSET, |gizmo| gizmo.min.x - HUD_GAP);
    let left = Val::Px(status_left - frame.min.x);
    let width = Val::Px((status_right - status_left).max(0.0));
    for mut node in &mut status {
        if (node.left, node.width) != (left, width) {
            (node.left, node.width) = (left, width);
        }
    }
}

fn fit_drawers(
    windows: Query<&Window, With<PrimaryWindow>>,
    drawers: Query<(&DockDrawer, &Node)>,
    mut groups: Query<&mut UiTransform, With<DockDrawers>>,
) {
    let Ok(window) = windows.single() else { return };
    let size = window.resolution.size();
    let frame = hud_safe_frame(size);
    let column_left = frame.max.x - HUD_INSET - READOUT_WIDTH;
    let right = hud_gizmo_rect(size).map_or(column_left, |gizmo| column_left.min(gizmo.min.x));
    let available = (right - frame.min.x - HUD_INSET - HUD_GAP).max(0.0);

    // Keep the Billboards drawer and the Folders/Search stack side by side.
    // Shrink the group only when both columns won't fit at their natural size.
    let mut billboards = 0.0;
    let mut stack: f32 = 0.0;
    for (drawer, node) in &drawers {
        let (Display::Flex, Val::Px(width)) = (node.display, node.width) else {
            continue;
        };
        match drawer.0 {
            DockCap::Billboards => billboards = width,
            _ => stack = stack.max(width),
        }
    }
    let gap = if billboards > 0.0 && stack > 0.0 {
        HUD_GAP
    } else {
        0.0
    };
    let scale = (available / (billboards + stack + gap).max(1.0)).min(1.0);
    // Bevy scales about the node center. Keep the dock-side corner anchored.
    let shift = (1.0 - scale) * 50.0;
    let transform = UiTransform {
        scale: Vec2::splat(scale),
        translation: Val2::percent(-shift, shift),
        ..default()
    };
    for mut group in &mut groups {
        group.set_if_neq(transform);
    }
}

fn sync_caps(
    (edit, experimental): (Res<EditControls>, Res<ExperimentalSettings>),
    folders: Res<FolderControls>,
    search: Res<SearchControls>,
    pause: Res<PauseMenuState>,
    mut caps: Query<(&DockCap, &mut CapButton)>,
    mut drawers: Query<(&DockDrawer, &Children, &mut Node)>,
    bodies: Query<(&ViewerUiPanel, &Node), Without<DockDrawer>>,
) {
    let mut open = [false; 3];
    for (drawer, children, mut node) in &mut drawers {
        let expanded = children.iter().any(|child| {
            bodies.get(child).is_ok_and(|(kind, body)| {
                matches!(
                    kind,
                    ViewerUiPanel::BillboardsExpanded
                        | ViewerUiPanel::FolderExpanded
                        | ViewerUiPanel::SearchExpanded
                ) && body.display != Display::None
            })
        });
        open[drawer.0 as usize] = expanded;
        let display = display_if(expanded);
        if node.display != display {
            node.display = display;
        }
    }
    for (kind, mut face) in &mut caps {
        let next = match kind {
            DockCap::Billboards => {
                panel_cap(open[0], !experimental.splats_active(), HudAccent::Hardware)
            }
            DockCap::Folders => panel_cap(open[1], folders.open_count > 0, HudAccent::Hardware),
            DockCap::Search => panel_cap(open[2], !search.query().is_empty(), HudAccent::Search),
            DockCap::Undo => CapButton {
                disabled: !edit.can_undo,
                ..default()
            },
            DockCap::Menu => panel_cap(pause.paused, pause.paused, HudAccent::Hardware),
        };
        face.set_if_neq(next);
    }
}

fn panel_cap(open: bool, engaged: bool, accent: HudAccent) -> CapButton {
    CapButton {
        engaged,
        open,
        accent,
        led: Some(if engaged || open {
            CapLed::On
        } else {
            CapLed::Off
        }),
        ..default()
    }
}

pub(crate) fn style_pill(parent: &mut ChildSpawnerCommands, floating: bool) {
    let shell = parent.target_entity();
    parent
        .commands()
        .entity(shell)
        .remove::<(BackgroundColor, BorderColor)>()
        .insert((
            if floating {
                Chassis::floating()
            } else {
                Chassis::panel()
            },
            floating_drop_shadow(),
        ));
}

pub(crate) fn style_cruise(parent: &mut ChildSpawnerCommands) {
    let shell = parent.target_entity();
    parent
        .commands()
        .entity(shell)
        .remove::<(BackgroundColor, BorderColor)>()
        .insert((
            Chassis::panel()
                .with_chamfer(Some(Corner::BottomLeft))
                .with_radius(28.0),
            floating_drop_shadow(),
        ));
}

const BRAND: [u16; 9] = [
    0x000, 0x03c, 0x066, 0x0e2, 0x0ea, 0x0e2, 0x066, 0x03c, 0x000,
];
const BILLBOARDS: [u16; 9] = [
    0x000, 0x0ee, 0x0aa, 0x0ee, 0x000, 0x0ee, 0x0aa, 0x0ee, 0x000,
];
const FOLDERS: [u16; 9] = [
    0x000, 0x000, 0x00e, 0x0fa, 0x082, 0x082, 0x0fe, 0x000, 0x000,
];
const SEARCH: [u16; 9] = [
    0x000, 0x01c, 0x022, 0x022, 0x022, 0x05c, 0x080, 0x100, 0x000,
];
const UNDO: [u16; 9] = [
    0x000, 0x008, 0x004, 0x07e, 0x084, 0x088, 0x080, 0x070, 0x000,
];
const MENU: [u16; 9] = [
    0x000, 0x000, 0x0fe, 0x000, 0x0fe, 0x000, 0x0fe, 0x000, 0x000,
];
const PERFORMANCE: [u16; 9] = [
    0x000, 0x000, 0x010, 0x028, 0x1ab, 0x044, 0x000, 0x000, 0x000,
];

// Each row is a nine-pixel mask, least significant bit at the left.
fn icon(parent: &mut ChildSpawnerCommands, rows: &[u16; 9], pitch: f32) {
    parent
        .spawn(Node {
            width: Val::Px(9.0 * pitch),
            height: Val::Px(9.0 * pitch),
            flex_shrink: 0.0,
            ..default()
        })
        .with_children(|glyph| {
            for (y, row) in rows.iter().enumerate() {
                let mut remaining = *row;
                while remaining != 0 {
                    let x = remaining.trailing_zeros();
                    let width = (remaining >> x).trailing_ones();
                    remaining &= !(((1 << width) - 1) << x);
                    glyph.spawn((
                        Node {
                            position_type: PositionType::Absolute,
                            left: Val::Px(x as f32 * pitch),
                            top: Val::Px(y as f32 * pitch),
                            width: Val::Px(width as f32 * pitch),
                            height: Val::Px(pitch),
                            ..default()
                        },
                        BackgroundColor::default(),
                        HudInk {
                            role: TextRole::Control,
                            source: if rows == &BRAND && x + width == 8 {
                                Ink::Accent
                            } else {
                                Ink::Label(LabelInk::Primary)
                            },
                        },
                    ));
                }
            }
        });
}

#[cfg(test)]
mod tests {
    use super::*;
    use bevy::camera::{ComputedCameraValues, RenderTargetInfo};
    use bevy::ecs::system::RunSystemOnce;
    use bevy::input::InputPlugin;
    use bevy::ui::{UiGlobalTransform, UiPlugin};

    #[test]
    fn all_drawers_clear_the_right_column_status_and_gizmo() {
        use crate::session_hud::SessionPill;
        use crate::{HudRightColumn, SessionHudState};

        for (width, height) in [
            (960, 540),
            (1440, 900),
            (1000, 1000),
            (960, 1440),
            (2560, 1080),
        ] {
            let mut app = App::new();
            app.add_plugins((
                MinimalPlugins,
                AssetPlugin::default(),
                ImagePlugin::default(),
                bevy::image::TextureAtlasPlugin,
                bevy::text::TextPlugin,
                TransformPlugin,
                InputPlugin,
                bevy::picking::PickingPlugin,
                bevy::picking::InteractionPlugin,
                UiPlugin,
            ))
            .init_resource::<EditControls>()
            .init_resource::<ExperimentalSettings>()
            .init_resource::<FolderControls>()
            .init_resource::<SearchControls>()
            .init_resource::<PauseMenuState>()
            .init_resource::<crate::TextEntry>()
            .init_resource::<crate::BillboardStats>()
            .init_resource::<crate::BillboardFacingSettings>()
            .init_resource::<crate::BenchmarkControls>()
            .insert_resource(crate::BillboardControls::new(512, 0))
            .insert_resource(crate::DebugSettings {
                debug_pill_expanded: true,
            })
            .insert_resource(SessionHudState {
                status: Some("Session active. Updating catalog.".to_owned()),
            })
            .add_systems(
                Startup,
                (
                    |mut commands: Commands| crate::spawn_viewer_ui(&mut commands),
                    move |mut camera: Single<&mut Camera>| {
                        camera.computed = ComputedCameraValues {
                            target_info: Some(RenderTargetInfo {
                                physical_size: UVec2::new(width, height),
                                scale_factor: 1.0,
                            }),
                            ..default()
                        };
                    },
                )
                    .chain(),
            )
            .add_systems(
                Update,
                (
                    crate::update_billboard_panels,
                    crate::update_folder_panels,
                    crate::update_search_panels,
                    crate::update_debug_panels,
                    crate::update_billboard_text,
                    crate::update_folder_text,
                    crate::update_search_text,
                    crate::update_debug_text,
                    crate::update_session_hud,
                    crate::fit_hud_right_column,
                ),
            )
            .add_systems(
                PostUpdate,
                (sync_caps, fit_drawers, fit_dock)
                    .chain()
                    .before(UiSystems::Prepare),
            );
            app.world_mut().spawn((
                Window {
                    resolution: (width, height).into(),
                    ..default()
                },
                PrimaryWindow,
            ));
            app.update();

            let world = app.world_mut();
            world
                .resource_mut::<crate::BillboardControls>()
                .billboards_pill_expanded = true;
            let mut caps = world.query::<(&DockCap, &mut Interaction)>();
            for (cap, mut interaction) in caps.iter_mut(world) {
                if matches!(cap, DockCap::Folders | DockCap::Search) {
                    *interaction = Interaction::Pressed;
                }
            }
            world.run_system_once(crate::handle_folder_buttons).unwrap();
            world.run_system_once(crate::handle_search_buttons).unwrap();
            app.update();

            let world = app.world_mut();
            let window = Rect::from_corners(Vec2::ZERO, Vec2::new(width as f32, height as f32));
            let gizmo = hud_gizmo_rect(window.size()).unwrap();
            let mut right =
                world.query_filtered::<(&ComputedNode, &UiGlobalTransform), With<HudRightColumn>>();
            let (node, transform) = right.single(world).unwrap();
            let right = rect(node, transform);
            let mut status =
                world.query_filtered::<(&ComputedNode, &UiGlobalTransform), With<SessionPill>>();
            let (node, transform) = status.single(world).unwrap();
            let status = rect(node, transform);
            assert!(
                status.size().cmpgt(Vec2::ZERO).all(),
                "{width}x{height}: status missing"
            );

            let mut drawers =
                world.query_filtered::<(&ComputedNode, &UiGlobalTransform), With<DockDrawer>>();
            assert_eq!(drawers.iter(world).count(), 3);
            for (node, transform) in drawers.iter(world) {
                let drawer = rect(node, transform);
                assert!(
                    drawer.size().cmpgt(Vec2::ZERO).all(),
                    "{width}x{height}: drawer closed"
                );
                assert!(
                    drawer.min.cmpge(window.min).all() && drawer.max.cmple(window.max).all(),
                    "{width}x{height}: drawer {drawer:?} outside window"
                );
                for reserved in [right, status, gizmo] {
                    assert!(
                        !drawer.intersect(reserved).size().cmpgt(Vec2::ZERO).all(),
                        "{width}x{height}: drawer {drawer:?} overlaps {reserved:?}"
                    );
                }
            }
        }
    }

    fn rect(node: &ComputedNode, transform: &UiGlobalTransform) -> Rect {
        let half_size = node.size() * 0.5;
        Rect::from_corners(
            transform.transform_point2(-half_size),
            transform.transform_point2(half_size),
        )
    }
}
