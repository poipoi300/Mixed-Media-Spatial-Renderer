//! The resolved HUD theme as an ECS resource.
//!
//! Layers, lowest first: the default preset, the optional user theme file,
//! then the theme the active control panel's server supplies. The resolved
//! [`HudTheme`] is only written when its tokens change, so
//! `Res<HudTheme>::is_changed()` is the signal widgets restyle on.

use std::collections::HashSet;
use std::io;
use std::path::{Path, PathBuf};

use bevy::prelude::*;
use spatial_api::ThemeSpec;
use spatial_theme::{ResolvedTheme, Theme, ThemeRegistry, UserThemeFile};

use crate::ControlPanelState;

/// File name of the user theme inside the viewer's config directory.
pub const USER_THEME_FILE_NAME: &str = "theme.json";

/// The fully resolved HUD theme.
///
/// Systems that style widgets read it and restyle when
/// `Res<HudTheme>::is_changed()` reports a change. Resolution replaces it
/// only when a token actually differs, so the flag never fires spuriously.
#[derive(Resource, Debug, Clone, PartialEq, Default, Deref)]
pub struct HudTheme(pub Theme);

/// Theme inputs layered over the default preset.
#[derive(Resource, Debug, Default)]
pub struct ThemeLayers {
    /// Parsed user theme file, if one exists and parses.
    user: Option<UserThemeFile>,
    /// Theme attached to the active control panel, if any.
    server: Option<ThemeSpec>,
    /// Warnings already logged, so each distinct one is logged once.
    reported: HashSet<String>,
}

impl ThemeLayers {
    /// Layers with a parsed user theme file and no server theme.
    pub fn with_user(user: Option<UserThemeFile>) -> Self {
        Self { user, ..default() }
    }

    /// Theme the server currently supplies.
    pub fn server(&self) -> Option<&ThemeSpec> {
        self.server.as_ref()
    }

    /// Resolve every layer into one theme.
    ///
    /// A preset named by the user file wins over the server's preset; the
    /// server's token overrides still apply on top of the user's tokens.
    pub fn resolve(&self) -> ResolvedTheme {
        let server_preset = self.server.as_ref().and_then(|spec| spec.preset.as_deref());
        let mut resolved = match &self.user {
            Some(user) => user.resolve(server_preset),
            None => ThemeRegistry::resolve(server_preset, None),
        };
        if let Some(spec) = &self.server {
            let layered = ThemeRegistry::resolve_over(&resolved.theme, spec);
            resolved.theme = layered.theme;
            resolved.warnings.extend(layered.warnings);
        }
        resolved
    }

    /// Log the warnings not logged before.
    fn report(&mut self, warnings: impl IntoIterator<Item = String>) {
        for warning in warnings {
            if !self.reported.contains(&warning) {
                warn!("HUD theme: {warning}");
                self.reported.insert(warning);
            }
        }
    }
}

/// Read and parse the user theme file. A missing file is not an error.
pub fn read_user_theme(path: &Path) -> Result<Option<UserThemeFile>, String> {
    match std::fs::read(path) {
        Ok(bytes) => serde_json::from_slice(&bytes)
            .map(Some)
            .map_err(|error| format!("Could not parse {}: {error}", path.display())),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(format!("Could not read {}: {error}", path.display())),
    }
}

/// Keeps [`HudTheme`] resolved from the default preset, the user theme file
/// and the active control panel's theme.
pub struct HudThemePlugin {
    /// Location of the user theme file; `None` skips that layer.
    pub user_theme_path: Option<PathBuf>,
}

impl Plugin for HudThemePlugin {
    fn build(&self, app: &mut App) {
        let (user, error) = match self.user_theme_path.as_deref().map(read_user_theme) {
            Some(Ok(user)) => (user, None),
            Some(Err(error)) => (None, Some(error)),
            None => (None, None),
        };
        let mut layers = ThemeLayers::with_user(user);
        layers.report(error);
        let resolved = layers.resolve();
        layers.report(resolved.warnings);
        app.insert_resource(HudTheme(resolved.theme))
            .insert_resource(layers)
            .add_systems(Update, sync_server_theme.in_set(HudThemeSystems));
    }
}

