//! The size of the interface (General > Display > UI size), on top of the
//! desktop's own scale.
//!
//! The setting becomes the window's scale factor, once per frame, so the
//! window's logical pixels are the interface's pixels: its layout, the pointer
//! over it and everything placed against the window agree by construction.
//! What is drawn in the scene works in rendered pixels and keeps its size.
//! The few things outside the interface that need the desktop's own pixels
//! read them from [`InterfaceScale`].

use bevy::ecs::message::MessageUpdateSystems;
use bevy::prelude::*;
use bevy::window::{
    PrimaryWindow, WindowBackendScaleFactorChanged, WindowCreated, WindowScaleFactorChanged,
};

use crate::hud_style::{HudKey, TextRole};
use crate::kit::{spawn_key, KeySize};
use crate::menu_style::{spawn_slider_with_head, ActiveMenuSlider, MenuInk, MenuText};
use crate::text_entry::{TextEntry, TextEntryBox, TextEntryTarget};
use crate::text_field_view::{spawn_text_field, FieldWidth, TextField, TextFieldBinding};
use crate::{
    dragged_sliders, set_text_if_neq, ButtonInteractionQuery, MenuSliderQuery, UiPointerInput,
    UiTextQuery, ViewerUiButton, ViewerUiPanel, ViewerUiText,
};

/// The smallest window, in interface pixels, the interface is made for.
pub const MIN_INTERFACE_SIZE: Vec2 = Vec2::new(960.0, 540.0);

/// How large the user wants the interface, in percent.
#[derive(Resource, Clone, Copy, Debug, PartialEq, Eq)]
pub struct UiSize(u16);

impl Default for UiSize {
    fn default() -> Self {
        Self(100)
    }
}

impl UiSize {
    const MIN: u16 = 75;
    const MAX: u16 = 200;
    const STEP: u16 = 5;

    /// The size nearest to `percent` that can be picked.
    pub fn new(percent: f32) -> Self {
        if !percent.is_finite() {
            return Self::default();
        }
        let step = f32::from(Self::STEP);
        let percent = percent.clamp(f32::from(Self::MIN), f32::from(Self::MAX));
        Self(((percent / step).round() * step) as u16)
    }

    pub fn percent(self) -> u16 {
        self.0
    }

    fn typed(text: &str) -> Option<Self> {
        let number: f32 = text.trim().trim_end_matches('%').trim_end().parse().ok()?;
        number.is_finite().then(|| Self::new(number))
    }

    fn from_slider(fraction: f32) -> Self {
        let (min, max) = (f32::from(Self::MIN), f32::from(Self::MAX));
        Self::new(min + fraction * (max - min))
    }

    pub(crate) fn slider_percent(self) -> f32 {
        f32::from(self.0 - Self::MIN) / f32::from(Self::MAX - Self::MIN) * 100.0
    }

    /// The size shown in a window of `desktop_size` desktop pixels: as large as
    /// picked, but never so large that less than [`MIN_INTERFACE_SIZE`] is left
    /// and parts of the interface, this setting among them, could not be
    /// reached.
    fn shown_in(self, desktop_size: Vec2) -> Self {
        let room = (desktop_size / MIN_INTERFACE_SIZE).min_element() * 100.0;
        // A window of exactly that size has room, whatever the division gives.
        let steps = (room / f32::from(Self::STEP) + 1e-3).floor();
        let most = (steps * f32::from(Self::STEP)).clamp(100.0, f32::from(Self::MAX));
        Self(self.0.min(most as u16))
    }
}

/// The scale the interface is drawn at, and the part of it that is the
/// desktop's.
#[derive(Resource, Clone, Copy, Debug, PartialEq)]
pub struct InterfaceScale {
    desktop: f32,
    shown: UiSize,
}

impl Default for InterfaceScale {
    fn default() -> Self {
        Self::new(1.0, UiSize::default())
    }
}

impl InterfaceScale {
    pub fn new(desktop: f32, shown: UiSize) -> Self {
        Self { desktop, shown }
    }

    /// Rendered pixels per desktop pixel.
    pub fn desktop(self) -> f32 {
        self.desktop
    }

    /// Desktop pixels per interface pixel.
    pub fn ui(self) -> f32 {
        f32::from(self.shown.0) / 100.0
    }

    /// The window's size in the desktop's pixels.
    pub fn desktop_size(self, window: &Window) -> Vec2 {
        window.resolution.physical_size().as_vec2() / self.desktop
    }
}

/// Draws the interface at the size the user picked.
pub struct UiSizePlugin;

