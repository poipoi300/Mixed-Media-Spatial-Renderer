//! HUD style gallery: every themed primitive over an animated backdrop.
//!
//! ```sh
//! cargo run -p spatial_viewer_ui --example hud_gallery -- [--preset classic]
//!     [--theme path/to/theme.json] [--scale 2]
//! ```
//!
//! Press `T` to switch presets live.

use std::path::PathBuf;

use bevy::prelude::*;
use bevy::window::WindowResolution;
use spatial_theme::{Theme, ThemeRegistry, CLASSIC_PRESET_ID, DEFAULT_PRESET_ID};
use spatial_viewer_ui::hud_style::{
    chassis_drop_shadow, ui_color, CapAccent, CapButton, CapLed, CapState, Chassis, ColumnLevel,
    DotMatrix, HudFonts, HudStylePlugin, HudTheme, TextRole, NEEDLE_OVERHANG_PX,
};

/// Command-line options.
#[derive(Resource, Debug, Default)]
struct Options {
    preset: Option<String>,
    theme: Option<PathBuf>,
    scale: Option<f32>,
}

impl Options {
    fn parse() -> Self {
        let mut options = Self::default();
        let mut args = std::env::args().skip(1);
        while let Some(flag) = args.next() {
            let value = args.next();
            match (flag.as_str(), value) {
                ("--preset", Some(value)) => options.preset = Some(value),
                ("--theme", Some(value)) => options.theme = Some(value.into()),
                ("--scale", Some(value)) => options.scale = value.parse().ok(),
                (flag, _) => eprintln!("Ignoring unknown or incomplete option {flag}"),
            }
        }
        options
    }
}

/// Text restyled from the theme when it changes.
#[derive(Component, Clone, Copy)]
struct Ink {
    role: TextRole,
    tone: Tone,
}

/// Theme color a text node uses.
#[derive(Clone, Copy)]
enum Tone {
    Primary,
    Secondary,
    Label,
    Readout,
    Lit,
}

/// A backdrop card that drifts behind the HUD.
#[derive(Component)]
struct Drift {
    origin: Vec2,
    phase: f32,
}

fn main() {
    let options = Options::parse();
    let mut resolution = WindowResolution::new(1440, 900);
    if let Some(scale) = options.scale {
        resolution = resolution.with_scale_factor_override(scale);
    }
    App::new()
        .add_plugins(DefaultPlugins.set(WindowPlugin {
            primary_window: Some(Window {
                title: "HUD gallery".into(),
                resolution,
                ..default()
            }),
            ..default()
        }))
        .add_plugins(HudStylePlugin {
            user_theme_path: options.theme.clone(),
        })
        .insert_resource(options)
        .add_systems(Startup, (apply_preset, spawn_gallery).chain())
        .add_systems(Update, (drift, toggle_preset, restyle_text))
        .run();
}

fn apply_preset(options: Res<Options>, mut theme: ResMut<HudTheme>) {
    let Some(id) = options.preset.as_deref() else {
        return;
    };
    match ThemeRegistry::get(id) {
        Some(preset) => *theme = HudTheme(preset),
        None => eprintln!("Unknown preset {id}"),
    }
}

fn toggle_preset(keys: Res<ButtonInput<KeyCode>>, mut theme: ResMut<HudTheme>) {
    if !keys.just_pressed(KeyCode::KeyT) {
        return;
    }
    let next = if theme.preset_id == DEFAULT_PRESET_ID {
        CLASSIC_PRESET_ID
    } else {
        DEFAULT_PRESET_ID
    };
    if let Some(preset) = ThemeRegistry::get(next) {
        *theme = HudTheme(preset);
    }
}

fn tone_color(theme: &Theme, tone: Tone) -> Color {
    ui_color(match tone {
        Tone::Primary => theme.ink.primary,
        Tone::Secondary => theme.ink.secondary,
        Tone::Label => theme.section.header,
        Tone::Readout => theme.meter.matrix.readout,
        Tone::Lit => theme.search.highlight,
    })
}

fn restyle_text(
    theme: Res<HudTheme>,
    fonts: Res<HudFonts>,
    mut texts: Query<(&Ink, &mut TextFont, &mut TextColor)>,
    mut backdrop: Query<&mut BackgroundGradient, Without<Drift>>,
) {
    if !theme.is_changed() {
        return;
    }
    for (ink, mut font, mut color) in &mut texts {
        *font = fonts.text_font(&theme, ink.role);
        color.0 = tone_color(&theme, ink.tone);
    }
    for mut gradient in &mut backdrop {
        *gradient = void_gradient(&theme);
    }
}