/// Systems that update [`HudTheme`]. Order restyling after this set to pick
/// up a change in the same frame.
#[derive(SystemSet, Debug, Clone, PartialEq, Eq, Hash)]
pub struct HudThemeSystems;

/// Re-resolve when the active control panel's theme changes, including when
/// the panel goes away.
pub fn sync_server_theme(
    controls: Option<Res<ControlPanelState>>,
    mut layers: ResMut<ThemeLayers>,
    mut theme: ResMut<HudTheme>,
) {
    let spec = controls
        .as_deref()
        .and_then(|controls| controls.panel().theme.as_ref());
    if layers.server.as_ref() == spec {
        return;
    }
    layers.server = spec.cloned();
    let resolved = layers.resolve();
    layers.report(resolved.warnings);
    theme.set_if_neq(HudTheme(resolved.theme));
}

#[cfg(test)]
mod tests {
    use super::*;
    use spatial_api::{ControlPanel, ThemeColor, ThemeSurfaceSpec};
    use spatial_theme::{Rgba, CLASSIC_PRESET_ID, DEFAULT_PRESET_ID};

    /// Frames on which a system saw `HudTheme` change, after the first.
    #[derive(Resource, Default)]
    struct ThemeChanges(u32);

    fn count_changes(theme: Res<HudTheme>, mut changes: ResMut<ThemeChanges>) {
        if theme.is_changed() && !theme.is_added() {
            changes.0 += 1;
        }
    }

    fn app_with(user: Option<UserThemeFile>, controls: bool) -> App {
        let mut app = App::new();
        app.add_plugins(MinimalPlugins);
        if controls {
            app.init_resource::<ControlPanelState>();
        }
        app.add_plugins(HudThemePlugin {
            user_theme_path: None,
        });
        app.insert_resource(ThemeLayers::with_user(user));
        let resolved = app.world().resource::<ThemeLayers>().resolve();
        app.insert_resource(HudTheme(resolved.theme));
        app.init_resource::<ThemeChanges>()
            .add_systems(Update, count_changes.after(HudThemeSystems));
        app.update();
        app
    }

    fn changes(app: &App) -> u32 {
        app.world().resource::<ThemeChanges>().0
    }

    fn server_spec(chassis_top: u8) -> ThemeSpec {
        ThemeSpec {
            surface: Some(ThemeSurfaceSpec {
                chassis_top: Some(ThemeColor::rgb(chassis_top, 0x10, 0x14)),
                ..default()
            }),
            ..default()
        }
    }

    fn show_panel(app: &mut App, theme: Option<ThemeSpec>) {
        let panel = ControlPanel { theme, ..default() };
        app.world_mut()
            .resource_mut::<ControlPanelState>()
            .apply_panel(panel, 0, 0);
        app.update();
    }

    fn theme(app: &App) -> &Theme {
        app.world().resource::<HudTheme>()
    }

    fn user_file(json: &str) -> UserThemeFile {
        serde_json::from_str(json).expect("test theme file parses")
    }

    #[test]
    fn defaults_to_the_default_preset() {
        let app = app_with(None, true);
        assert_eq!(theme(&app).preset_id, DEFAULT_PRESET_ID);
        assert_eq!(*theme(&app), Theme::default());
    }