impl Plugin for UiSizePlugin {
    fn build(&self, app: &mut App) {
        app.init_resource::<InterfaceScale>()
            .init_resource::<DesktopScale>()
            // The desktop's scale has changed: before anything reads the window.
            .add_systems(
                First,
                (follow_desktop_scale, apply_ui_size)
                    .chain()
                    .after(MessageUpdateSystems),
            )
            // The user's size has: before the window tells of the pointer
            // again, so that it does so in the pixels it is then read in.
            .add_systems(Last, apply_ui_size);
    }
}

/// The desktop's own scale, once the window is open.
#[derive(Resource, Default)]
struct DesktopScale(Option<f32>);

fn follow_desktop_scale(
    mut created: MessageReader<WindowCreated>,
    mut changes: MessageReader<WindowBackendScaleFactorChanged>,
    mut desktop: ResMut<DesktopScale>,
    windows: Query<(Entity, &Window), With<PrimaryWindow>>,
) {
    let Ok((entity, window)) = windows.single() else {
        return;
    };
    // The window opens at the size it asks for only while its scale is the
    // desktop's, so nothing is touched before that.
    if created.read().any(|event| event.window == entity) {
        desktop.0 = Some(window.resolution.base_scale_factor());
    }
    if let Some(event) = changes.read().filter(|event| event.window == entity).last() {
        desktop.0 = Some(event.scale_factor as f32);
    }
}

/// Draws the interface at the desktop's scale times the user's.
///
/// It sets the scale factor the backend otherwise reports, not Bevy's
/// override: Bevy resizes a window whose override changes.
fn apply_ui_size(
    size: Res<UiSize>,
    desktop: Res<DesktopScale>,
    mut rescaled: MessageWriter<WindowScaleFactorChanged>,
    mut scale: ResMut<InterfaceScale>,
    mut windows: Query<(Entity, &mut Window), With<PrimaryWindow>>,
) {
    let Ok((entity, mut window)) = windows.single_mut() else {
        return;
    };
    let Some(desktop) = desktop.0.filter(|desktop| *desktop > 0.0) else {
        return;
    };
    let physical = window.resolution.physical_size().as_vec2();
    let next = InterfaceScale::new(desktop, size.shown_in(physical / desktop));
    scale.set_if_neq(next);
    let factor = desktop * next.ui();
    if window.resolution.base_scale_factor() != factor {
        window.resolution.set_scale_factor(factor);
        rescaled.write(WindowScaleFactorChanged {
            window: entity,
            scale_factor: f64::from(factor),
        });
    }
}

/// The UI size row: its value in a box to type in, the way back to 100%, and
/// the slider.
pub(crate) fn spawn_ui_size_row(parent: &mut ChildSpawnerCommands) {
    spawn_slider_with_head(
        parent,
        |column| {
            column
                .spawn(Node {
                    width: Val::Percent(100.0),
                    align_items: AlignItems::Center,
                    column_gap: Val::Px(8.0),
                    ..default()
                })
                .with_children(|head| {
                    head.spawn((Text::new("UI size"), MenuText::body(MenuInk::PRIMARY)));
                    head.spawn((
                        Text::default(),
                        MenuText::new(TextRole::Control, MenuInk::MUTED),
                        TextLayout::new_with_justify(Justify::Right),
                        ViewerUiText::UiSizeNote,
                        Node {
                            flex_grow: 1.0,
                            flex_shrink: 1.0,
                            ..default()
                        },
                    ));
                    spawn_text_field(
                        head,
                        TextField::new(TextFieldBinding::Entry(TextEntryTarget::UiSize), "100%")
                            .mono()
                            .in_row(FieldWidth::Fixed(64.0, 64.0)),
                        (
                            ViewerUiButton::UiSizeEdit,
                            TextEntryBox(TextEntryTarget::UiSize),
                        ),
                        ViewerUiText::UiSizeValue,
                    );
                    spawn_key(
                        head,
                        HudKey::raised(),
                        KeySize::Row.node(),
                        ViewerUiButton::ResetUiSize,
                        Text::new("Reset"),
                    );
                });
        },
        ViewerUiButton::SetUiSizeFromSlider,
        ViewerUiPanel::UiSizeFill,
    );
}

pub fn handle_ui_size_controls(
    mut size: ResMut<UiSize>,
    mut text_entry: ResMut<TextEntry>,
    pointer: UiPointerInput,
    active_slider: Option<Res<ActiveMenuSlider>>,
    sliders: MenuSliderQuery,
    buttons: ButtonInteractionQuery,
) {
    for (button, fraction) in dragged_sliders(
        &sliders,
        pointer.primary_pressed(),
        active_slider.as_deref(),
    ) {
        if matches!(button, ViewerUiButton::SetUiSizeFromSlider) {
            size.set_if_neq(UiSize::from_slider(fraction));
        }
    }
    if let Some(typed) = text_entry.take_submitted(TextEntryTarget::UiSize) {
        if let Some(typed) = UiSize::typed(&typed) {
            size.set_if_neq(typed);
        }
    }
    for (interaction, button) in &buttons {
        if *interaction != Interaction::Pressed {
            continue;
        }
        match button {
            ViewerUiButton::UiSizeEdit if text_entry.editing() != Some(TextEntryTarget::UiSize) => {
                text_entry.begin(TextEntryTarget::UiSize, &size.percent().to_string());
            }
            ViewerUiButton::ResetUiSize => {
                size.set_if_neq(UiSize::default());
            }
            _ => {}
        }
    }
}