fn void_gradient(theme: &Theme) -> BackgroundGradient {
    let void = theme.void.background;
    BackgroundGradient::from(LinearGradient::to_bottom(vec![
        ui_color(void.top).into(),
        ui_color(void.bottom).into(),
    ]))
}

fn text(commands: &mut ChildSpawnerCommands, value: &str, role: TextRole, tone: Tone) {
    commands.spawn((
        Text::new(value),
        TextFont::default(),
        TextColor::default(),
        Ink { role, tone },
    ));
}

/// Uppercase label with the design's letter tracking: Bevy text has no
/// letter spacing, so each glyph is its own node.
fn engraved(commands: &mut ChildSpawnerCommands, value: &str, tracking: f32) {
    commands
        .spawn(Node {
            column_gap: Val::Px(tracking),
            ..default()
        })
        .with_children(|row| {
            for glyph in value.chars() {
                row.spawn((
                    Text::new(glyph.to_string()),
                    TextFont::default(),
                    TextColor::default(),
                    TextShadow {
                        offset: Vec2::new(0.0, 1.0),
                        color: Color::srgba(0.0, 0.0, 0.0, 0.8),
                    },
                    Ink {
                        role: TextRole::Label,
                        tone: Tone::Label,
                    },
                ));
            }
        });
}

fn spawn_gallery(mut commands: Commands, theme: Res<HudTheme>) {
    commands.spawn(Camera2d);
    commands
        .spawn((
            Node {
                width: Val::Percent(100.0),
                height: Val::Percent(100.0),
                ..default()
            },
            void_gradient(&theme),
        ))
        .with_children(|root| {
            spawn_backdrop(root);
            root.spawn(Node {
                position_type: PositionType::Absolute,
                left: Val::Px(20.0),
                bottom: Val::Px(20.0),
                flex_direction: FlexDirection::Column,
                row_gap: Val::Px(14.0),
                ..default()
            })
            .with_children(|stack| {
                spawn_panel(stack, theme.typography.uppercase_tracking_px);
                spawn_dock(stack);
            });
        });
}

fn spawn_backdrop(root: &mut ChildSpawnerCommands) {
    let cards = [
        (Vec2::new(120.0, 80.0), Color::srgb(0.85, 0.42, 0.36)),
        (Vec2::new(480.0, 260.0), Color::srgb(0.35, 0.75, 0.40)),
        (Vec2::new(820.0, 120.0), Color::srgb(0.45, 0.35, 0.85)),
        (Vec2::new(300.0, 520.0), Color::srgb(0.25, 0.60, 0.90)),
        (Vec2::new(640.0, 600.0), Color::srgb(0.90, 0.75, 0.30)),
        (Vec2::new(1100.0, 420.0), Color::srgb(0.85, 0.35, 0.75)),
    ];
    for (index, (origin, color)) in cards.into_iter().enumerate() {
        root.spawn((
            Node {
                position_type: PositionType::Absolute,
                width: Val::Px(150.0),
                height: Val::Px(110.0),
                border_radius: BorderRadius::all(Val::Px(8.0)),
                ..default()
            },
            BackgroundColor(color),
            Drift {
                origin,
                phase: index as f32 * 1.3,
            },
        ));
    }
}

fn drift(time: Res<Time>, mut cards: Query<(&Drift, &mut Node)>) {
    let t = time.elapsed_secs() * 0.35;
    for (card, mut node) in &mut cards {
        let offset = Vec2::new(
            (t + card.phase).sin() * 160.0,
            (t * 0.8 + card.phase).cos() * 90.0,
        );
        let position = card.origin + offset;
        node.left = Val::Px(position.x);
        node.top = Val::Px(position.y);
    }
}

const PANEL_WIDTH: f32 = 724.0;

