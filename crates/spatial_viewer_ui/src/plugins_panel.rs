//! The plugins screen of the pause menu: every plugin the host manages, with
//! its status, an enable or disable key, a restart key, its settings form and
//! a tail of its log.
//!
//! The screen holds no connection. Keys queue [`PluginsRequest`]s that the
//! viewer runs in the background, and the viewer hands the answers back
//! through the methods of [`PluginsPanel`], so a slow host never stalls a
//! frame. Turning a plugin on or off first asks the host what it would
//! change; when other plugins depend on it, or saved arrangements would be
//! stranded, the row asks for confirmation before anything happens.

use std::collections::{BTreeMap, VecDeque};

use bevy::prelude::*;
use spatial_api::{
    ControlOption, ControlPanel, ControlValue, ControlValues, ControlWidget, PluginPreviewOp,
    PluginRole, PluginRuntimeKind, PluginStatus, PluginSummary, PluginsListResponse,
};

use crate::hud_style::HudKey;
use crate::hud_style::{Chassis, TextRole};
use crate::menu_style::menu_chassis;
use crate::menu_style::{
    key_node, spawn_key, spawn_key_row, spawn_menu_body, spawn_menu_head, spawn_menu_text,
    spawn_small_key, KeyRow, MenuInk, MenuText, SMALL_KEY_HEIGHT,
};
use crate::text_entry::{TextEntry, TextEntryBox, TextEntryTarget};
use crate::{
    display_if, set_button_color, set_disabled_button_color, ButtonInteractionQuery,
    PauseMenuState, PauseScreen, Step, UiButtonColorQuery, UiPanelQuery, UiTextQuery,
    ViewerUiButton, ViewerUiPanel, ViewerUiText,
};

/// Plugins the screen has room for; the rest are counted below them.
pub const PLUGIN_ROWS: usize = 10;
/// Settings fields the form has room for.
pub const PLUGIN_FIELD_ROWS: usize = 8;
/// Log lines shown, newest last.
const LOG_LINES_SHOWN: usize = 12;
/// Longest log line shown whole.
const LOG_LINE_CHARS: usize = 96;
/// How often an open log asks the host for new lines.
const LOG_REFRESH_SECONDS: f64 = 2.0;
const DETAIL_VALUE_CHARS: usize = 36;

/// What the viewer is asked to do for the screen. The viewer runs each in
/// the background and answers through [`PluginsPanel`].
#[derive(Clone, Debug, PartialEq)]
pub enum PluginsRequest {
    /// The plugin list.
    List,
    /// What turning the plugin on or off would change.
    Preview {
        plugin_id: String,
        op: PluginPreviewOp,
    },
    Enable {
        plugin_id: String,
    },
    Disable {
        plugin_id: String,
        /// Also disable the plugins that depend on it.
        cascade: bool,
    },
    Restart {
        plugin_id: String,
    },
    Configure {
        plugin_id: String,
        values: ControlValues,
    },
    Logs {
        plugin_id: String,
    },
}

/// Whether the host answers for plugins at all.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Support {
    #[default]
    Unknown,
    Unsupported,
    Supported,
}

/// A switch awaiting the user's word.
#[derive(Clone, Debug, PartialEq)]
pub struct PendingToggle {
    pub plugin_id: String,
    pub name: String,
    pub enable: bool,
    /// Plugins the change also reaches.
    pub dependents: Vec<String>,
    /// How much saved arrangement the change would strand, already worded.
    pub arrangement_loss: Option<String>,
}

impl PendingToggle {
    /// What the row says while it waits for Confirm or Cancel.
    pub fn text(&self) -> String {
        let verb = if self.enable { "Enabling" } else { "Disabling" };
        let mut parts = Vec::new();
        if !self.dependents.is_empty() {
            let reach = if self.enable {
                "also needs"
            } else {
                "also turns off"
            };
            parts.push(format!(
                "{verb} {} {reach}: {}.",
                self.name,
                self.dependents.join(", ")
            ));
        } else {
            parts.push(format!("{verb} {} changes saved arrangements.", self.name));
        }
        if let Some(loss) = &self.arrangement_loss {
            parts.push(format!(
                "{}. They stay saved and return when it is enabled again.",
                capitalized(loss)
            ));
        }
        parts.join(" ")
    }
}

fn capitalized(text: &str) -> String {
    let mut chars = text.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().chain(chars).collect(),
        None => String::new(),
    }
}

/// What the form below the list shows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PluginDetail {
    Config,
    Logs,
}

/// How a settings field is changed.
#[derive(Clone, Debug, PartialEq)]
pub enum FieldKind {
    Toggle,
    Choice(Vec<ControlOption>),
    Number {
        minimum: f64,
        maximum: f64,
        step: f64,
        unit: Option<String>,
    },
    Text,
}

/// One setting of a plugin, read from its config panel.
#[derive(Clone, Debug, PartialEq)]
pub struct ConfigField {
    pub id: String,
    pub label: String,
    pub kind: FieldKind,
    pub disabled: bool,
    /// What the host holds.
    pub saved: ControlValue,
}

/// The editable controls of `panel`, in order. Containers, buttons and
/// read-only displays carry nothing to edit.
pub fn config_fields(panel: &ControlPanel) -> Vec<ConfigField> {
    panel
        .walk()
        .into_iter()
        .filter_map(|(widget, _)| {
            let (id, label, kind, disabled) = match widget {
                ControlWidget::Toggle {
                    id,
                    label,
                    disabled,
                    ..
                } => (id, label, FieldKind::Toggle, *disabled),
                ControlWidget::Select {
                    id,
                    label,
                    options,
                    disabled,
                    ..
                }
                | ControlWidget::Segmented {
                    id,
                    label,
                    options,
                    disabled,
                    ..
                } => (id, label, FieldKind::Choice(options.clone()), *disabled),
                ControlWidget::Slider {
                    id,
                    label,
                    minimum,
                    maximum,
                    step,
                    unit,
                    disabled,
                    ..
                } => (
                    id,
                    label,
                    FieldKind::Number {
                        minimum: *minimum,
                        maximum: *maximum,
                        step: if *step > 0.0 {
                            *step
                        } else {
                            (maximum - minimum) / 20.0
                        },
                        unit: unit.clone(),
                    },
                    *disabled,
                ),
                ControlWidget::Text {
                    id,
                    label,
                    disabled,
                    ..
                } => (id, label, FieldKind::Text, *disabled),
                _ => return None,
            };
            Some(ConfigField {
                id: id.clone(),
                label: if label.is_empty() {
                    id.clone()
                } else {
                    label.clone()
                },
                kind,
                disabled,
                saved: widget.value()?,
            })
        })
        .collect()
}

/// `value` moved one `step` through `field`, or `None` when the field has no
/// step to take (text) or `value` is not one it understands.
pub(crate) fn stepped(
    field: &ConfigField,
    value: &ControlValue,
    step: Step,
) -> Option<ControlValue> {
    match (&field.kind, value) {
        (FieldKind::Toggle, ControlValue::Bool(on)) => Some(ControlValue::Bool(!on)),
        (FieldKind::Choice(options), ControlValue::Text(current)) => {
            if options.is_empty() {
                return None;
            }
            let at = options
                .iter()
                .position(|option| &option.value == current)
                .unwrap_or(0);
            let next = match step {
                Step::Higher => (at + 1).min(options.len() - 1),
                Step::Lower => at.saturating_sub(1),
            };
            Some(ControlValue::Text(options[next].value.clone()))
        }
        (
            FieldKind::Number {
                minimum,
                maximum,
                step: by,
                ..
            },
            ControlValue::Number(current),
        ) => {
            let moved = match step {
                Step::Higher => current + by,
                Step::Lower => current - by,
            };
            let rounded = (moved * 1e6).round() / 1e6;
            Some(ControlValue::Number(rounded.clamp(*minimum, *maximum)))
        }
        _ => None,
    }
}