    #[test]
    fn user_file_layers_over_the_default_preset() {
        let user = user_file(r##"{"surface": {"chassis_top": "#102030"}}"##);
        let app = app_with(Some(user), true);
        assert_eq!(
            theme(&app).surface.chassis.top,
            Rgba::from(ThemeColor::rgb(0x10, 0x20, 0x30))
        );
        assert_eq!(theme(&app).preset_id, DEFAULT_PRESET_ID);
    }

    #[test]
    fn server_spec_layers_over_the_user_file() {
        let user =
            user_file(r##"{"surface": {"chassis_top": "#102030", "chassis_bottom": "#1a1c22"}}"##);
        let mut app = app_with(Some(user), true);
        show_panel(&mut app, Some(server_spec(0x2a)));
        let chassis = theme(&app).surface.chassis;
        assert_eq!(chassis.top, Rgba::from(ThemeColor::rgb(0x2a, 0x10, 0x14)));
        assert_eq!(
            chassis.bottom,
            Rgba::from(ThemeColor::rgb(0x1a, 0x1c, 0x22))
        );
    }

    #[test]
    fn server_preset_applies_unless_the_user_file_names_one() {
        let classic = ThemeSpec {
            preset: Some(CLASSIC_PRESET_ID.into()),
            ..default()
        };
        let mut app = app_with(None, true);
        show_panel(&mut app, Some(classic.clone()));
        assert_eq!(theme(&app).preset_id, CLASSIC_PRESET_ID);

        let mut app = app_with(Some(user_file(r#"{"base": "basalt_tungsten"}"#)), true);
        show_panel(&mut app, Some(classic));
        assert_eq!(theme(&app).preset_id, DEFAULT_PRESET_ID);
    }

    #[test]
    fn theme_changes_live_and_clears_with_the_panel() {
        let mut app = app_with(None, true);
        assert_eq!(changes(&app), 0);

        show_panel(&mut app, Some(server_spec(0x2a)));
        assert_eq!(changes(&app), 1);
        assert_eq!(
            theme(&app).surface.chassis.top,
            Rgba::from(ThemeColor::rgb(0x2a, 0x10, 0x14))
        );

        app.world_mut()
            .resource_mut::<ControlPanelState>()
            .reset_session();
        app.update();
        assert_eq!(changes(&app), 2);
        assert_eq!(*theme(&app), Theme::default());
        assert!(app.world().resource::<ThemeLayers>().server().is_none());
    }

    #[test]
    fn unchanged_spec_does_not_signal_a_change() {
        let mut app = app_with(None, true);
        show_panel(&mut app, Some(server_spec(0x2a)));
        show_panel(&mut app, Some(server_spec(0x2a)));
        assert_eq!(changes(&app), 1);

        // A spec that resolves to the same tokens changes nothing either.
        show_panel(&mut app, None);
        show_panel(&mut app, Some(ThemeSpec::default()));
        assert_eq!(changes(&app), 2);
    }

    #[test]
    fn runs_without_a_control_panel() {
        let app = app_with(None, false);
        assert_eq!(*theme(&app), Theme::default());
    }

    #[test]
    fn warnings_are_reported_once() {
        let mut layers = ThemeLayers::default();
        layers.report(["a".to_owned(), "a".to_owned(), "b".to_owned()]);
        layers.report(["a".to_owned()]);
        assert_eq!(layers.reported.len(), 2);
    }

    #[test]
    fn reads_user_theme_files() {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join(USER_THEME_FILE_NAME);
        assert!(matches!(read_user_theme(&path), Ok(None)));

        std::fs::write(&path, r#"{"base": "classic"}"#).expect("write theme");
        let user = read_user_theme(&path).expect("parses").expect("present");
        assert_eq!(user.base.as_deref(), Some(CLASSIC_PRESET_ID));

        std::fs::write(&path, "not json").expect("write theme");
        assert!(read_user_theme(&path).is_err());
    }

    #[test]
    fn plugin_loads_the_user_theme_path() {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join(USER_THEME_FILE_NAME);
        std::fs::write(&path, r#"{"base": "classic"}"#).expect("write theme");
        let mut app = App::new();
        app.add_plugins(MinimalPlugins).add_plugins(HudThemePlugin {
            user_theme_path: Some(path),
        });
        app.update();
        assert_eq!(theme(&app).preset_id, CLASSIC_PRESET_ID);
    }
}