fn spawn_panel(stack: &mut ChildSpawnerCommands, tracking: f32) {
    let grille = Rect::new(250.0, 19.0, PANEL_WIDTH - 110.0, 33.0);
    stack
        .spawn((
            Node {
                width: Val::Px(PANEL_WIDTH),
                flex_direction: FlexDirection::Column,
                padding: UiRect::new(Val::Px(14.0), Val::Px(14.0), Val::Px(12.0), Val::Px(12.0)),
                row_gap: Val::Px(10.0),
                border_radius: BorderRadius::all(Val::Px(26.0)),
                ..default()
            },
            Chassis::panel().with_grille(grille, 0.15),
            chassis_drop_shadow(),
        ))
        .with_children(|panel| {
            panel
                .spawn(Node {
                    height: Val::Px(28.0),
                    align_items: AlignItems::Center,
                    padding: UiRect::left(Val::Px(8.0)),
                    ..default()
                })
                .with_children(|head| engraved(head, "AXIS & SEARCH PATCHBAY", tracking));
            panel
                .spawn(Node {
                    column_gap: Val::Px(14.0),
                    ..default()
                })
                .with_children(|grid| {
                    spawn_axes_tray(grid, tracking);
                    spawn_search_tray(grid, tracking);
                });
            panel
                .spawn(Node {
                    column_gap: Val::Px(10.0),
                    padding: UiRect::left(Val::Px(8.0)),
                    ..default()
                })
                .with_children(|foot| {
                    text(
                        foot,
                        "Glyphs ↔ é ü 日本 — …",
                        TextRole::Body,
                        Tone::Secondary,
                    );
                    text(foot, "↔ é ü 日本 — …", TextRole::Mono, Tone::Secondary);
                    text(foot, "↔ é ü — 0.9", TextRole::Label, Tone::Secondary);
                });
        });
}

fn tray<'a>(grid: &'a mut ChildSpawnerCommands, grow: f32) -> EntityCommands<'a> {
    grid.spawn((
        Node {
            flex_grow: grow,
            flex_basis: Val::Px(0.0),
            flex_direction: FlexDirection::Column,
            padding: UiRect::all(Val::Px(12.0)),
            row_gap: Val::Px(10.0),
            ..default()
        },
        Chassis::tray(),
    ))
}

fn spawn_axes_tray(grid: &mut ChildSpawnerCommands, tracking: f32) {
    tray(grid, 1.2).with_children(|tray| {
        engraved(tray, "AXES", tracking);
        tray.spawn(Node {
            column_gap: Val::Px(8.0),
            align_items: AlignItems::Center,
            ..default()
        })
        .with_children(|row| {
            row.spawn((
                Node {
                    padding: UiRect::axes(Val::Px(14.0), Val::Px(6.0)),
                    border_radius: BorderRadius::all(Val::Px(11.0)),
                    ..default()
                },
                Chassis::raised(),
            ))
            .with_children(|key| text(key, "PCA 3D", TextRole::Control, Tone::Primary));
            row.spawn((
                Node {
                    flex_grow: 1.0,
                    height: Val::Px(30.0),
                    align_items: AlignItems::Center,
                    padding: UiRect::horizontal(Val::Px(12.0)),
                    ..default()
                },
                Chassis::well(),
            ))
            .with_children(|well| text(well, "warm sunlit", TextRole::Body, Tone::Primary));
        });
        labelled_meter(tray, "PC1", DotMatrix::meter(0.243), "24.3%");
        labelled_meter(tray, "VAR", variance_bars(), "51.8%");
        labelled_meter(tray, "LIVE", spark_meter(), "88 ms");
    });
}

fn labelled_meter(tray: &mut ChildSpawnerCommands, label: &str, matrix: DotMatrix, value: &str) {
    tray.spawn(Node {
        column_gap: Val::Px(10.0),
        align_items: AlignItems::Center,
        ..default()
    })
    .with_children(|row| {
        row.spawn(Node {
            width: Val::Px(40.0),
            ..default()
        })
        .with_children(|cell| text(cell, label, TextRole::Mono, Tone::Primary));
        row.spawn((
            Node {
                flex_grow: 1.0,
                height: Val::Px(18.0),
                ..default()
            },
            matrix,
        ));
        text(row, value, TextRole::Mono, Tone::Readout);
    });
}

/// Three variance segments in the ramp's tones, separated by dark columns.
fn variance_bars() -> DotMatrix {
    let segments = [(0, 12), (1, 8), (2, 6)];
    let mut levels = Vec::new();
    for (tone, width) in segments {
        levels.extend(std::iter::repeat_n(ColumnLevel { level: 1.0, tone }, width));
        levels.push(ColumnLevel { level: 0.0, tone });
    }
    levels.extend(std::iter::repeat_n(
        ColumnLevel {
            level: 0.0,
            tone: 0,
        },
        24,
    ));
    DotMatrix::levels(levels)
}

/// A spark meter: per-column heights.
fn spark_meter() -> DotMatrix {
    let levels = (0..40)
        .map(|column| {
            let x = column as f32 * 0.45;
            let level = 0.5 + 0.35 * x.sin() + 0.15 * (x * 2.7).cos();
            ColumnLevel {
                level,
                tone: if level > 0.8 { 0 } else { 1 },
            }
        })
        .collect();
    DotMatrix::levels(levels)
}