/// The text a field shows for `value`.
pub(crate) fn field_text(field: &ConfigField, value: &ControlValue) -> String {
    match (&field.kind, value) {
        (FieldKind::Toggle, ControlValue::Bool(on)) => if *on { "On" } else { "Off" }.to_owned(),
        (FieldKind::Choice(options), ControlValue::Text(current)) => options
            .iter()
            .find(|option| &option.value == current)
            .map_or_else(|| current.clone(), |option| option.label.clone()),
        (FieldKind::Number { unit, .. }, value) => match unit {
            Some(unit) => format!("{} {unit}", value.as_text()),
            None => value.as_text(),
        },
        (_, value) => value.as_text(),
    }
}

/// What the screen shows, and what its keys asked for.
#[derive(Resource, Default)]
pub struct PluginsPanel {
    support: Support,
    connected: bool,
    plugins: Vec<PluginSummary>,
    loaded: bool,
    error: Option<String>,
    status: String,
    busy: bool,
    confirm: Option<PendingToggle>,
    /// A preview is out for this plugin; its keys wait.
    previewing: Option<String>,
    detail: Option<(String, PluginDetail)>,
    /// Edits not saved yet, by plugin: only the fields that differ.
    drafts: BTreeMap<String, ControlValues>,
    editing_field: Option<usize>,
    logs: BTreeMap<String, Vec<String>>,
    log_asked_at: Option<f64>,
    requests: VecDeque<PluginsRequest>,
    refresh_projection: bool,
}

impl PluginsPanel {
    /// The host's capabilities said whether it manages plugins.
    pub fn set_supported(&mut self, supported: bool) {
        self.support = if supported {
            Support::Supported
        } else {
            Support::Unsupported
        };
    }

    /// Whether the viewer is talking to a host.
    pub fn set_connected(&mut self, connected: bool) {
        self.connected = connected;
    }

    /// Whether the viewer is talking to a host.
    pub fn connected(&self) -> bool {
        self.connected
    }

    /// A request is running in the background.
    pub fn set_busy(&mut self, busy: bool) {
        self.busy = busy;
    }

    /// Everything the keys queued since this was last called.
    pub fn take_requests(&mut self) -> Vec<PluginsRequest> {
        self.requests.drain(..).collect()
    }

    /// The viewer should refresh the session after a change reached the host.
    pub fn take_projection_refresh(&mut self) -> bool {
        std::mem::take(&mut self.refresh_projection)
    }

    pub fn request_list(&mut self) {
        if !self.requests.contains(&PluginsRequest::List) {
            self.requests.push_back(PluginsRequest::List);
        }
    }

    /// The host's answer to a list request, or to a change, which answers
    /// with the list as it is now.
    pub fn show_list(&mut self, list: PluginsListResponse) {
        self.plugins = list.plugins;
        self.loaded = true;
        self.error = None;
        let known: Vec<&str> = self
            .plugins
            .iter()
            .map(|plugin| plugin.id.as_str())
            .collect();
        self.drafts.retain(|id, _| known.contains(&id.as_str()));
        self.logs.retain(|id, _| known.contains(&id.as_str()));
        if self
            .detail
            .as_ref()
            .is_some_and(|(id, _)| !known.contains(&id.as_str()))
        {
            self.detail = None;
            self.editing_field = None;
        }
    }

    /// A change the host accepted: shows the list it answered with, says
    /// what happened and asks for the session to be refreshed.
    pub fn changed(&mut self, list: PluginsListResponse, message: impl Into<String>) {
        self.show_list(list);
        self.status = message.into();
        self.confirm = None;
        self.previewing = None;
        self.refresh_projection = true;
    }

    /// A request failed. Before the first list this makes the screen
    /// unavailable; afterwards it is a line above the list.
    pub fn fail(&mut self, message: impl Into<String>) {
        let message = message.into();
        self.previewing = None;
        if self.loaded {
            self.status = message;
        } else {
            self.error = Some(message);
        }
    }

    pub fn plugins(&self) -> &[PluginSummary] {
        &self.plugins
    }

    pub fn confirmation(&self) -> Option<&PendingToggle> {
        self.confirm.as_ref()
    }

    pub fn detail(&self) -> Option<&(String, PluginDetail)> {
        self.detail.as_ref()
    }

    fn plugin_at(&self, index: usize) -> Option<&PluginSummary> {
        self.plugins.get(index)
    }

    fn actionable(&self) -> bool {
        self.connected && self.support == Support::Supported && !self.busy
    }

    /// The line above the list.
    pub fn status_line(&self) -> String {
        if !self.connected {
            return "Not connected to a server.".to_owned();
        }
        if self.support == Support::Unsupported {
            return "This server does not offer plugins.".to_owned();
        }
        if let Some(error) = &self.error {
            return format!("Plugins unavailable: {error}");
        }
        if !self.loaded {
            return "Loading plugins...".to_owned();
        }
        let hidden = self.plugins.len().saturating_sub(PLUGIN_ROWS);
        let summary = match (self.plugins.len(), hidden) {
            (0, _) => "No plugins found.".to_owned(),
            (count, 0) => format!("{count} plugins"),
            (count, hidden) => format!("{count} plugins (+{hidden} more not shown)"),
        };
        if self.status.is_empty() {
            summary
        } else {
            format!("{summary}. {}", self.status)
        }
    }

    /// The Enable or Disable key of row `index`: asks the host what the
    /// change would reach before it happens.
    pub fn begin_toggle(&mut self, index: usize, enable: bool) {
        if !self.actionable() || self.confirm.is_some() || self.previewing.is_some() {
            return;
        }
        let Some(plugin) = self.plugin_at(index) else {
            return;
        };
        if plugin.enabled == enable {
            return;
        }
        let plugin_id = plugin.id.clone();
        self.previewing = Some(plugin_id.clone());
        self.status = String::new();
        self.requests.push_back(PluginsRequest::Preview {
            plugin_id,
            op: if enable {
                PluginPreviewOp::Enable
            } else {
                PluginPreviewOp::Disable
            },
        });
    }

    /// The host's preview of a switch arrived. A change that reaches other
    /// plugins, or strands saved arrangements (`arrangement_loss`, worded
    /// by the viewer, which holds them), waits for confirmation; any other
    /// goes ahead.
    pub fn resolve_preview(
        &mut self,
        plugin_id: &str,
        enable: bool,
        dependents: Vec<String>,
        arrangement_loss: Option<String>,
    ) {
        if self.previewing.as_deref() != Some(plugin_id) {
            return;
        }
        self.previewing = None;
        let Some(plugin) = self.plugins.iter().find(|plugin| plugin.id == plugin_id) else {
            return;
        };
        if dependents.is_empty() && arrangement_loss.is_none() {
            self.requests.push_back(if enable {
                PluginsRequest::Enable {
                    plugin_id: plugin_id.to_owned(),
                }
            } else {
                PluginsRequest::Disable {
                    plugin_id: plugin_id.to_owned(),
                    cascade: false,
                }
            });
            return;
        }
        self.confirm = Some(PendingToggle {
            plugin_id: plugin_id.to_owned(),
            name: plugin.name.clone(),
            enable,
            dependents,
            arrangement_loss,
        });
    }