pub fn update_ui_size_text(
    size: Res<UiSize>,
    scale: Res<InterfaceScale>,
    text_entry: Res<TextEntry>,
    mut texts: UiTextQuery,
    mut keys: Query<(&ViewerUiButton, &mut HudKey)>,
) {
    for (mut text, kind) in &mut texts {
        match kind {
            ViewerUiText::UiSizeValue => {
                let shown = format!("{}%", size.percent());
                let typed = text_entry.before_text(TextEntryTarget::UiSize);
                set_text_if_neq(&mut text, typed.unwrap_or(&shown));
            }
            ViewerUiText::UiSizeNote => {
                let note = if scale.shown == *size {
                    String::new()
                } else {
                    format!("{}% fits this window", scale.shown.percent())
                };
                set_text_if_neq(&mut text, note);
            }
            _ => {}
        }
    }
    for (button, mut key) in &mut keys {
        if matches!(button, ViewerUiButton::ResetUiSize) {
            let next = key.with_disabled(*size == UiSize::default());
            key.set_if_neq(next);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shown(percent: f32, width: f32, height: f32) -> u16 {
        UiSize::new(percent)
            .shown_in(Vec2::new(width, height))
            .percent()
    }

    #[test]
    fn the_interface_never_gets_less_room_than_it_is_made_for() {
        assert_eq!(shown(200.0, 5120.0, 1440.0), 200);
        assert_eq!(shown(200.0, 1920.0, 1080.0), 200);
        assert_eq!(shown(200.0, 1280.0, 720.0), 130);
        assert_eq!(shown(75.0, 1280.0, 720.0), 75);
        // A window smaller than that takes nothing from the usual size.
        for size in [75, 80, 100] {
            assert_eq!(shown(f32::from(size), 640.0, 400.0), size);
        }
        for percent in (75..=200).step_by(5) {
            for (width, height) in [(960.0, 540.0), (1366.0, 768.0), (1100.0, 2000.0)] {
                let ui = f32::from(shown(percent as f32, width, height)) / 100.0;
                let left = Vec2::new(width, height) / ui;
                assert!(left.cmpge(MIN_INTERFACE_SIZE - 0.01).all(), "{left}");
            }
        }
    }

    #[test]
    fn typing_picks_the_nearest_size_and_ignores_what_is_none() {
        for (typed, expected) in [
            ("150", Some(150)),
            (" 142 % ", Some(140)),
            ("1000", Some(200)),
            ("-3", Some(75)),
            ("", None),
            ("big", None),
            ("inf", None),
        ] {
            assert_eq!(UiSize::typed(typed).map(UiSize::percent), expected);
        }
        for percent in (75..=200).step_by(5) {
            let size = UiSize::new(percent as f32);
            assert_eq!(UiSize::from_slider(size.slider_percent() / 100.0), size);
        }
        assert_eq!(UiSize::new(f32::NAN), UiSize::default());
    }

    fn window(app: &mut App) -> Mut<'_, Window> {
        let world = app.world_mut();
        world
            .query_filtered::<&mut Window, With<PrimaryWindow>>()
            .single_mut(world)
            .unwrap()
    }

    /// A 2560x1440 window on a desktop at 125%.
    fn sized_app(percent: f32) -> (App, Entity) {
        let mut app = App::new();
        app.add_message::<WindowCreated>()
            .add_message::<WindowBackendScaleFactorChanged>()
            .add_message::<WindowScaleFactorChanged>()
            .insert_resource(UiSize::new(percent))
            .add_plugins(UiSizePlugin);
        let mut window = Window {
            resolution: bevy::window::WindowResolution::new(2560, 1440),
            ..default()
        };
        window.resolution.set_scale_factor(1.25);
        let entity = app.world_mut().spawn((window, PrimaryWindow)).id();
        (app, entity)
    }

    #[test]
    fn the_window_takes_the_desktops_scale_times_the_users() {
        let (mut app, entity) = sized_app(150.0);
        app.update();
        assert_eq!(window(&mut app).scale_factor(), 1.25, "not opened yet");

        app.world_mut()
            .write_message(WindowCreated { window: entity });
        for _ in 0..3 {
            app.update();
            assert_eq!(window(&mut app).scale_factor(), 1.25 * 1.5);
        }
        let physical = UVec2::new(2560, 1440);
        assert_eq!(window(&mut app).resolution.physical_size(), physical);
        assert_eq!(window(&mut app).resolution.scale_factor_override(), None);

        // The desktop's scale changes, to the very scale now in use.
        window(&mut app).resolution.set_scale_factor(1.875);
        app.world_mut()
            .write_message(WindowBackendScaleFactorChanged {
                window: entity,
                scale_factor: 1.875,
            });
        app.update();
        // 2560 / 1.875 leaves room for 140%.
        let scale = *app.world().resource::<InterfaceScale>();
        assert_eq!((scale.desktop(), scale.ui()), (1.875, 1.4));
        assert_eq!(window(&mut app).scale_factor(), 1.875 * 1.4);

        // A small window holds the size back, and a large one gives it again.
        for (width, ui) in [(1800, 1.0), (3840, 1.5)] {
            window(&mut app)
                .resolution
                .set_physical_resolution(width, width * 9 / 16);
            app.update();
            assert_eq!(window(&mut app).scale_factor(), 1.875 * ui);
            let scale = *app.world().resource::<InterfaceScale>();
            let size = scale.desktop_size(&window(&mut app));
            assert!((size.x - width as f32 / 1.875).abs() < 0.01);
        }
        app.world_mut().insert_resource(UiSize::default());
        app.update();
        assert_eq!(window(&mut app).scale_factor(), 1.875);
    }

    /// While the slider is dragged, the scale changes between one report of the
    /// pointer and the next.
    #[test]
    fn the_pointer_stays_where_it_is_when_the_size_changes() {
        let (mut app, entity) = sized_app(100.0);
        app.add_plugins((bevy::input::InputPlugin, crate::InputFramesPlugin));
        #[derive(Resource, Default)]
        struct Seen(Option<Vec2>);
        app.init_resource::<Seen>().add_systems(
            Update,
            |windows: Query<&Window>, mut size: ResMut<UiSize>, mut seen: ResMut<Seen>| {
                seen.0 = windows.single().unwrap().physical_cursor_position();
                let next = if size.percent() == 100 { 150.0 } else { 100.0 };
                *size = UiSize::new(next);
            },
        );
        app.world_mut()
            .write_message(WindowCreated { window: entity });
        app.update();
        for x in [900.0, 910.0, 905.0, 950.0] {
            // As Bevy hands on what the window reports.
            let at = Vec2::new(x, 700.0);
            let mut window = window(&mut app);
            window.set_physical_cursor_position(Some(at.as_dvec2()));
            let position = window.cursor_position().unwrap();
            app.world_mut()
                .write_message(bevy::window::WindowEvent::from(bevy::window::CursorMoved {
                    window: entity,
                    position,
                    delta: None,
                }));
            app.update();
            let seen = app.world().resource::<Seen>().0.unwrap();
            assert!(seen.distance(at) < 0.01, "{at} was read as {seen}");
        }
    }

    /// What is typed is taken when the box is left, and Reset goes back.
    #[test]
    fn the_box_and_the_reset_key_change_the_size() {
        let mut app = App::new();
        app.init_resource::<UiSize>()
            .init_resource::<InterfaceScale>()
            .init_resource::<TextEntry>()
            .add_systems(
                Update,
                (handle_ui_size_controls, update_ui_size_text).chain(),
            );
        let size = |app: &App| app.world().resource::<UiSize>().percent();
        for button in [ViewerUiButton::UiSizeEdit, ViewerUiButton::ResetUiSize] {
            app.world_mut()
                .spawn((Button, button, HudKey::raised(), Interaction::None));
        }
        let press = |app: &mut App, wanted: fn(&ViewerUiButton) -> bool| {
            let world = app.world_mut();
            for (button, mut interaction) in world
                .query::<(&ViewerUiButton, &mut Interaction)>()
                .iter_mut(world)
            {
                interaction.set_if_neq(if wanted(button) {
                    Interaction::Pressed
                } else {
                    Interaction::None
                });
            }
            app.update();
        };
        press(&mut app, |button| {
            matches!(button, ViewerUiButton::UiSizeEdit)
        });
        let mut entry = app.world_mut().resource_mut::<TextEntry>();
        assert_eq!(entry.text(TextEntryTarget::UiSize), Some("100"));
        entry.begin(TextEntryTarget::UiSize, "165");
        app.update();
        assert_eq!(size(&app), 100, "still typing");
        app.world_mut().resource_mut::<TextEntry>().commit_on_blur();
        app.update();
        assert_eq!(size(&app), 165);
        press(&mut app, |button| {
            matches!(button, ViewerUiButton::ResetUiSize)
        });
        assert_eq!(size(&app), 100);
    }
}