fn spawn_search_tray(grid: &mut ChildSpawnerCommands, tracking: f32) {
    tray(grid, 1.0).with_children(|tray| {
        engraved(tray, "SEMANTIC SEARCH", tracking);
        fader(tray, "Cutaway slice", "2.0 cells", DotMatrix::slider(0.25));
        let mut hovered = DotMatrix::slider(0.48);
        hovered.emphasis = 1.0;
        fader(tray, "Top K", "25", hovered);
    });
}

fn fader(tray: &mut ChildSpawnerCommands, label: &str, value: &str, slider: DotMatrix) {
    tray.spawn(Node {
        flex_direction: FlexDirection::Column,
        row_gap: Val::Px(7.0 - NEEDLE_OVERHANG_PX),
        ..default()
    })
    .with_children(|fader| {
        fader
            .spawn(Node {
                justify_content: JustifyContent::SpaceBetween,
                ..default()
            })
            .with_children(|head| {
                text(head, label, TextRole::Control, Tone::Secondary);
                text(head, value, TextRole::Mono, Tone::Readout);
            });
        fader.spawn((
            Node {
                height: Val::Px(24.0 + 2.0 * NEEDLE_OVERHANG_PX),
                ..default()
            },
            slider,
        ));
    });
}

fn spawn_dock(stack: &mut ChildSpawnerCommands) {
    let grille = Rect::new(272.0, 22.0, 296.0, 74.0);
    stack
        .spawn((
            Node {
                width: Val::Px(PANEL_WIDTH),
                height: Val::Px(96.0),
                align_items: AlignItems::Center,
                padding: UiRect::horizontal(Val::Px(14.0)),
                column_gap: Val::Px(14.0),
                border_radius: BorderRadius::all(Val::Px(44.0)),
                ..default()
            },
            Chassis::dock().with_grille(grille, 0.0),
            chassis_drop_shadow(),
        ))
        .with_children(|dock| {
            spawn_readout(dock);
            dock.spawn(Node {
                width: Val::Px(30.0),
                ..default()
            });
            let caps = [
                (
                    "Billboards",
                    "#",
                    CapState::Pressed,
                    CapAccent::Hardware,
                    Some(CapLed::On),
                ),
                (
                    "Folders",
                    "/",
                    CapState::Hover,
                    CapAccent::Hardware,
                    Some(CapLed::Off),
                ),
                (
                    "Search",
                    "?",
                    CapState::Pressed,
                    CapAccent::Search,
                    Some(CapLed::On),
                ),
                ("Undo", "<", CapState::Disabled, CapAccent::Hardware, None),
                ("Menu", "=", CapState::Idle, CapAccent::Hardware, None),
            ];
            for (label, icon, state, accent, led) in caps {
                spawn_cap(dock, label, icon, CapButton { state, accent, led });
            }
        });
}

fn spawn_readout(dock: &mut ChildSpawnerCommands) {
    dock.spawn((
        Node {
            width: Val::Px(240.0),
            height: Val::Px(62.0),
            align_items: AlignItems::Center,
            padding: UiRect::horizontal(Val::Px(16.0)),
            column_gap: Val::Px(12.0),
            border_radius: BorderRadius::all(Val::Px(22.0)),
            ..default()
        },
        Chassis::well(),
    ))
    .with_children(|well| {
        text(well, "19.2", TextRole::Display, Tone::Readout);
        well.spawn(Node {
            flex_direction: FlexDirection::Column,
            ..default()
        })
        .with_children(|units| {
            text(units, "u/s", TextRole::Mono, Tone::Primary);
            text(units, "CRUISE", TextRole::Label, Tone::Secondary);
        });
        text(well, "52 fps", TextRole::Mono, Tone::Lit);
    });
}

fn spawn_cap(dock: &mut ChildSpawnerCommands, label: &str, icon: &str, cap: CapButton) {
    dock.spawn(Node {
        width: Val::Px(66.0),
        flex_direction: FlexDirection::Column,
        align_items: AlignItems::Center,
        row_gap: Val::Px(7.0),
        ..default()
    })
    .with_children(|unit| {
        unit.spawn((
            Node {
                width: Val::Px(52.0),
                height: Val::Px(52.0),
                justify_content: JustifyContent::Center,
                align_items: AlignItems::Center,
                ..default()
            },
            cap,
        ))
        .with_children(|seat| text(seat, icon, TextRole::Title, Tone::Primary));
        text(unit, label, TextRole::Control, Tone::Primary);
    });
}