    /// Confirm: the switch goes ahead, taking the plugins it reaches along.
    pub fn confirm_pending(&mut self) {
        let Some(pending) = self.confirm.take() else {
            return;
        };
        self.requests.push_back(if pending.enable {
            PluginsRequest::Enable {
                plugin_id: pending.plugin_id,
            }
        } else {
            PluginsRequest::Disable {
                plugin_id: pending.plugin_id,
                cascade: true,
            }
        });
    }

    pub fn cancel_pending(&mut self) {
        self.confirm = None;
    }

    pub fn restart(&mut self, index: usize) {
        if !self.actionable() {
            return;
        }
        if let Some(plugin) = self.plugin_at(index).filter(|plugin| plugin.enabled) {
            self.requests.push_back(PluginsRequest::Restart {
                plugin_id: plugin.id.clone(),
            });
        }
    }

    /// Opens or closes the form of `kind` under the list for row `index`.
    pub fn toggle_detail(&mut self, index: usize, kind: PluginDetail) {
        let Some(plugin) = self.plugin_at(index) else {
            return;
        };
        let id = plugin.id.clone();
        if kind == PluginDetail::Config && plugin.config_panel.is_none() {
            return;
        }
        self.editing_field = None;
        if self.detail.as_ref() == Some(&(id.clone(), kind)) {
            self.detail = None;
            return;
        }
        if kind == PluginDetail::Logs {
            self.log_asked_at = None;
            self.requests.push_back(PluginsRequest::Logs {
                plugin_id: id.clone(),
            });
        }
        self.detail = Some((id, kind));
    }

    /// The log's Refresh key.
    pub fn refresh_logs(&mut self) {
        if let Some((id, PluginDetail::Logs)) = &self.detail {
            let request = PluginsRequest::Logs {
                plugin_id: id.clone(),
            };
            if !self.requests.contains(&request) {
                self.requests.push_back(request);
            }
        }
    }

    /// New log lines arrived for `plugin_id`.
    pub fn set_logs(&mut self, plugin_id: &str, lines: Vec<String>) {
        self.logs.insert(plugin_id.to_owned(), lines);
    }

    /// While a log is open, asks for new lines at most every few seconds.
    pub fn tick(&mut self, now: f64, menu_open: bool) {
        let Some((id, PluginDetail::Logs)) = &self.detail else {
            return;
        };
        if !menu_open || !self.connected {
            return;
        }
        if self
            .log_asked_at
            .is_none_or(|asked| now - asked >= LOG_REFRESH_SECONDS)
        {
            self.log_asked_at = Some(now);
            let request = PluginsRequest::Logs {
                plugin_id: id.clone(),
            };
            if !self.requests.contains(&request) {
                self.requests.push_back(request);
            }
        }
    }

    /// The settings of the plugin whose form is open.
    fn open_config(&self) -> Option<(&PluginSummary, Vec<ConfigField>)> {
        let (id, PluginDetail::Config) = self.detail.as_ref()? else {
            return None;
        };
        let plugin = self.plugins.iter().find(|plugin| &plugin.id == id)?;
        let fields = config_fields(plugin.config_panel.as_ref()?);
        Some((plugin, fields))
    }

    fn effective(&self, plugin_id: &str, field: &ConfigField) -> ControlValue {
        self.drafts
            .get(plugin_id)
            .and_then(|draft| draft.get(&field.id))
            .cloned()
            .unwrap_or_else(|| field.saved.clone())
    }

    fn set_draft(&mut self, plugin_id: &str, field: &ConfigField, value: ControlValue) {
        let draft = self.drafts.entry(plugin_id.to_owned()).or_default();
        if value == field.saved {
            draft.remove(&field.id);
        } else {
            draft.insert(field.id.clone(), value);
        }
        if draft.is_empty() {
            self.drafts.remove(plugin_id);
        }
    }

    /// A step key of field `field_index` of the open form.
    pub fn step_field(&mut self, field_index: usize, step: Step) {
        let Some((plugin, fields)) = self.open_config() else {
            return;
        };
        let Some(field) = fields.get(field_index).filter(|field| !field.disabled) else {
            return;
        };
        let plugin_id = plugin.id.clone();
        let current = self.effective(&plugin_id, field);
        if let Some(next) = stepped(field, &current, step) {
            let field = field.clone();
            self.set_draft(&plugin_id, &field, next);
        }
    }

    /// Sets a text field of the open form, from what was typed.
    pub fn set_text_field(&mut self, field_index: usize, text: String) {
        let Some((plugin, fields)) = self.open_config() else {
            return;
        };
        let Some(field) = fields
            .get(field_index)
            .filter(|field| !field.disabled && field.kind == FieldKind::Text)
        else {
            return;
        };
        let plugin_id = plugin.id.clone();
        let field = field.clone();
        self.set_draft(&plugin_id, &field, ControlValue::Text(text));
    }

    /// Whether the open form holds edits not saved yet.
    pub fn config_edited(&self) -> bool {
        self.detail
            .as_ref()
            .is_some_and(|(id, _)| self.drafts.contains_key(id))
    }

    /// The form's Save key: sends every field, edited or not.
    pub fn save_config(&mut self) {
        if !self.actionable() || !self.config_edited() {
            return;
        }
        let Some((plugin, fields)) = self.open_config() else {
            return;
        };
        let plugin_id = plugin.id.clone();
        let values: ControlValues = fields
            .iter()
            .map(|field| (field.id.clone(), self.effective(&plugin_id, field)))
            .collect();
        self.requests
            .push_back(PluginsRequest::Configure { plugin_id, values });
    }

    /// The form's Reset key: drops the edits.
    pub fn reset_config(&mut self) {
        if let Some((id, _)) = &self.detail {
            self.drafts.remove(id);
        }
        self.editing_field = None;
    }

    fn drop_saved_draft(&mut self, plugin_id: &str) {
        self.drafts.remove(plugin_id);
    }

    /// The host accepted the form: its edits are now the saved values.
    pub fn config_saved(&mut self, plugin_id: &str, list: PluginsListResponse) {
        self.drop_saved_draft(plugin_id);
        self.changed(list, "Settings saved.");
    }
}

/// `text` cut to `max_chars` characters, with an ellipsis when cut.
fn truncated(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_owned();
    }
    let kept: String = text.chars().take(max_chars.saturating_sub(1)).collect();
    format!("{kept}…")
}

fn runtime_label(runtime: PluginRuntimeKind) -> &'static str {
    match runtime {
        PluginRuntimeKind::Rust => "rust",
        PluginRuntimeKind::Python => "python",
        PluginRuntimeKind::Go => "go",
        PluginRuntimeKind::Luau => "luau",
        PluginRuntimeKind::Unknown => "unknown runtime",
    }
}

fn role_label(role: PluginRole) -> &'static str {
    match role {
        PluginRole::Source => "source",
        PluginRole::Enricher => "enricher",
        PluginRole::Layout => "layout",
        PluginRole::Action => "action",
        PluginRole::Unknown => "other",
    }
}

fn status_label(status: PluginStatus) -> &'static str {
    match status {
        PluginStatus::Running => "Running",
        PluginStatus::Disabled => "Disabled",
        PluginStatus::Starting => "Starting",
        PluginStatus::Building => "Building",
        PluginStatus::Crashed => "Crashed",
        PluginStatus::Error => "Error",
        PluginStatus::Unknown => "Unknown",
    }
}

fn status_ink(status: PluginStatus) -> MenuInk {
    match status {
        PluginStatus::Running => MenuInk::Readout,
        PluginStatus::Disabled | PluginStatus::Unknown => MenuInk::MUTED,
        PluginStatus::Starting | PluginStatus::Building => MenuInk::SECONDARY,
        PluginStatus::Crashed | PluginStatus::Error => MenuInk::Error,
    }
}

/// Where the plugin comes from, as its id says.
fn origin_label(plugin: &PluginSummary) -> Option<&'static str> {
    if plugin.builtin || plugin.id.starts_with("builtin:") {
        Some("built-in")
    } else if plugin.id.starts_with("path:") {
        Some("local path")
    } else {
        None
    }
}

/// The runtime, roles and origin of a plugin as one line of badges.
pub fn badges(plugin: &PluginSummary) -> String {
    let mut parts = vec![runtime_label(plugin.runtime).to_owned()];
    parts.extend(plugin.roles.iter().map(|role| role_label(*role).to_owned()));
    parts.extend(origin_label(plugin).map(str::to_owned));
    parts.join(" · ")
}

/// A plugin's id and alias, and what its status says.
fn detail_line(plugin: &PluginSummary) -> String {
    let mut line = if plugin.alias.is_empty() || plugin.alias == plugin.id {
        plugin.id.clone()
    } else {
        format!("{} ({})", plugin.id, plugin.alias)
    };
    let note = plugin
        .status_message
        .as_deref()
        .filter(|message| !message.is_empty())
        .unwrap_or(plugin.description.as_str());
    if !note.is_empty() {
        line.push_str("  ·  ");
        line.push_str(note);
    }
    truncated(&line, 110)
}

pub(crate) fn spawn_plugins_screen(overlay: &mut ChildSpawnerCommands) {
    overlay
        .spawn(menu_chassis(ViewerUiPanel::PausePlugins, 720.0))
        .with_children(|screen| {
            spawn_menu_head(screen, "Plugins", &[]);
            spawn_menu_body(screen, PauseScreen::Plugins, |body| {
                spawn_menu_text(body, ViewerUiText::PluginsStatus, MenuInk::SECONDARY);
                body.spawn(Node {
                    flex_direction: FlexDirection::Column,
                    row_gap: Val::Px(6.0),
                    ..default()
                })
                .with_children(|rows| {
                    for row_index in 0..PLUGIN_ROWS {
                        spawn_plugin_row(rows, row_index);
                    }
                });
                spawn_plugin_detail(body);
            });
            spawn_key_row(
                screen,
                &[
                    (ViewerUiButton::PauseBack, "Back"),
                    (ViewerUiButton::PluginsRefresh, "Refresh"),
                ],
                KeyRow::Raised,
            );
        });
}

/// One plugin: name, status, badges, its keys, and the confirmation that
/// replaces nothing but sits under them while a switch waits.
fn spawn_plugin_row(parent: &mut ChildSpawnerCommands, row_index: usize) {
    parent
        .spawn((
            Node {
                display: Display::None,
                width: Val::Percent(100.0),
                flex_direction: FlexDirection::Column,
                row_gap: Val::Px(6.0),
                padding: UiRect::new(Val::Px(12.0), Val::Px(8.0), Val::Px(8.0), Val::Px(8.0)),
                ..default()
            },
            Chassis::well(),
            ViewerUiPanel::PluginRow(row_index),
        ))
        .with_children(|card| {
            card.spawn(Node {
                width: Val::Percent(100.0),
                align_items: AlignItems::Center,
                justify_content: JustifyContent::SpaceBetween,
                column_gap: Val::Px(8.0),
                ..default()
            })
            .with_children(|head| {
                head.spawn((
                    Text::default(),
                    MenuText::body(MenuInk::PRIMARY),
                    Node {
                        flex_shrink: 1.0,
                        ..default()
                    },
                    ViewerUiText::PluginRowTitle(row_index),
                ));
                head.spawn((
                    Text::default(),
                    MenuText::new(TextRole::Body, MenuInk::MUTED),
                    Node {
                        flex_shrink: 0.0,
                        ..default()
                    },
                    ViewerUiText::PluginRowStatus(row_index),
                ));
            });
            card.spawn((
                Text::default(),
                MenuText::new(TextRole::Mono, MenuInk::SECONDARY),
                ViewerUiText::PluginRowBadges(row_index),
            ));
            card.spawn((
                Text::default(),
                MenuText::new(TextRole::Mono, MenuInk::MUTED),
                Node {
                    overflow: Overflow::clip_x(),
                    ..default()
                },
                ViewerUiText::PluginRowDetail(row_index),
            ));
            card.spawn(Node {
                width: Val::Percent(100.0),
                flex_wrap: FlexWrap::Wrap,
                column_gap: Val::Px(6.0),
                row_gap: Val::Px(6.0),
                ..default()
            })
            .with_children(|keys| {
                for (button, label) in [
                    (ViewerUiButton::PluginEnable(row_index), "Enable"),
                    (ViewerUiButton::PluginDisable(row_index), "Disable"),
                    (ViewerUiButton::PluginRestart(row_index), "Restart"),
                    (ViewerUiButton::PluginToggleConfig(row_index), "Settings"),
                    (ViewerUiButton::PluginToggleLogs(row_index), "Logs"),
                ] {
                    spawn_plugin_key(keys, button, label);
                }
            });
            card.spawn((
                Node {
                    display: Display::None,
                    width: Val::Percent(100.0),
                    flex_direction: FlexDirection::Column,
                    row_gap: Val::Px(6.0),
                    ..default()
                },
                ViewerUiPanel::PluginConfirm(row_index),
            ))
            .with_children(|confirm| {
                confirm.spawn((
                    Text::default(),
                    MenuText::body(MenuInk::Highlight),
                    ViewerUiText::PluginConfirmText(row_index),
                ));
                confirm
                    .spawn(Node {
                        column_gap: Val::Px(6.0),
                        ..default()
                    })
                    .with_children(|keys| {
                        spawn_plugin_key(keys, ViewerUiButton::PluginConfirm(row_index), "Confirm");
                        spawn_plugin_key(keys, ViewerUiButton::PluginCancel(row_index), "Cancel");
                    });
            });
        });
}

fn spawn_plugin_key(parent: &mut ChildSpawnerCommands, button: ViewerUiButton, label: &str) {
    spawn_key(
        parent,
        HudKey::raised(),
        Node {
            min_width: Val::Px(88.0),
            height: Val::Px(SMALL_KEY_HEIGHT),
            padding: UiRect::horizontal(Val::Px(10.0)),
            ..key_node()
        },
        button,
        Text::new(label),
    );
}

/// The form or the log of the plugin picked with Settings or Logs.
fn spawn_plugin_detail(body: &mut ChildSpawnerCommands) {
    body.spawn((
        Node {
            display: Display::None,
            width: Val::Percent(100.0),
            flex_direction: FlexDirection::Column,
            row_gap: Val::Px(8.0),
            padding: UiRect::all(Val::Px(12.0)),
            ..default()
        },
        Chassis::tray(),
        ViewerUiPanel::PluginDetail,
    ))
    .with_children(|detail| {
        spawn_menu_text(detail, ViewerUiText::PluginDetailTitle, MenuInk::PRIMARY);
        for field_index in 0..PLUGIN_FIELD_ROWS {
            spawn_plugin_field(detail, field_index);
        }
        detail
            .spawn((
                Node {
                    display: Display::None,
                    column_gap: Val::Px(6.0),
                    ..default()
                },
                ViewerUiPanel::PluginConfigActions,
            ))
            .with_children(|keys| {
                spawn_plugin_key(keys, ViewerUiButton::PluginSaveConfig, "Save");
                spawn_plugin_key(keys, ViewerUiButton::PluginResetConfig, "Reset");
            });
        detail
            .spawn((
                Node {
                    display: Display::None,
                    width: Val::Percent(100.0),
                    flex_direction: FlexDirection::Column,
                    row_gap: Val::Px(8.0),
                    ..default()
                },
                ViewerUiPanel::PluginLogs,
            ))
            .with_children(|logs| {
                logs.spawn((
                    Node {
                        width: Val::Percent(100.0),
                        padding: UiRect::all(Val::Px(8.0)),
                        overflow: Overflow::clip(),
                        ..default()
                    },
                    Chassis::well(),
                ))
                .with_child((
                    Text::default(),
                    MenuText::new(TextRole::Mono, MenuInk::SECONDARY),
                    ViewerUiText::PluginLogText,
                ));
                spawn_plugin_key(logs, ViewerUiButton::PluginRefreshLogs, "Refresh log");
            });
    });
}

/// One setting: its label, its value (a text box for text) and its step keys.
fn spawn_plugin_field(parent: &mut ChildSpawnerCommands, field_index: usize) {
    parent
        .spawn((
            Node {
                display: Display::None,
                width: Val::Percent(100.0),
                align_items: AlignItems::Center,
                justify_content: JustifyContent::SpaceBetween,
                column_gap: Val::Px(8.0),
                ..default()
            },
            ViewerUiPanel::PluginField(field_index),
        ))
        .with_children(|row| {
            row.spawn((
                Text::default(),
                MenuText::body(MenuInk::PRIMARY),
                Node {
                    flex_shrink: 1.0,
                    ..default()
                },
                ViewerUiText::PluginFieldLabel(field_index),
            ));
            row.spawn(Node {
                align_items: AlignItems::Center,
                column_gap: Val::Px(4.0),
                ..default()
            })
            .with_children(|controls| {
                controls
                    .spawn((
                        Button,
                        Node {
                            min_width: Val::Px(200.0),
                            min_height: Val::Px(SMALL_KEY_HEIGHT),
                            padding: UiRect::horizontal(Val::Px(10.0)),
                            align_items: AlignItems::Center,
                            overflow: Overflow::clip(),
                            ..default()
                        },
                        Chassis::well(),
                        ViewerUiButton::PluginFieldEdit(field_index),
                        TextEntryBox(TextEntryTarget::PluginField),
                    ))
                    .with_child((
                        Text::default(),
                        MenuText::new(TextRole::Mono, MenuInk::PRIMARY),
                        ViewerUiText::PluginFieldValue(field_index),
                    ));
                spawn_small_key(
                    controls,
                    ViewerUiButton::PluginFieldStep(field_index, Step::Lower),
                    "\u{2212}",
                );
                spawn_small_key(
                    controls,
                    ViewerUiButton::PluginFieldStep(field_index, Step::Higher),
                    "+",
                );
            });
        });
}

/// Opening the screen asks for the list; each key queues what it asks.
pub fn handle_plugins_buttons(
    mut pause_menu: ResMut<PauseMenuState>,
    mut panel: ResMut<PluginsPanel>,
    mut text_entry: ResMut<TextEntry>,
    interaction_query: ButtonInteractionQuery,
) {
    if let Some(typed) = text_entry.take_submitted(TextEntryTarget::PluginField) {
        if let Some(field_index) = panel.editing_field.take() {
            panel.set_text_field(field_index, typed);
        }
    }
    for (interaction, button) in &interaction_query {
        if *interaction != Interaction::Pressed {
            continue;
        }
        match *button {
            ViewerUiButton::PausePlugins => {
                pause_menu.open_plugins();
                panel.request_list();
            }
            ViewerUiButton::PluginsRefresh => panel.request_list(),
            ViewerUiButton::PluginEnable(index) => panel.begin_toggle(index, true),
            ViewerUiButton::PluginDisable(index) => panel.begin_toggle(index, false),
            ViewerUiButton::PluginRestart(index) => panel.restart(index),
            ViewerUiButton::PluginToggleConfig(index) => {
                panel.toggle_detail(index, PluginDetail::Config);
            }
            ViewerUiButton::PluginToggleLogs(index) => {
                panel.toggle_detail(index, PluginDetail::Logs);
            }
            ViewerUiButton::PluginConfirm(_) => panel.confirm_pending(),
            ViewerUiButton::PluginCancel(_) => panel.cancel_pending(),
            ViewerUiButton::PluginFieldStep(field_index, step) => {
                let is_text = panel
                    .open_config()
                    .and_then(|(_, fields)| fields.get(field_index).map(|f| f.kind.clone()))
                    == Some(FieldKind::Text);
                if is_text {
                    begin_text_edit(&mut panel, &mut text_entry, field_index);
                } else {
                    panel.step_field(field_index, step);
                }
            }
            ViewerUiButton::PluginFieldEdit(field_index) => {
                begin_text_edit(&mut panel, &mut text_entry, field_index);
            }
            ViewerUiButton::PluginSaveConfig => panel.save_config(),
            ViewerUiButton::PluginResetConfig => panel.reset_config(),
            ViewerUiButton::PluginRefreshLogs => panel.refresh_logs(),
            _ => {}
        }
    }
}

fn begin_text_edit(panel: &mut PluginsPanel, text_entry: &mut TextEntry, field_index: usize) {
    let Some((plugin, fields)) = panel.open_config() else {
        return;
    };
    let Some(field) = fields
        .get(field_index)
        .filter(|field| field.kind == FieldKind::Text && !field.disabled)
    else {
        return;
    };
    let current = panel.effective(&plugin.id, field).as_text();
    panel.editing_field = Some(field_index);
    text_entry.begin(TextEntryTarget::PluginField, &current);
}

/// Throttles the open log's refreshes against real time.
pub fn tick_plugins_panel(
    time: Res<Time<Real>>,
    pause_menu: Res<PauseMenuState>,
    mut panel: ResMut<PluginsPanel>,
) {
    let open = pause_menu.paused && pause_menu.screen == PauseScreen::Plugins;
    if open || panel.detail.is_some() {
        panel.tick(time.elapsed_secs_f64(), open);
    }
}

pub fn update_plugins_text(
    panel: Res<PluginsPanel>,
    text_entry: Res<TextEntry>,
    mut text_query: UiTextQuery,
) {
    let config = panel.open_config();
    for (mut text, kind) in &mut text_query {
        match *kind {
            ViewerUiText::PluginsStatus => **text = panel.status_line(),
            ViewerUiText::PluginRowTitle(index) => {
                **text = panel
                    .plugin_at(index)
                    .map(|plugin| truncated(&format!("{}  v{}", plugin.name, plugin.version), 60))
                    .unwrap_or_default();
            }
            ViewerUiText::PluginRowBadges(index) => {
                **text = panel.plugin_at(index).map(badges).unwrap_or_default();
            }
            ViewerUiText::PluginRowDetail(index) => {
                **text = panel.plugin_at(index).map(detail_line).unwrap_or_default();
            }
            ViewerUiText::PluginRowStatus(index) => {
                **text = panel
                    .plugin_at(index)
                    .map(|plugin| status_label(plugin.status))
                    .unwrap_or_default()
                    .to_owned();
            }
            ViewerUiText::PluginConfirmText(index) => {
                **text = panel
                    .confirm
                    .as_ref()
                    .filter(|pending| {
                        panel
                            .plugin_at(index)
                            .is_some_and(|plugin| plugin.id == pending.plugin_id)
                    })
                    .map(PendingToggle::text)
                    .unwrap_or_default();
            }
            ViewerUiText::PluginDetailTitle => {
                **text = match &panel.detail {
                    Some((id, kind)) => {
                        let name = panel
                            .plugins
                            .iter()
                            .find(|plugin| &plugin.id == id)
                            .map_or(id.as_str(), |plugin| plugin.name.as_str());
                        match kind {
                            PluginDetail::Config if panel.config_edited() => {
                                format!("Settings: {name} (unsaved changes)")
                            }
                            PluginDetail::Config => format!("Settings: {name}"),
                            PluginDetail::Logs => format!("Log: {name}"),
                        }
                    }
                    None => String::new(),
                };
            }
            ViewerUiText::PluginFieldLabel(index) => {
                **text = config
                    .as_ref()
                    .and_then(|(_, fields)| fields.get(index))
                    .map(|field| field.label.clone())
                    .unwrap_or_default();
            }
            ViewerUiText::PluginFieldValue(index) => {
                **text = match &config {
                    Some((plugin, fields)) => match fields.get(index) {
                        Some(_)
                            if panel.editing_field == Some(index)
                                && text_entry.text(TextEntryTarget::PluginField).is_some() =>
                        {
                            format!(
                                "{}|",
                                truncated(
                                    text_entry
                                        .text(TextEntryTarget::PluginField)
                                        .unwrap_or_default(),
                                    DETAIL_VALUE_CHARS
                                )
                            )
                        }
                        Some(field) => truncated(
                            &field_text(field, &panel.effective(&plugin.id, field)),
                            DETAIL_VALUE_CHARS,
                        ),
                        None => String::new(),
                    },
                    None => String::new(),
                };
            }
            ViewerUiText::PluginLogText => {
                **text = log_text(&panel);
            }
            _ => {}
        }
    }
}

/// Colors each row's status badge by its plugin's status.
fn style_plugin_status(
    panel: Res<PluginsPanel>,
    mut badges: Query<(&ViewerUiText, &mut MenuText)>,
) {
    for (kind, mut ink) in &mut badges {
        if let ViewerUiText::PluginRowStatus(index) = *kind {
            if let Some(plugin) = panel.plugin_at(index) {
                ink.set_if_neq(MenuText::new(TextRole::Body, status_ink(plugin.status)));
            }
        }
    }
}

/// The newest lines of the open log, or why there are none.
fn log_text(panel: &PluginsPanel) -> String {
    let Some((id, PluginDetail::Logs)) = &panel.detail else {
        return String::new();
    };
    match panel.logs.get(id) {
        None => "Loading log...".to_owned(),
        Some(lines) if lines.is_empty() => "The log is empty.".to_owned(),
        Some(lines) => {
            let from = lines.len().saturating_sub(LOG_LINES_SHOWN);
            lines[from..]
                .iter()
                .map(|line| truncated(line, LOG_LINE_CHARS))
                .collect::<Vec<_>>()
                .join("\n")
        }
    }
}

pub fn update_plugins_panels(
    pause_menu: Res<PauseMenuState>,
    panel: Res<PluginsPanel>,
    mut panel_query: UiPanelQuery,
) {
    let config = panel.open_config();
    let field_count = config.as_ref().map_or(0, |(_, fields)| fields.len());
    let detail = panel.detail.as_ref().map(|(_, kind)| *kind);
    for (mut node, kind) in &mut panel_query {
        match *kind {
            ViewerUiPanel::PausePlugins => {
                node.display =
                    display_if(pause_menu.paused && pause_menu.screen == PauseScreen::Plugins);
            }
            ViewerUiPanel::PluginRow(index) => {
                node.display = display_if(index < panel.plugins.len().min(PLUGIN_ROWS));
            }
            ViewerUiPanel::PluginConfirm(index) => {
                node.display = display_if(panel.confirm.as_ref().is_some_and(|pending| {
                    panel
                        .plugin_at(index)
                        .is_some_and(|plugin| plugin.id == pending.plugin_id)
                }));
            }
            ViewerUiPanel::PluginDetail => node.display = display_if(detail.is_some()),
            ViewerUiPanel::PluginField(index) => {
                node.display = display_if(index < field_count);
            }
            ViewerUiPanel::PluginConfigActions => {
                node.display = display_if(detail == Some(PluginDetail::Config));
            }
            ViewerUiPanel::PluginLogs => {
                node.display = display_if(detail == Some(PluginDetail::Logs));
            }
            _ => {}
        }
    }
}

pub fn update_plugins_button_colors(
    panel: Res<PluginsPanel>,
    mut button_query: UiButtonColorQuery,
) {
    let config_open = panel.open_config();
    for (button, interaction, color) in &mut button_query {
        let enabled_when = |plugin_index: usize, applies: fn(&PluginSummary) -> bool| {
            panel.actionable()
                && panel.confirm.is_none()
                && panel.previewing.is_none()
                && panel.plugin_at(plugin_index).is_some_and(applies)
        };
        match *button {
            ViewerUiButton::PausePlugins => set_button_color(color, false, interaction),
            ViewerUiButton::PluginsRefresh => {
                if panel.connected && panel.support == Support::Supported {
                    set_button_color(color, false, interaction);
                } else {
                    set_disabled_button_color(color);
                }
            }
            ViewerUiButton::PluginEnable(index) => {
                if enabled_when(index, |plugin| !plugin.enabled) {
                    set_button_color(color, false, interaction);
                } else {
                    set_disabled_button_color(color);
                }
            }
            ViewerUiButton::PluginDisable(index) => {
                if enabled_when(index, |plugin| plugin.enabled) {
                    set_button_color(color, false, interaction);
                } else {
                    set_disabled_button_color(color);
                }
            }
            ViewerUiButton::PluginRestart(index) => {
                if enabled_when(index, |plugin| plugin.enabled) {
                    set_button_color(color, false, interaction);
                } else {
                    set_disabled_button_color(color);
                }
            }
            ViewerUiButton::PluginToggleConfig(index) => {
                let open = panel.detail.as_ref().is_some_and(|(id, kind)| {
                    *kind == PluginDetail::Config
                        && panel
                            .plugin_at(index)
                            .is_some_and(|plugin| &plugin.id == id)
                });
                if panel
                    .plugin_at(index)
                    .is_some_and(|plugin| plugin.config_panel.is_some())
                {
                    set_button_color(color, open, interaction);
                } else {
                    set_disabled_button_color(color);
                }
            }
            ViewerUiButton::PluginToggleLogs(index) => {
                let open = panel.detail.as_ref().is_some_and(|(id, kind)| {
                    *kind == PluginDetail::Logs
                        && panel
                            .plugin_at(index)
                            .is_some_and(|plugin| &plugin.id == id)
                });
                set_button_color(color, open, interaction);
            }
            ViewerUiButton::PluginConfirm(_) | ViewerUiButton::PluginCancel(_) => {
                set_button_color(color, false, interaction);
            }
            ViewerUiButton::PluginFieldStep(index, _) | ViewerUiButton::PluginFieldEdit(index) => {
                let editable = config_open
                    .as_ref()
                    .and_then(|(_, fields)| fields.get(index))
                    .is_some_and(|field| !field.disabled);
                if editable {
                    set_button_color(color, false, interaction);
                } else {
                    set_disabled_button_color(color);
                }
            }
            ViewerUiButton::PluginSaveConfig => {
                if panel.actionable() && panel.config_edited() {
                    set_button_color(color, false, interaction);
                } else {
                    set_disabled_button_color(color);
                }
            }
            ViewerUiButton::PluginResetConfig => {
                if panel.config_edited() {
                    set_button_color(color, false, interaction);
                } else {
                    set_disabled_button_color(color);
                }
            }
            ViewerUiButton::PluginRefreshLogs => set_button_color(color, false, interaction),
            _ => {}
        }
    }
}

/// Registers the plugins screen's systems.
pub struct PluginsPanelPlugin;

impl Plugin for PluginsPanelPlugin {
    fn build(&self, app: &mut App) {
        app.init_resource::<PluginsPanel>().add_systems(
            Update,
            (
                handle_plugins_buttons,
                tick_plugins_panel,
                (
                    update_plugins_text,
                    update_plugins_panels,
                    update_plugins_button_colors,
                    style_plugin_status,
                )
                    .after(handle_plugins_buttons),
            ),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn plugin(id: &str, enabled: bool) -> PluginSummary {
        PluginSummary {
            id: id.to_owned(),
            alias: "alias".to_owned(),
            name: id.to_owned(),
            version: "1.0.0".to_owned(),
            description: "does things".to_owned(),
            runtime: PluginRuntimeKind::Rust,
            roles: vec![PluginRole::Source, PluginRole::Layout],
            enabled,
            builtin: id.starts_with("builtin:"),
            status: if enabled {
                PluginStatus::Running
            } else {
                PluginStatus::Disabled
            },
            status_message: None,
            dependencies: Vec::new(),
            dependents: Vec::new(),
            permissions: Vec::new(),
            os_trusted: false,
            config_panel: None,
            can_rollback: false,
        }
    }

    fn with_config(mut summary: PluginSummary) -> PluginSummary {
        summary.config_panel = Some(ControlPanel {
            widgets: vec![
                ControlWidget::Toggle {
                    id: "verbose".to_owned(),
                    label: "Verbose".to_owned(),
                    detail: None,
                    value: false,
                    disabled: false,
                    submits: false,
                    submit_action: None,
                    persist: Default::default(),
                },
                ControlWidget::Slider {
                    id: "depth".to_owned(),
                    label: "Depth".to_owned(),
                    detail: None,
                    value: 2.0,
                    minimum: 0.0,
                    maximum: 3.0,
                    step: 1.0,
                    disabled: false,
                    submits: false,
                    unit: Some("levels".to_owned()),
                    editable: false,
                    submit_action: None,
                    meter_style: None,
                    persist: Default::default(),
                },
                ControlWidget::Select {
                    id: "mode".to_owned(),
                    label: "Mode".to_owned(),
                    detail: None,
                    value: "fast".to_owned(),
                    options: vec![
                        ControlOption {
                            value: "fast".to_owned(),
                            label: "Fast".to_owned(),
                            detail: None,
                        },
                        ControlOption {
                            value: "slow".to_owned(),
                            label: "Slow".to_owned(),
                            detail: None,
                        },
                    ],
                    disabled: false,
                    submits: false,
                    searchable: false,
                    compact: false,
                    placeholder: None,
                    submit_action: None,
                    persist: Default::default(),
                },
                ControlWidget::Text {
                    id: "name".to_owned(),
                    label: "Name".to_owned(),
                    detail: None,
                    value: "one".to_owned(),
                    disabled: false,
                    submits: false,
                    placeholder: None,
                    prefix: None,
                    clearable: false,
                    submit_on_enter: false,
                    submit_action: None,
                    persist: Default::default(),
                },
            ],
            ..default()
        });
        summary
    }

    fn ready(plugins: Vec<PluginSummary>) -> PluginsPanel {
        let mut panel = PluginsPanel::default();
        panel.set_supported(true);
        panel.set_connected(true);
        panel.show_list(PluginsListResponse {
            plugins,
            rollback_available: false,
        });
        panel
    }

    fn list(plugins: Vec<PluginSummary>) -> PluginsListResponse {
        PluginsListResponse {
            plugins,
            rollback_available: false,
        }
    }

    #[test]
    fn the_status_line_explains_why_there_is_no_list() {
        let mut panel = PluginsPanel::default();
        assert_eq!(panel.status_line(), "Not connected to a server.");
        panel.set_connected(true);
        panel.set_supported(false);
        assert_eq!(panel.status_line(), "This server does not offer plugins.");
        panel.set_supported(true);
        assert_eq!(panel.status_line(), "Loading plugins...");
        panel.fail("404 Not Found");
        assert_eq!(panel.status_line(), "Plugins unavailable: 404 Not Found");
        panel.show_list(list(vec![]));
        assert_eq!(panel.status_line(), "No plugins found.");
        panel.show_list(list(
            (0..12).map(|n| plugin(&format!("p{n}"), true)).collect(),
        ));
        assert_eq!(panel.status_line(), "12 plugins (+2 more not shown)");
        panel.fail("Restart failed");
        assert!(panel.status_line().ends_with("Restart failed"));
    }

    #[test]
    fn rows_show_runtime_roles_origin_and_status() {
        let builtin = plugin("builtin:url-catalog", true);
        assert_eq!(badges(&builtin), "rust · source · layout · built-in");
        let local = plugin("path:/plugins/one", false);
        assert_eq!(badges(&local), "rust · source · layout · local path");
        let mut crashed = plugin("builtin:x", true);
        crashed.status = PluginStatus::Crashed;
        crashed.status_message = Some("exited with code 3".to_owned());
        assert_eq!(status_label(crashed.status), "Crashed");
        assert_eq!(status_ink(crashed.status), MenuInk::Error);
        assert!(detail_line(&crashed).contains("exited with code 3"));
        assert!(detail_line(&crashed).starts_with("builtin:x (alias)"));
    }

    #[test]
    fn a_switch_with_nothing_to_confirm_goes_straight_ahead() {
        let mut panel = ready(vec![plugin("a", true)]);
        panel.begin_toggle(0, false);
        assert_eq!(
            panel.take_requests(),
            vec![PluginsRequest::Preview {
                plugin_id: "a".to_owned(),
                op: PluginPreviewOp::Disable,
            }]
        );
        // Keys wait while the preview is out.
        panel.begin_toggle(0, false);
        assert!(panel.take_requests().is_empty());
        panel.resolve_preview("a", false, vec![], None);
        assert_eq!(
            panel.take_requests(),
            vec![PluginsRequest::Disable {
                plugin_id: "a".to_owned(),
                cascade: false
            }]
        );
        assert!(panel.confirmation().is_none());
    }

    #[test]
    fn dependents_or_lost_arrangements_ask_before_a_cascading_disable() {
        let mut panel = ready(vec![plugin("a", true)]);
        panel.begin_toggle(0, false);
        panel.take_requests();
        panel.resolve_preview(
            "a",
            false,
            vec!["b".to_owned(), "c".to_owned()],
            Some("3 saved arrangements (2 cameras) won't carry over".to_owned()),
        );
        assert!(panel.take_requests().is_empty());
        let text = panel.confirmation().unwrap().text();
        assert!(text.contains("b, c"), "{text}");
        assert!(
            text.contains("3 saved arrangements (2 cameras) won't carry over"),
            "{text}"
        );
        panel.confirm_pending();
        assert_eq!(
            panel.take_requests(),
            vec![PluginsRequest::Disable {
                plugin_id: "a".to_owned(),
                cascade: true
            }]
        );

        panel.begin_toggle(0, false);
        panel.take_requests();
        panel.resolve_preview(
            "a",
            false,
            vec![],
            Some("1 saved arrangements (0 cameras) won't carry over".to_owned()),
        );
        assert!(panel.confirmation().is_some());
        panel.cancel_pending();
        assert!(panel.confirmation().is_none());
        assert!(panel.take_requests().is_empty());
    }

    #[test]
    fn enabling_and_restarting_follow_the_plugin_state() {
        let mut panel = ready(vec![plugin("a", false), plugin("b", true)]);
        panel.restart(0);
        assert!(
            panel.take_requests().is_empty(),
            "a disabled plugin has nothing to restart"
        );
        panel.restart(1);
        assert_eq!(
            panel.take_requests(),
            vec![PluginsRequest::Restart {
                plugin_id: "b".to_owned()
            }]
        );
        // Enabling an enabled plugin does nothing.
        panel.begin_toggle(1, true);
        assert!(panel.take_requests().is_empty());
        panel.begin_toggle(0, true);
        panel.resolve_preview("a", true, vec![], None);
        let requests = panel.take_requests();
        assert_eq!(requests.len(), 2);
        assert_eq!(
            requests[1],
            PluginsRequest::Enable {
                plugin_id: "a".to_owned()
            }
        );
        // A busy panel takes no new work.
        panel.set_busy(true);
        panel.restart(1);
        assert!(panel.take_requests().is_empty());
    }

    #[test]
    fn a_change_shows_the_new_list_and_asks_for_a_session_refresh() {
        let mut panel = ready(vec![plugin("a", true)]);
        assert!(!panel.take_projection_refresh());
        panel.changed(list(vec![plugin("a", false)]), "Disabled a.");
        assert!(!panel.plugins()[0].enabled);
        assert!(panel.status_line().ends_with("Disabled a."));
        assert!(panel.take_projection_refresh());
        assert!(!panel.take_projection_refresh());
    }

    #[test]
    fn config_edits_stay_drafts_until_saved_and_drop_when_back_to_saved() {
        let mut panel = ready(vec![with_config(plugin("a", true))]);
        panel.toggle_detail(0, PluginDetail::Config);
        let fields = panel.open_config().unwrap().1;
        assert_eq!(
            fields
                .iter()
                .map(|field| field.id.as_str())
                .collect::<Vec<_>>(),
            ["verbose", "depth", "mode", "name"]
        );
        assert!(!panel.config_edited());
        panel.step_field(0, Step::Higher);
        panel.step_field(1, Step::Higher);
        panel.step_field(1, Step::Higher);
        panel.step_field(2, Step::Higher);
        panel.set_text_field(3, "two".to_owned());
        assert!(panel.config_edited());
        // The depth stops at its maximum.
        let field = &panel.open_config().unwrap().1[1];
        assert_eq!(panel.effective("a", field), ControlValue::Number(3.0));
        panel.step_field(0, Step::Lower);
        panel.reset_config();
        assert!(!panel.config_edited());

        panel.step_field(0, Step::Higher);
        panel.set_text_field(3, "two".to_owned());
        panel.save_config();
        assert_eq!(
            panel.take_requests(),
            vec![PluginsRequest::Configure {
                plugin_id: "a".to_owned(),
                values: ControlValues::from([
                    ("verbose".to_owned(), ControlValue::Bool(true)),
                    ("depth".to_owned(), ControlValue::Number(2.0)),
                    ("mode".to_owned(), ControlValue::Text("fast".to_owned())),
                    ("name".to_owned(), ControlValue::Text("two".to_owned())),
                ])
            }]
        );
        panel.config_saved("a", list(vec![with_config(plugin("a", true))]));
        assert!(!panel.config_edited());
        assert!(panel.take_projection_refresh());
    }

    #[test]
    fn drafts_are_kept_per_plugin_and_do_not_touch_the_layout_controls() {
        let mut panel = ready(vec![
            with_config(plugin("a", true)),
            with_config(plugin("b", true)),
        ]);
        panel.toggle_detail(0, PluginDetail::Config);
        panel.step_field(0, Step::Higher);
        panel.toggle_detail(1, PluginDetail::Config);
        assert!(!panel.config_edited(), "b has no edits");
        panel.toggle_detail(0, PluginDetail::Config);
        assert!(
            panel.config_edited(),
            "a's edit survived opening another form"
        );
        // A plugin that disappears takes its draft along.
        panel.show_list(list(vec![with_config(plugin("b", true))]));
        assert!(panel.detail().is_none());
        assert!(!panel.drafts.contains_key("a"));
    }

    #[test]
    fn a_plugin_without_settings_opens_no_form_and_logs_ask_for_lines() {
        let mut panel = ready(vec![plugin("a", true)]);
        panel.toggle_detail(0, PluginDetail::Config);
        assert!(panel.detail().is_none());
        panel.toggle_detail(0, PluginDetail::Logs);
        assert_eq!(
            panel.take_requests(),
            vec![PluginsRequest::Logs {
                plugin_id: "a".to_owned()
            }]
        );
        assert_eq!(log_text(&panel), "Loading log...");
        panel.set_logs("a", (0..20).map(|n| format!("line {n}")).collect());
        let shown = log_text(&panel);
        assert!(
            shown.starts_with("line 8") && shown.ends_with("line 19"),
            "{shown}"
        );
        panel.set_logs("a", vec![]);
        assert_eq!(log_text(&panel), "The log is empty.");
    }

    #[test]
    fn an_open_log_refreshes_on_a_throttle_and_only_while_the_menu_is_open() {
        let mut panel = ready(vec![plugin("a", true)]);
        panel.toggle_detail(0, PluginDetail::Logs);
        panel.take_requests();
        panel.tick(10.0, true);
        assert_eq!(panel.take_requests().len(), 1);
        panel.tick(10.5, true);
        assert!(panel.take_requests().is_empty());
        panel.tick(12.1, false);
        assert!(panel.take_requests().is_empty());
        panel.tick(12.1, true);
        assert_eq!(panel.take_requests().len(), 1);
        panel.refresh_logs();
        panel.refresh_logs();
        assert_eq!(
            panel.take_requests().len(),
            1,
            "a pending refresh is not doubled"
        );
    }

    #[test]
    fn field_steps_follow_each_kind() {
        let panel = with_config(plugin("a", true)).config_panel.unwrap();
        let fields = config_fields(&panel);
        assert_eq!(
            stepped(&fields[0], &ControlValue::Bool(false), Step::Lower),
            Some(ControlValue::Bool(true))
        );
        assert_eq!(
            stepped(
                &fields[2],
                &ControlValue::Text("slow".to_owned()),
                Step::Higher
            ),
            Some(ControlValue::Text("slow".to_owned()))
        );
        assert_eq!(
            stepped(
                &fields[2],
                &ControlValue::Text("slow".to_owned()),
                Step::Lower
            ),
            Some(ControlValue::Text("fast".to_owned()))
        );
        assert_eq!(
            stepped(
                &fields[3],
                &ControlValue::Text("x".to_owned()),
                Step::Higher
            ),
            None
        );
        assert_eq!(
            field_text(&fields[1], &ControlValue::Number(2.0)),
            "2 levels"
        );
        assert_eq!(
            field_text(&fields[2], &ControlValue::Text("fast".to_owned())),
            "Fast"
        );
    }

    #[test]
    fn a_failed_request_before_the_list_makes_the_screen_unavailable() {
        let mut panel = PluginsPanel::default();
        panel.set_connected(true);
        panel.set_supported(true);
        panel.request_list();
        panel.request_list();
        assert_eq!(panel.take_requests(), vec![PluginsRequest::List]);
        panel.fail("connection refused");
        assert_eq!(
            panel.status_line(),
            "Plugins unavailable: connection refused"
        );
    }
}
