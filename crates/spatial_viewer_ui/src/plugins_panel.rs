//! The plugins screen of the pause menu: every plugin the host manages on one
//! row, with its state and a switch. A row opens to what the plugin is, its
//! other keys, its settings form and a tail of its log.
//!
//! Rows keep their place while the page is open, whatever the host answers: a
//! plugin that goes leaves its row behind, and a new one comes last.
//!
//! The screen holds no connection. Keys queue [`PluginsRequest`]s that the
//! viewer runs in the background, and the viewer hands the answers back
//! through the methods of [`PluginsPanel`], so a slow host never stalls a
//! frame. Turning a plugin on or off first asks the host what it would
//! change; when other plugins depend on it, or saved arrangements would be
//! stranded, the row asks for confirmation before anything happens.

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use bevy::prelude::*;
use spatial_api::{
    ControlOption, ControlPanel, ControlValue, ControlValues, ControlWidget, PluginInstallEvent,
    PluginInstallPlanNode, PluginPreviewOp, PluginResolveResponse, PluginRole, PluginRuntimeKind,
    PluginStatus, PluginSummary, PluginsListResponse, ViewerModuleSummary, ViewerSurfaceKind,
};

use crate::choice_control::{
    choice_active, choice_key_enabled, choice_option_label, choice_press, field_form, field_hint,
    spawn_choice_parts, ChoiceForm, ChoiceKeys, ComboChoices, ComboOwner, FieldForm, FieldPart,
    MenuCombobox,
};
use crate::focus::{BrieflyOff, FocusRegion, SafeAnswer};
use crate::hud_chrome::{spawn_expand_arrow, ExpandArrowTarget};
use crate::hud_style::{Chassis, HudKey, HudToggle, TextRole};
use crate::kit::{
    fit_texts, spawn_key_with, spawn_step_keys, switch, tip_cut_texts, FitText, KeySize,
    SwitchSize, TipWhenCut,
};
use crate::menu_style::{
    chevron, key_node, spawn_key, spawn_key_row, spawn_menu_body, spawn_menu_text,
    spawn_small_key_content, KeyRow, MenuInk, MenuScrollBody, MenuText, SMALL_KEY_HEIGHT,
    WELL_ROW_HEIGHT,
};
use crate::pause_window::spawn_page;
use crate::text_entry::{TextEntry, TextEntryBox, TextEntryTarget};
use crate::text_field_view::{
    set_field_hints, spawn_text_field, FieldWidth, TextField, TextFieldBinding, TextFieldViewport,
};
use crate::{
    display_if, set_button_color, set_disabled_button_color, set_disabled_switch, set_field,
    set_text_if_neq, ButtonInteractionQuery, PauseMenuState, PauseScreen, Step, UiButtonColorQuery,
    UiPanelQuery, UiTextQuery, ViewerUiButton, ViewerUiPanel, ViewerUiText,
};

/// Plugins shown on each page.
pub const PLUGIN_ROWS: usize = 16;
/// Settings fields the form has room for.
pub const PLUGIN_FIELD_ROWS: usize = 8;
/// Log lines shown, newest last.
const LOG_LINES_SHOWN: usize = 12;
/// Longest line kept of what a plugin or its log says.
const LOG_LINE_CHARS: usize = 96;
/// Longest log line or status message a tip or an open row shows whole.
const MESSAGE_CHARS: usize = 600;
/// Height of a line of the log, which keeps its height as lines come in.
const LOG_LINE_HEIGHT: f32 = 16.0;
/// What a plugin's name keeps in a very narrow window.
const NAME_MIN_WIDTH: f32 = 40.0;
/// Room for the install box's whole hint. Its keys go under it when the line
/// has less.
const SPEC_WIDTH: f32 = 370.0;
/// How often an open log asks the host for new lines.
const LOG_REFRESH_SECONDS: f64 = 2.0;
const DETAIL_VALUE_CHARS: usize = 36;
/// Longest choice a combobox key shows before it is cut short.
const CHOICE_CHARS: usize = 48;
/// Plan nodes one page of the approval view holds; the pager reaches the rest.
pub const PLAN_ROWS: usize = 6;
/// Install log lines shown, newest last.
const INSTALL_LINES_SHOWN: usize = 10;
/// Install log lines kept.
const INSTALL_LINES_KEPT: usize = 200;
const PLAN_LINE_CHARS: usize = 110;
/// Said whenever an install runs native, Python or Go code.
pub const OS_TRUST_DISCLOSURE: &str =
    "Building and running native, Python or Go plugins executes their code with your user privileges.";
/// Said when an install only contains sandboxed WebAssembly viewer modules.
pub const WASM_SANDBOX_DISCLOSURE: &str =
    "Sandboxed WebAssembly viewer plugins run with zero OS access and are not OS-trusted.";
/// Maximum recent sandbox log lines shown inline beside a quarantined module.
const QUARANTINE_INLINE_LOG_LINES: usize = 3;

/// Live viewer-side runtime state of one `[[viewer_modules]]` module.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum ViewerModuleRuntimeStatus {
    /// Compiled, initialized, and active inside the viewer sandbox.
    Loaded,
    /// Trapped or violated the ABI and isolated until manually reloaded.
    Quarantined,
    /// Fetching or Cranelift-compiling off the main thread.
    Compiling,
    /// Unloaded or owning plugin is disabled.
    #[default]
    Disabled,
}

impl ViewerModuleRuntimeStatus {
    pub fn label(self) -> &'static str {
        match self {
            Self::Loaded => "Loaded",
            Self::Quarantined => "Quarantined",
            Self::Compiling => "Compiling",
            Self::Disabled => "Disabled",
        }
    }
}

/// Live runtime state, fault diagnostic, and recent sandbox log lines for one
/// viewer module, reported into [`PluginsPanel`] by the viewer coordinator.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ViewerModuleRuntimeInfo {
    pub status: ViewerModuleRuntimeStatus,
    /// Fault reason / trap kind when quarantined or rejected by host validation.
    pub fault_detail: Option<String>,
    /// Recent sandbox log lines emitted by this module.
    pub recent_logs: Vec<String>,
}

/// Local viewer-side commands emitted by [`PluginsPanel`] (handled by the
/// viewer sandbox coordinator rather than host HTTP endpoints).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PluginPanelCommand {
    /// User clicked **Reload module** on a plugin's viewer module.
    ReloadViewerModule {
        plugin_id: String,
        module_id: String,
    },
}

/// Human-readable surface badge label for a viewer module surface kind.
pub fn surface_badge_label(surface: ViewerSurfaceKind) -> &'static str {
    match surface {
        ViewerSurfaceKind::Ui => "UI",
        ViewerSurfaceKind::Scene3d => "3D",
        ViewerSurfaceKind::PixelBuffer => "2D Canvas",
        ViewerSurfaceKind::Unknown => "Unknown",
    }
}

/// Formats a canonical permission token for approval dialogs, clarifying
/// viewer-scoped capabilities while preserving the exact canonical token.
pub fn format_viewer_permission(token: &str) -> String {
    match token {
        "viewer:ui" => "viewer:ui (HUD panel surface)".to_owned(),
        "viewer:scene_3d" => "viewer:scene_3d (3D scene primitives)".to_owned(),
        "viewer:pixel_buffer" => "viewer:pixel_buffer (2D pixel canvas)".to_owned(),
        "viewer:scene_read" => "viewer:scene_read (privacy-scoped scene context)".to_owned(),
        "viewer:input" => "viewer:input (plugin surface pointer and key input)".to_owned(),
        "viewer:scenery" => {
            "viewer:scenery (presets, camera views and picture effects on click)".to_owned()
        }
        "viewer:morph" => {
            "viewer:morph (arrange the catalog into an image or video you choose, and preview it)"
                .to_owned()
        }
        other if other.starts_with("viewer:dispatch_action:") => {
            format!("{other} (click-gated own action)")
        }
        other if other.starts_with("viewer:http:") || other.starts_with("viewer:plugin_http:") => {
            format!("{other} (scoped own backend HTTP route)")
        }
        other => other.to_owned(),
    }
}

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
    /// What installing a resolved plan would change for saved arrangements.
    PreviewPlan {
        plan_id: String,
        plugin_ids: Vec<String>,
    },
    /// What rolling back would change for saved arrangements.
    PreviewRollback,
    /// Resolves a GitHub specifier, or every installed plugin's updates.
    Resolve {
        spec: String,
        update_all: bool,
    },
    /// Installs an approved plan, streaming its progress.
    Install {
        plan_id: String,
    },
    Uninstall {
        plugin_id: String,
    },
    Rollback,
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
    /// Runtime of the toggled plugin, used to show sandboxed vs OS-trusted status.
    pub runtime: Option<PluginRuntimeKind>,
    /// Whether the plugin runs OS-trusted host code.
    pub os_trusted: bool,
    /// Viewer-scoped permission tokens declared by the plugin.
    pub viewer_permissions: Vec<String>,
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
        } else if self.arrangement_loss.is_some()
            || !self.enable
            || self.viewer_permissions.is_empty()
        {
            parts.push(format!("{verb} {} changes saved arrangements.", self.name));
        } else {
            parts.push(format!("Enable {}?", self.name));
        }
        if let Some(loss) = &self.arrangement_loss {
            parts.push(format!(
                "{}. They stay saved and return when it is enabled again.",
                capitalized(loss)
            ));
        }
        if self.enable {
            if self.runtime == Some(PluginRuntimeKind::Wasm) && !self.os_trusted {
                parts.push("Runtime: wasm (sandboxed, not OS-trusted).".to_owned());
            } else if self.os_trusted {
                parts.push("Runtime runs with your user privileges (OS-trusted).".to_owned());
            }
            if !self.viewer_permissions.is_empty() {
                let perms: Vec<String> = self
                    .viewer_permissions
                    .iter()
                    .map(|p| format_viewer_permission(p))
                    .collect();
                parts.push(format!("Viewer permissions: {}.", perms.join("; ")));
            }
        }
        parts.join(" ")
    }
}

/// An uninstall awaiting the user's word, or refused because other plugins
/// still need the plugin.
#[derive(Clone, Debug, PartialEq)]
pub struct PendingUninstall {
    pub plugin_id: String,
    pub name: String,
    /// Installed plugins that depend on it; any of them blocks the uninstall.
    pub blocked_by: Vec<String>,
    pub arrangement_loss: Option<String>,
    /// An update of a built-in: uninstalling it returns to the bundled copy.
    pub bundled_override: bool,
}

impl PendingUninstall {
    pub fn blocked(&self) -> bool {
        !self.blocked_by.is_empty()
    }

    /// What the row says while it waits for Confirm or Cancel.
    pub fn text(&self) -> String {
        if self.blocked() {
            return format!(
                "{} cannot be uninstalled while these installed plugins depend on it: {}. \
                 Uninstall or disable them first.",
                self.name,
                self.blocked_by.join(", ")
            );
        }
        if self.bundled_override {
            let mut text = format!(
                "Uninstall the update of {}? It returns to the version bundled with the viewer.",
                self.name
            );
            if let Some(loss) = &self.arrangement_loss {
                text.push_str(&format!(" {}.", capitalized(loss)));
            }
            return text;
        }
        let mut text = format!("Uninstall {}? Its files are removed.", self.name);
        if let Some(loss) = &self.arrangement_loss {
            text.push_str(&format!(
                " {}. They stay saved and return if it is installed again.",
                capitalized(loss)
            ));
        }
        text
    }
}

/// A resolved install or update waiting for approval.
#[derive(Clone, Debug, PartialEq)]
pub struct PlanReview {
    pub response: PluginResolveResponse,
    /// How much saved arrangement the plan would strand, already worded.
    pub arrangement_loss: Option<String>,
    /// The host is still working out what the plan changes.
    pub previewing: bool,
    /// The page of nodes on show, which is clamped to the pages there are.
    page: usize,
}

impl PlanReview {
    /// How many pages of [`PLAN_ROWS`] nodes the plan has.
    pub fn page_count(&self) -> usize {
        self.response.nodes.len().div_ceil(PLAN_ROWS).max(1)
    }

    /// The page on show, counting from zero.
    pub fn page(&self) -> usize {
        self.page.min(self.page_count() - 1)
    }

    /// Where the page on show starts in the plan's nodes.
    pub fn first_index(&self) -> usize {
        self.page() * PLAN_ROWS
    }

    /// The nodes on the page on show.
    pub fn page_nodes(&self) -> &[PluginInstallPlanNode] {
        let nodes = &self.response.nodes;
        let first = self.first_index();
        &nodes[first..nodes.len().min(first + PLAN_ROWS)]
    }

    /// Moves to the next or previous page, staying within the plan.
    pub fn step_page(&mut self, step: Step) {
        self.page = match step {
            Step::Higher => (self.page() + 1).min(self.page_count() - 1),
            Step::Lower => self.page().saturating_sub(1),
        };
    }

    /// Which nodes are on show out of how many, or nothing when one page
    /// holds them all.
    pub fn paging_text(&self) -> String {
        if self.page_count() == 1 {
            return String::new();
        }
        let first = self.first_index();
        format!(
            "Showing {}\u{2013}{} of {} plugins \u{b7} Page {} / {}",
            first + 1,
            first + self.page_nodes().len(),
            self.response.nodes.len(),
            self.page() + 1,
            self.page_count()
        )
    }

    /// Whether the plan can be approved: it changes something, nothing blocks
    /// it, and the arrangement check is back.
    pub fn approvable(&self) -> bool {
        !self.response.nodes.is_empty()
            && self.response.preflight_errors.is_empty()
            && !self.response.plan_id.is_empty()
            && !self.previewing
    }

    pub fn summary(&self) -> String {
        let changes = self.response.nodes.len();
        let updates = self
            .response
            .nodes
            .iter()
            .filter(|node| node.is_update)
            .count();
        let mut text = format!(
            "{changes} plugin{} to install or update",
            if changes == 1 { "" } else { "s" }
        );
        if updates > 0 {
            text.push_str(&format!(
                " ({updates} update{})",
                if updates == 1 { "" } else { "s" }
            ));
        }
        if self.previewing {
            text.push_str(". Checking saved arrangements...");
        }
        text
    }

    /// The trust sentence to show: always when something runs native code, and
    /// an explicit sandboxed notice when installing viewer-only Wasm plugins.
    pub fn disclosure(&self) -> String {
        if self.response.nodes.iter().any(|node| node.os_trusted) {
            OS_TRUST_DISCLOSURE.to_owned()
        } else if !self.response.disclosure.is_empty() {
            self.response.disclosure.clone()
        } else if self
            .response
            .nodes
            .iter()
            .any(|node| node.runtime == PluginRuntimeKind::Wasm)
        {
            WASM_SANDBOX_DISCLOSURE.to_owned()
        } else {
            String::new()
        }
    }

    /// What blocks approval, one per line.
    pub fn preflight(&self) -> String {
        if self.response.preflight_errors.is_empty() {
            return String::new();
        }
        let mut lines = vec!["Cannot install yet:".to_owned()];
        lines.extend(
            self.response
                .preflight_errors
                .iter()
                .map(|error| format!("- {}", truncated(error, PLAN_LINE_CHARS))),
        );
        lines.join("\n")
    }

    pub fn loss(&self) -> String {
        self.arrangement_loss
            .as_ref()
            .map(|loss| {
                format!(
                    "{}. They stay saved and return if the change is undone.",
                    capitalized(loss)
                )
            })
            .unwrap_or_default()
    }
}

/// `1.0.0` or, for an update, `1.0.0 -> 1.1.0`.
pub fn node_version_text(node: &PluginInstallPlanNode) -> String {
    match (&node.previous_version, node.is_update) {
        (Some(previous), true) if *previous != node.version => {
            format!("{previous} -> {}", node.version)
        }
        (Some(_), true) => format!("{} (reinstall)", node.version),
        _ => node.version.clone(),
    }
}

/// A node's name and version change.
pub fn node_title(node: &PluginInstallPlanNode) -> String {
    let name = if node.name.is_empty() {
        &node.id
    } else {
        &node.name
    };
    format!("{name}  {}", node_version_text(node))
}

/// A node's id, runtime, commit and how its contents are verified. The
/// digests are pinned and checked; nothing here claims a signature.
pub fn node_meta(node: &PluginInstallPlanNode) -> String {
    let commit: String = node.commit_sha.chars().take(7).collect();
    let mut parts = vec![
        node.id.clone(),
        runtime_label(node.runtime).to_owned(),
        format!("commit {commit}"),
        if node.digest_verified {
            "Digest verified".to_owned()
        } else {
            "Digest not verified".to_owned()
        },
    ];
    if node.os_trusted {
        parts.push("runs with your user privileges".to_owned());
    } else if node.runtime == PluginRuntimeKind::Wasm {
        parts.push("sandboxed Wasm (not OS-trusted)".to_owned());
    } else if node.runtime == PluginRuntimeKind::Luau {
        parts.push("sandboxed Luau (not OS-trusted)".to_owned());
    }
    if !node.viewer_modules.is_empty() {
        let mods: Vec<String> = node
            .viewer_modules
            .iter()
            .map(|module| {
                let surfaces: Vec<&str> = module
                    .surfaces
                    .iter()
                    .copied()
                    .map(surface_badge_label)
                    .collect();
                let raw_name = if module.label.is_empty() {
                    module.id.as_str()
                } else {
                    module.label.as_str()
                };
                let name = flatten_untrusted_line(raw_name, LOG_LINE_CHARS);
                if surfaces.is_empty() {
                    name
                } else {
                    format!("{name} [{}]", surfaces.join(", "))
                }
            })
            .collect();
        parts.push(format!("viewer modules: {}", mods.join("; ")));
    } else if node.viewer_module_count > 0 {
        parts.push(format!(
            "{} viewer module{}",
            node.viewer_module_count,
            if node.viewer_module_count == 1 {
                ""
            } else {
                "s"
            }
        ));
    }
    parts.join(" · ")
}

/// `heading` over `permissions`, one per line and whole: approving grants
/// every one of them, so none is cut short.
fn permission_lines(heading: &str, permissions: &[String]) -> String {
    let mut lines = vec![format!("{heading} ({}):", permissions.len())];
    lines.extend(
        permissions
            .iter()
            .map(|permission| format!("- {}", format_viewer_permission(permission))),
    );
    lines.join("\n")
}

/// Every permission a node asks for.
pub fn node_permissions(node: &PluginInstallPlanNode) -> String {
    if node.permissions.is_empty() {
        return "Asks for no permissions.".to_owned();
    }
    permission_lines("Permissions", &node.permissions)
}

/// The permissions an update adds, for highlighting.
pub fn node_added_permissions(node: &PluginInstallPlanNode) -> String {
    if node.added_permissions.is_empty() {
        return String::new();
    }
    permission_lines("New in this update", &node.added_permissions)
}

/// The progress of an install the host is streaming.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct InstallProgress {
    pub lines: VecDeque<String>,
    /// How it ended: what was installed, or why not.
    pub outcome: Option<Result<String, String>>,
}

impl InstallProgress {
    fn push(&mut self, line: String) {
        if self.lines.len() >= INSTALL_LINES_KEPT {
            self.lines.pop_front();
        }
        self.lines.push_back(line);
    }

    pub fn finished(&self) -> bool {
        self.outcome.is_some()
    }

    /// The newest lines, then how it ended.
    pub fn text(&self) -> String {
        let from = self.lines.len().saturating_sub(INSTALL_LINES_SHOWN);
        let mut lines: Vec<String> = self
            .lines
            .iter()
            .skip(from)
            .map(|line| truncated(line, PLAN_LINE_CHARS))
            .collect();
        match &self.outcome {
            None => lines.push("Working...".to_owned()),
            Some(Ok(message)) => lines.push(message.clone()),
            Some(Err(message)) => lines.push(format!("Failed: {message}")),
        }
        lines.join("\n")
    }
}

/// A rollback awaiting the user's word.
#[derive(Clone, Debug, PartialEq)]
pub struct PendingRollback {
    pub arrangement_loss: Option<String>,
}

impl PendingRollback {
    pub fn text(&self) -> String {
        let mut text = "Roll back to the previous plugin set? Plugins return to the versions \
                        and data they had before the last change."
            .to_owned();
        if let Some(loss) = &self.arrangement_loss {
            text.push_str(&format!(" {}.", capitalized(loss)));
        }
        text
    }
}

/// Whether the package manager can remove `plugin`: GitHub installs and
/// installed updates of built-ins.
pub fn can_uninstall(plugin: &PluginSummary) -> bool {
    plugin.bundled_override || (!plugin.builtin && plugin.id.starts_with("github.com/"))
}

fn capitalized(text: &str) -> String {
    let mut chars = text.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().chain(chars).collect(),
        None => String::new(),
    }
}

/// What the open row of a plugin shows under its keys.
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
    pub detail: String,
    pub placeholder: Option<String>,
    pub kind: FieldKind,
    pub disabled: bool,
    pub submit_on_enter: bool,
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
            let (id, label, detail, placeholder, kind, disabled) = match widget {
                ControlWidget::Toggle {
                    id,
                    label,
                    detail,
                    disabled,
                    ..
                } => (
                    id,
                    label,
                    detail.as_deref(),
                    None,
                    FieldKind::Toggle,
                    *disabled,
                ),
                ControlWidget::Select {
                    id,
                    label,
                    detail,
                    options,
                    disabled,
                    ..
                }
                | ControlWidget::Segmented {
                    id,
                    label,
                    detail,
                    options,
                    disabled,
                    ..
                } => (
                    id,
                    label,
                    detail.as_deref(),
                    None,
                    FieldKind::Choice(options.clone()),
                    *disabled,
                ),
                ControlWidget::Slider {
                    id,
                    label,
                    detail,
                    minimum,
                    maximum,
                    step,
                    unit,
                    disabled,
                    ..
                } => (
                    id,
                    label,
                    detail.as_deref(),
                    None,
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
                    detail,
                    placeholder,
                    disabled,
                    ..
                } => (
                    id,
                    label,
                    detail.as_deref(),
                    placeholder.clone(),
                    FieldKind::Text,
                    *disabled,
                ),
                _ => return None,
            };
            Some(ConfigField {
                id: id.clone(),
                label: if label.is_empty() {
                    id.clone()
                } else {
                    label.clone()
                },
                detail: detail.unwrap_or_default().trim().to_owned(),
                placeholder: placeholder.and_then(|p| {
                    let trimmed = p.trim();
                    (!trimmed.is_empty()).then(|| trimmed.to_owned())
                }),
                kind,
                disabled,
                submit_on_enter: matches!(
                    widget,
                    ControlWidget::Text {
                        submit_on_enter: true,
                        ..
                    }
                ),
                saved: widget.value()?,
            })
        })
        .collect()
}

/// `value` moved one `step` through a number `field`, or `None` when the
/// field is not a number or `value` is not one. Choices and switches are
/// picked by their own keys, never stepped.
pub(crate) fn stepped(
    field: &ConfigField,
    value: &ControlValue,
    step: Step,
) -> Option<ControlValue> {
    match (&field.kind, value) {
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

/// A part of a plugin's row that hides while it has nothing to show.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PluginRowPart {
    /// What needs the user, on the row itself.
    Note,
    /// Everything the row opens to.
    Body,
    About,
    Message,
    ViewerModules,
}

/// The part of row `.0` that the settings form or the log goes into.
#[derive(Component)]
struct PluginDetailSlot(usize);

/// A change to a plugin the host was asked for and has not answered yet.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PluginChange {
    Enable,
    Disable,
    Restart,
    Uninstall,
    Configure,
}

impl PluginChange {
    const fn label(self) -> &'static str {
        match self {
            Self::Enable => "Enabling",
            Self::Disable => "Disabling",
            Self::Restart => "Restarting",
            Self::Uninstall => "Uninstalling",
            Self::Configure => "Saving",
        }
    }
}

/// How a key of the page shows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Offer {
    /// It makes no sense for its plugin now.
    Hidden,
    /// Dimmed, and passed over by Tab.
    Off,
    /// Dimmed for a moment. It keeps the focus.
    Waiting,
    Ready,
}

impl Offer {
    fn ready_if(ready: bool) -> Self {
        if ready {
            Self::Ready
        } else {
            Self::Waiting
        }
    }
}

/// What the screen shows, and what its keys asked for.
#[derive(Resource, Default)]
pub struct PluginsPanel {
    support: Support,
    connected: bool,
    plugins: Vec<PluginSummary>,
    /// The page is open.
    is_on_show: bool,
    /// The id and name of the plugin of each row, over all pages. A plugin
    /// that goes while the page is open leaves its row there.
    rows: Vec<(String, String)>,
    /// The plugins whose rows are open.
    open: BTreeSet<String>,
    /// The change the host is making.
    running: Option<(String, PluginChange)>,
    /// Why the last thing asked of a plugin failed.
    problems: BTreeMap<String, String>,
    /// The newer versions the last check found.
    updates: BTreeMap<String, String>,
    page: usize,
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
    /// Live viewer-module runtime states keyed by `(plugin_id, module_id)`.
    viewer_module_states: BTreeMap<(String, String), ViewerModuleRuntimeInfo>,
    /// Local viewer commands emitted by UI buttons (e.g. manual module reload).
    commands: VecDeque<PluginPanelCommand>,
    refresh_projection: bool,
    /// The GitHub specifier or local path typed in the install bar.
    spec: String,
    rollback_available: bool,
    plan: Option<PlanReview>,
    install: Option<InstallProgress>,
    uninstall: Option<PendingUninstall>,
    rollback: Option<PendingRollback>,
    rollback_previewing: bool,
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
        if !connected {
            // What was asked for gets no answer.
            self.running = None;
            self.previewing = None;
            self.rollback_previewing = false;
        }
    }

    /// Whether the viewer is talking to a host.
    pub fn connected(&self) -> bool {
        self.connected
    }

    /// A request is running in the background.
    pub fn set_busy(&mut self, busy: bool) {
        self.busy = busy;
    }

    pub fn busy(&self) -> bool {
        self.busy
    }

    pub fn has_requests(&self) -> bool {
        !self.requests.is_empty()
    }

    /// Everything the keys queued since this was last called.
    pub fn take_requests(&mut self) -> Vec<PluginsRequest> {
        self.requests.drain(..).collect()
    }

    /// Local viewer-side commands queued since this was last called (such as
    /// manual **Reload module** clicks).
    pub fn take_commands(&mut self) -> Vec<PluginPanelCommand> {
        self.commands.drain(..).collect()
    }

    /// Records the live viewer-side runtime status, fault details, and recent
    /// sandbox logs for one `[[viewer_modules]]` entry.
    pub fn set_viewer_module_state(
        &mut self,
        plugin_id: impl Into<String>,
        module_id: impl Into<String>,
        info: ViewerModuleRuntimeInfo,
    ) {
        self.viewer_module_states
            .insert((plugin_id.into(), module_id.into()), info);
    }

    /// Clears recorded viewer-module runtime states for `plugin_id`.
    pub fn clear_viewer_module_states(&mut self, plugin_id: &str) {
        self.viewer_module_states
            .retain(|(pid, _), _| pid != plugin_id);
    }

    /// Looks up the live runtime info for `(plugin_id, module_id)`, if recorded.
    pub fn viewer_module_info(
        &self,
        plugin_id: &str,
        module_id: &str,
    ) -> Option<&ViewerModuleRuntimeInfo> {
        self.viewer_module_states
            .get(&(plugin_id.to_owned(), module_id.to_owned()))
    }

    /// Effective status of a plugin's viewer module, combining host metadata
    /// with live sandbox status.
    pub fn viewer_module_status(
        &self,
        plugin: &PluginSummary,
        module: &ViewerModuleSummary,
    ) -> ViewerModuleRuntimeStatus {
        if !plugin.enabled {
            return ViewerModuleRuntimeStatus::Disabled;
        }
        if let Some(info) = self.viewer_module_info(&plugin.id, &module.id) {
            return info.status;
        }
        if module.error.is_some() {
            ViewerModuleRuntimeStatus::Quarantined
        } else {
            ViewerModuleRuntimeStatus::Disabled
        }
    }

    /// Emits [`PluginPanelCommand::ReloadViewerModule`] for row `index`
    /// (preferring the first quarantined module, else the first declared
    /// viewer module).
    pub fn reload_viewer_module(&mut self, index: usize) {
        if !self.actionable() || self.confirm.is_some() || self.previewing.is_some() {
            return;
        }
        let Some(plugin) = self
            .plugin_at(index)
            .filter(|plugin| plugin.enabled && !plugin.viewer_modules.is_empty())
        else {
            return;
        };
        let target_module = plugin
            .viewer_modules
            .iter()
            .find(|module| {
                self.viewer_module_status(plugin, module) == ViewerModuleRuntimeStatus::Quarantined
            })
            .or_else(|| plugin.viewer_modules.first());
        let Some(module) = target_module else {
            return;
        };
        let command = PluginPanelCommand::ReloadViewerModule {
            plugin_id: plugin.id.clone(),
            module_id: module.id.clone(),
        };
        if !self.commands.contains(&command) {
            self.commands.push_back(command);
        }
    }

    /// Emits [`PluginPanelCommand::ReloadViewerModule`] for an explicit
    /// `(plugin_id, module_id)` pair.
    pub fn reload_viewer_module_by_id(
        &mut self,
        plugin_id: impl Into<String>,
        module_id: impl Into<String>,
    ) {
        let command = PluginPanelCommand::ReloadViewerModule {
            plugin_id: plugin_id.into(),
            module_id: module_id.into(),
        };
        if !self.commands.contains(&command) {
            self.commands.push_back(command);
        }
    }

    /// Multi-line summary of a plugin's declared `[[viewer_modules]]`:
    /// status (`Loaded`/`Quarantined`/`Compiling`/`Disabled`), surface badges
    /// (`UI`, `3D`, `2D Canvas`), and fault details + recent log lines when
    /// quarantined.
    pub fn viewer_modules_summary_text(&self, plugin: &PluginSummary) -> String {
        if plugin.viewer_modules.is_empty() {
            return String::new();
        }
        let mut lines = Vec::new();
        for module in &plugin.viewer_modules {
            let status = self.viewer_module_status(plugin, module);
            let surfaces: Vec<&str> = module
                .surfaces
                .iter()
                .copied()
                .map(surface_badge_label)
                .collect();
            let raw_name = if module.label.is_empty() {
                module.id.as_str()
            } else {
                module.label.as_str()
            };
            let name = flatten_untrusted_line(raw_name, LOG_LINE_CHARS);
            let module_id = flatten_untrusted_line(&module.id, LOG_LINE_CHARS);
            let surface_text = if surfaces.is_empty() {
                String::new()
            } else {
                format!(" · [{}]", surfaces.join(", "))
            };
            lines.push(format!(
                "Viewer module: {name} ({module_id}) · {}{surface_text}",
                status.label()
            ));
            let info = if plugin.enabled {
                self.viewer_module_info(&plugin.id, &module.id)
            } else {
                None
            };
            let fault =
                info.and_then(|entry| entry.fault_detail.as_deref())
                    .or(if plugin.enabled {
                        module.error.as_deref()
                    } else {
                        None
                    });
            if status == ViewerModuleRuntimeStatus::Quarantined || fault.is_some() {
                if let Some(detail) = fault {
                    let clean_detail = flatten_untrusted_line(detail, LOG_LINE_CHARS);
                    if !clean_detail.is_empty() {
                        lines.push(format!("  Fault: {clean_detail}"));
                    }
                }
                if let Some(entry) = info {
                    let from = entry
                        .recent_logs
                        .len()
                        .saturating_sub(QUARANTINE_INLINE_LOG_LINES);
                    for log_line in &entry.recent_logs[from..] {
                        let clean_log = flatten_untrusted_line(log_line, LOG_LINE_CHARS);
                        if !clean_log.is_empty() {
                            lines.push(format!("  Log: {clean_log}"));
                        }
                    }
                }
            }
        }
        lines.join("\n")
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

    /// The page opened: the rows are put in the host's order.
    fn begin_visit(&mut self) {
        self.is_on_show = true;
        self.rows.clear();
        self.list_rows();
        self.problems.clear();
        self.request_list();
    }

    /// The page closed, or gave way to another one.
    fn end_visit(&mut self) {
        self.is_on_show = false;
        self.cancel_question();
    }

    /// Gives each plugin without a row one, after the others.
    fn list_rows(&mut self) {
        for plugin in &self.plugins {
            match self.rows.iter_mut().find(|(id, _)| *id == plugin.id) {
                Some((_, name)) => name.clone_from(&plugin.name),
                None => self.rows.push((plugin.id.clone(), plugin.name.clone())),
            }
        }
        self.page = self.page.min(self.page_count() - 1);
    }

    /// The host's answer to a list request, or to a change, which answers
    /// with the list as it is now.
    pub fn show_list(&mut self, list: PluginsListResponse) {
        self.plugins = list.plugins;
        if !self.is_on_show {
            self.rows.clear();
        }
        self.list_rows();
        self.rollback_available = list.rollback_available;
        self.loaded = true;
        self.error = None;
        let known: Vec<&str> = self
            .plugins
            .iter()
            .map(|plugin| plugin.id.as_str())
            .collect();
        self.drafts.retain(|id, _| known.contains(&id.as_str()));
        self.logs.retain(|id, _| known.contains(&id.as_str()));
        self.problems.retain(|id, _| known.contains(&id.as_str()));
        self.updates.retain(|id, version| {
            let mut plugins = self.plugins.iter();
            plugins.any(|plugin| plugin.id == *id && plugin.version != *version)
        });
        let enabled_ids: Vec<&str> = self
            .plugins
            .iter()
            .filter(|plugin| plugin.enabled)
            .map(|plugin| plugin.id.as_str())
            .collect();
        self.viewer_module_states
            .retain(|(id, _), _| enabled_ids.contains(&id.as_str()));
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
        self.uninstall = None;
        self.rollback = None;
        self.running = None;
        self.previewing = None;
        self.rollback_previewing = false;
        self.refresh_projection = true;
    }

    /// A request failed. Before the first list this makes the screen
    /// unavailable; afterwards the row of the plugin it was for says so, or
    /// else the line above the list.
    pub fn fail(&mut self, message: impl Into<String>) {
        let message = message.into();
        let changing = self.running.take().map(|(id, _)| id);
        let about = self.previewing.take().or(changing);
        self.rollback_previewing = false;
        if let Some(plan) = &mut self.plan {
            plan.previewing = false;
        }
        match about {
            Some(id) if self.loaded => {
                self.problems.insert(id, message);
            }
            _ if self.loaded => self.status = message,
            _ => self.error = Some(message),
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

    fn page_count(&self) -> usize {
        self.rows.len().div_ceil(PLUGIN_ROWS).max(1)
    }

    fn can_step_page(&self, step: Step) -> bool {
        match step {
            Step::Lower => self.page > 0,
            Step::Higher => self.page + 1 < self.page_count(),
        }
    }

    fn step_page(&mut self, step: Step) {
        if self.can_step_page(step) {
            self.page = match step {
                Step::Lower => self.page - 1,
                Step::Higher => self.page + 1,
            };
        }
    }

    /// The id and name of the plugin of row `index` of the page on show.
    fn row(&self, index: usize) -> Option<&(String, String)> {
        self.rows.get(self.page * PLUGIN_ROWS + index)
    }

    /// The plugin of row `index`, unless it is gone.
    fn plugin_at(&self, index: usize) -> Option<&PluginSummary> {
        let (id, _) = self.row(index)?;
        self.plugins.iter().find(|plugin| plugin.id == *id)
    }

    /// Whether row `index` is of the plugin `id`.
    fn is_row_of(&self, index: usize, id: &str) -> bool {
        self.row(index).is_some_and(|(row, _)| row == id)
    }

    fn actionable(&self) -> bool {
        self.connected && self.support == Support::Supported && !self.busy && self.running.is_none()
    }

    /// Whether row `index` is open.
    pub fn is_open(&self, index: usize) -> bool {
        self.row(index)
            .is_some_and(|(id, _)| self.open.contains(id))
    }

    /// Opens or closes row `index`, and with it the form or log in it.
    pub fn toggle_open(&mut self, index: usize) {
        let Some((id, _)) = self.row(index).cloned() else {
            return;
        };
        if !self.open.remove(&id) {
            self.open.insert(id);
        } else if self.detail.as_ref().is_some_and(|(open, _)| *open == id) {
            self.detail = None;
            self.editing_field = None;
        }
    }

    /// Asks the host for `change`.
    fn start(&mut self, plugin_id: String, change: PluginChange, request: PluginsRequest) {
        self.problems.remove(&plugin_id);
        self.status.clear();
        self.running = Some((plugin_id, change));
        self.requests.push_back(request);
    }

    /// How `button` of the page shows, for those that come and go.
    fn offer(&self, button: ViewerUiButton) -> Option<Offer> {
        let can_change = self.actionable()
            && self.confirm.is_none()
            && self.uninstall.is_none()
            && self.previewing.is_none();
        let offered = |index: usize, applies: fn(&PluginSummary) -> bool, is_ready: bool| {
            if self.plugin_at(index).is_some_and(applies) {
                Offer::ready_if(is_ready)
            } else {
                Offer::Hidden
            }
        };
        Some(match button {
            // They stay on the row of a plugin that is gone, or the focus would
            // jump to another plugin's keys.
            ViewerUiButton::PluginSwitch(index) | ViewerUiButton::PluginUninstall(index)
                if self.plugin_at(index).is_none() =>
            {
                Offer::Waiting
            }
            ViewerUiButton::PluginSwitch(index) => offered(index, |_| true, can_change),
            ViewerUiButton::PluginToggleConfig(index) => {
                offered(index, |plugin| plugin.config_panel.is_some(), true)
            }
            ViewerUiButton::PluginToggleLogs(index) => offered(index, |_| true, true),
            ViewerUiButton::PluginRestart(index) => {
                offered(index, |plugin| plugin.enabled, can_change)
            }
            ViewerUiButton::PluginReloadViewerModule(index) => offered(
                index,
                |plugin| plugin.enabled && !plugin.viewer_modules.is_empty(),
                can_change,
            ),
            ViewerUiButton::PluginUninstall(index) => {
                offered(index, can_uninstall, self.flow_idle())
            }
            ViewerUiButton::PluginConfirm(_)
                if (self.uninstall.as_ref()).is_some_and(PendingUninstall::blocked) =>
            {
                Offer::Hidden
            }
            ViewerUiButton::PluginConfirm(_) => Offer::Ready,
            ViewerUiButton::PluginResolve if self.spec.is_empty() => Offer::Off,
            ViewerUiButton::PluginRollback if !self.rollback_available => Offer::Off,
            ViewerUiButton::PluginResolve
            | ViewerUiButton::PluginCheckUpdates
            | ViewerUiButton::PluginRollback => Offer::ready_if(self.flow_idle()),
            ViewerUiButton::PluginSaveConfig => {
                Offer::ready_if(self.actionable() && self.config_edited())
            }
            ViewerUiButton::PluginResetConfig => Offer::ready_if(self.config_edited()),
            _ => return None,
        })
    }

    /// Whether the switch of row `index` is on, or about to be.
    fn is_switched_on(&self, index: usize) -> bool {
        match &self.running {
            Some((id, PluginChange::Enable)) if self.is_row_of(index, id) => true,
            Some((id, PluginChange::Disable)) if self.is_row_of(index, id) => false,
            _ => self.plugin_at(index).is_some_and(|plugin| plugin.enabled),
        }
    }

    /// The state word of row `index`: what is being done to its plugin, or
    /// else its status.
    fn row_state(&self, index: usize) -> (&'static str, MenuInk) {
        let Some(plugin) = self.plugin_at(index) else {
            return ("Removed", MenuInk::MUTED);
        };
        if let Some((_, change)) = self.running.as_ref().filter(|(id, _)| *id == plugin.id) {
            return (change.label(), MenuInk::SECONDARY);
        }
        if self.previewing.as_ref() == Some(&plugin.id) {
            return ("Checking", MenuInk::SECONDARY);
        }
        let is_compiling = plugin.viewer_modules.iter().any(|module| {
            self.viewer_module_status(plugin, module) == ViewerModuleRuntimeStatus::Compiling
        });
        if is_compiling && plugin.status == PluginStatus::Running && !plugin.not_responding {
            return ("Compiling", MenuInk::SECONDARY);
        }
        (status_label(plugin), status_ink(plugin))
    }

    /// What about `plugin` needs the user: the last thing asked of it failed,
    /// it or one of its viewer modules is in trouble, or it has an update.
    fn row_note(&self, plugin: &PluginSummary) -> Option<(String, MenuInk)> {
        let error =
            |text: &str| Some((flatten_untrusted_line(text, MESSAGE_CHARS), MenuInk::Error));
        if let Some(problem) = self.problems.get(&plugin.id) {
            return error(problem);
        }
        let is_failing = status_ink(plugin) == MenuInk::Error;
        if let Some(message) = plugin.status_message.as_deref().filter(|_| is_failing) {
            // Without the state word the host puts before a missed check.
            let word = format!("{}: ", status_label(plugin));
            let said = message.strip_prefix(&word).map(capitalized);
            return error(said.as_deref().unwrap_or(message));
        }
        let stopped = plugin.viewer_modules.iter().find(|module| {
            self.viewer_module_status(plugin, module) == ViewerModuleRuntimeStatus::Quarantined
        });
        if let Some(module) = stopped {
            let fault = self
                .viewer_module_info(&plugin.id, &module.id)
                .and_then(|info| info.fault_detail.as_deref())
                .or(module.error.as_deref())
                .unwrap_or("no reason given");
            return error(&format!("Viewer module quarantined: {fault}"));
        }
        let version = self.updates.get(&plugin.id)?;
        Some((format!("Update {version} available"), MenuInk::Info))
    }

    /// What an open row says of how its plugin is doing.
    fn row_message(&self, plugin: &PluginSummary) -> String {
        let note = self.row_note(plugin).map(|(note, _)| note);
        let is_failing = status_ink(plugin) == MenuInk::Error;
        let is_noted = is_failing && !self.problems.contains_key(&plugin.id);
        let message = plugin
            .status_message
            .as_deref()
            .filter(|_| !is_noted)
            .map(|message| flatten_untrusted_line(message, MESSAGE_CHARS))
            .filter(|message| !message.is_empty());
        let lines: Vec<String> = note.into_iter().chain(message).collect();
        lines.join("\n")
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
        let summary = match self.plugins.len() {
            0 => "No plugins found.".to_owned(),
            count => format!("{count} plugins"),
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
        if !self.actionable()
            || self.confirm.is_some()
            || self.uninstall.is_some()
            || self.previewing.is_some()
        {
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
        self.problems.remove(&plugin_id);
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
        let viewer_permissions: Vec<String> = plugin
            .permissions
            .iter()
            .filter(|perm| perm.starts_with("viewer:"))
            .cloned()
            .collect();
        let needs_viewer_approval = enable && !viewer_permissions.is_empty();
        if dependents.is_empty() && arrangement_loss.is_none() && !needs_viewer_approval {
            self.start_toggle(plugin_id.to_owned(), enable, false);
            return;
        }
        self.confirm = Some(PendingToggle {
            plugin_id: plugin_id.to_owned(),
            name: plugin.name.clone(),
            enable,
            dependents,
            arrangement_loss,
            runtime: Some(plugin.runtime),
            os_trusted: plugin.os_trusted,
            viewer_permissions,
        });
    }

    fn start_toggle(&mut self, plugin_id: String, enable: bool, cascade: bool) {
        let id = plugin_id.clone();
        if enable {
            let request = PluginsRequest::Enable { plugin_id };
            self.start(id, PluginChange::Enable, request);
        } else {
            let request = PluginsRequest::Disable { plugin_id, cascade };
            self.start(id, PluginChange::Disable, request);
        }
    }

    /// Confirm: the switch or uninstall goes ahead, taking the plugins a
    /// switch reaches along.
    pub fn confirm_pending(&mut self) {
        if let Some(pending) = self.uninstall.take_if(|pending| !pending.blocked()) {
            let plugin_id = pending.plugin_id;
            self.start(
                plugin_id.clone(),
                PluginChange::Uninstall,
                PluginsRequest::Uninstall { plugin_id },
            );
            return;
        }
        if let Some(pending) = self.confirm.take() {
            self.start_toggle(pending.plugin_id, pending.enable, true);
        }
    }

    pub fn cancel_pending(&mut self) {
        self.confirm = None;
        self.uninstall = None;
    }

    pub fn spec(&self) -> &str {
        &self.spec
    }

    pub(crate) fn editing_field_index(&self) -> Option<usize> {
        self.editing_field
    }

    /// The install bar's box was edited.
    pub fn set_spec(&mut self, spec: String) {
        self.spec = spec.trim().to_owned();
    }

    fn flow_idle(&self) -> bool {
        self.actionable()
            && self.confirm.is_none()
            && self.uninstall.is_none()
            && self.previewing.is_none()
            && self.plan.is_none()
            && self.install.is_none()
            && self.rollback.is_none()
            && !self.rollback_previewing
    }

    /// The Resolve key: asks the host what installing the typed plugin needs.
    pub fn begin_resolve(&mut self) {
        if !self.flow_idle() || self.spec.is_empty() {
            return;
        }
        self.status = format!("Resolving {}...", self.spec);
        self.requests.push_back(PluginsRequest::Resolve {
            spec: self.spec.clone(),
            update_all: false,
        });
    }

    /// The Check updates key: resolves every installed plugin's newest release.
    pub fn begin_check_updates(&mut self) {
        if !self.flow_idle() {
            return;
        }
        self.status = "Checking for updates...".to_owned();
        self.requests.push_back(PluginsRequest::Resolve {
            spec: String::new(),
            update_all: true,
        });
    }

    /// The host's plan arrived. Updates are first checked against saved
    /// arrangements; nothing installs before the user approves.
    pub fn show_plan(&mut self, response: PluginResolveResponse) {
        self.status = String::new();
        if response.nodes.is_empty() && response.preflight_errors.is_empty() {
            self.plan = None;
            self.updates.clear();
            self.status = "Everything is up to date.".to_owned();
            return;
        }
        let newer = response
            .nodes
            .iter()
            .filter(|node| node.is_update && node.previous_version.as_ref() != Some(&node.version));
        self.updates
            .extend(newer.map(|node| (node.id.clone(), node.version.clone())));
        let updated: Vec<String> = response
            .nodes
            .iter()
            .filter(|node| node.is_update)
            .map(|node| node.id.clone())
            .collect();
        let previewing = !updated.is_empty()
            && response.preflight_errors.is_empty()
            && !response.plan_id.is_empty();
        if previewing {
            self.requests.push_back(PluginsRequest::PreviewPlan {
                plan_id: response.plan_id.clone(),
                plugin_ids: updated,
            });
        }
        self.plan = Some(PlanReview {
            response,
            arrangement_loss: None,
            previewing,
            page: 0,
        });
    }

    /// What the plan does to saved arrangements, worded by the viewer.
    pub fn resolve_plan_preview(&mut self, plan_id: &str, arrangement_loss: Option<String>) {
        if let Some(plan) = self
            .plan
            .as_mut()
            .filter(|plan| plan.response.plan_id == plan_id)
        {
            plan.arrangement_loss = arrangement_loss;
            plan.previewing = false;
        }
    }

    pub fn plan(&self) -> Option<&PlanReview> {
        self.plan.as_ref()
    }

    /// Approve & Install: spends the plan and starts the streamed install.
    pub fn approve_plan(&mut self) {
        if !self.actionable() || self.install.is_some() {
            return;
        }
        let Some(plan) = self.plan.take_if(|plan| plan.approvable()) else {
            return;
        };
        self.install = Some(InstallProgress::default());
        self.requests.push_back(PluginsRequest::Install {
            plan_id: plan.response.plan_id,
        });
    }

    /// Shows another page of the plan's nodes.
    pub fn step_plan_page(&mut self, step: Step) {
        if let Some(plan) = &mut self.plan {
            plan.step_page(step);
        }
    }

    pub fn cancel_plan(&mut self) {
        self.plan = None;
    }

    /// Escape answers the open question with its Cancel key. False when the
    /// page asks nothing.
    pub fn cancel_question(&mut self) -> bool {
        let is_asking = self.confirm.is_some()
            || self.uninstall.is_some()
            || self.rollback.is_some()
            || self.plan.is_some();
        self.cancel_pending();
        self.cancel_rollback();
        self.cancel_plan();
        is_asking
    }

    pub fn install(&self) -> Option<&InstallProgress> {
        self.install.as_ref()
    }

    /// One event of the streamed install.
    pub fn install_event(&mut self, event: PluginInstallEvent) {
        let Some(progress) = self.install.as_mut() else {
            return;
        };
        match event {
            PluginInstallEvent::Progress { plugin_id, message } => progress.push(match plugin_id {
                Some(id) => format!("{id}: {message}"),
                None => message,
            }),
            PluginInstallEvent::Log { plugin_id, line } => {
                progress.push(format!("[{plugin_id}] {line}"));
            }
            PluginInstallEvent::Done { plugins } => {
                progress.outcome = Some(Ok("Done.".to_owned()));
                let list = PluginsListResponse {
                    plugins,
                    rollback_available: true,
                };
                self.changed(list, "Plugins installed.");
                self.request_list();
            }
            PluginInstallEvent::Error { message } => {
                progress.outcome = Some(Err(message));
                self.status = "The install failed; nothing was changed.".to_owned();
            }
            PluginInstallEvent::Heartbeat | PluginInstallEvent::Unknown => {}
        }
    }

    /// The stream broke before the host said how the install ended.
    pub fn install_interrupted(&mut self, message: impl Into<String>) {
        if let Some(progress) = self
            .install
            .as_mut()
            .filter(|progress| !progress.finished())
        {
            progress.outcome = Some(Err(message.into()));
            self.status = "The install was interrupted; check the plugin list.".to_owned();
            self.request_list();
        }
    }

    /// Dismisses the finished install's report.
    pub fn dismiss_install(&mut self) {
        if self.install.as_ref().is_some_and(InstallProgress::finished) {
            self.install = None;
        }
    }

    /// The Uninstall key of row `index`: asks the host what depends on the
    /// plugin before anything is offered.
    pub fn begin_uninstall(&mut self, index: usize) {
        if !self.flow_idle() {
            return;
        }
        let Some(plugin) = self.plugin_at(index).filter(|plugin| can_uninstall(plugin)) else {
            return;
        };
        let plugin_id = plugin.id.clone();
        self.previewing = Some(plugin_id.clone());
        self.problems.remove(&plugin_id);
        self.status = String::new();
        self.requests.push_back(PluginsRequest::Preview {
            plugin_id,
            op: PluginPreviewOp::Uninstall,
        });
    }

    /// The host's uninstall preview arrived. Dependents block it outright;
    /// otherwise the row asks for confirmation.
    pub fn resolve_uninstall(
        &mut self,
        plugin_id: &str,
        blocked_by: Vec<String>,
        arrangement_loss: Option<String>,
    ) {
        if self.previewing.as_deref() != Some(plugin_id) {
            return;
        }
        self.previewing = None;
        let Some(plugin) = self.plugins.iter().find(|plugin| plugin.id == plugin_id) else {
            return;
        };
        self.uninstall = Some(PendingUninstall {
            plugin_id: plugin_id.to_owned(),
            name: plugin.name.clone(),
            blocked_by,
            arrangement_loss,
            bundled_override: plugin.bundled_override,
        });
    }

    pub fn pending_uninstall(&self) -> Option<&PendingUninstall> {
        self.uninstall.as_ref()
    }

    pub fn rollback_available(&self) -> bool {
        self.rollback_available
    }

    /// The Rollback key: asks what the earlier plugin set would change.
    pub fn begin_rollback(&mut self) {
        if !self.flow_idle() || !self.rollback_available {
            return;
        }
        self.rollback_previewing = true;
        self.status = String::new();
        self.requests.push_back(PluginsRequest::PreviewRollback);
    }

    pub fn resolve_rollback_preview(&mut self, arrangement_loss: Option<String>) {
        if self.rollback_previewing {
            self.rollback_previewing = false;
            self.rollback = Some(PendingRollback { arrangement_loss });
        }
    }

    pub fn pending_rollback(&self) -> Option<&PendingRollback> {
        self.rollback.as_ref()
    }

    pub fn confirm_rollback(&mut self) {
        if self.actionable() && self.rollback.take().is_some() {
            self.requests.push_back(PluginsRequest::Rollback);
        }
    }

    pub fn cancel_rollback(&mut self) {
        self.rollback = None;
    }

    pub fn restart(&mut self, index: usize) {
        if !self.actionable() {
            return;
        }
        if let Some(plugin) = self.plugin_at(index).filter(|plugin| plugin.enabled) {
            let plugin_id = plugin.id.clone();
            self.start(
                plugin_id.clone(),
                PluginChange::Restart,
                PluginsRequest::Restart { plugin_id },
            );
        }
    }

    /// Opens or closes the form or log of `kind` in row `index`, which opens
    /// for it.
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
        self.open.insert(id.clone());
        self.detail = Some((id, kind));
    }

    /// Whether row `index` shows its form or log of `kind`.
    fn shows_detail(&self, index: usize, kind: PluginDetail) -> bool {
        (self.detail.as_ref()).is_some_and(|(id, open)| *open == kind && self.is_row_of(index, id))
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

    /// A press on choice key `key` of field `field_index` of the open form.
    pub fn press_field_choice(&mut self, field_index: usize, key: usize) {
        let Some((plugin, fields)) = self.open_config() else {
            return;
        };
        let Some(field) = fields.get(field_index).filter(|field| !field.disabled) else {
            return;
        };
        let plugin_id = plugin.id.clone();
        if let Some(next) = choice_press(field, &self.effective(&plugin_id, field), key) {
            let field = field.clone();
            self.set_draft(&plugin_id, &field, next);
        }
    }

    /// Sets choice field `field_index` of the open form to the option valued
    /// `value`.
    pub fn pick_field_value(&mut self, field_index: usize, value: String) {
        let Some((plugin, fields)) = self.open_config() else {
            return;
        };
        let Some(field) = fields.get(field_index).filter(|field| !field.disabled) else {
            return;
        };
        let FieldKind::Choice(options) = &field.kind else {
            return;
        };
        if options.iter().any(|option| option.value == value) {
            let (plugin_id, field) = (plugin.id.clone(), field.clone());
            self.set_draft(&plugin_id, &field, ControlValue::Text(value));
        }
    }

    /// The name, options and value of choice field `field_index` of the
    /// open form, for its combobox.
    pub fn field_choices(&self, field_index: usize) -> Option<ComboChoices> {
        let (plugin, fields) = self.open_config()?;
        let field = fields.get(field_index).filter(|field| !field.disabled)?;
        let FieldKind::Choice(options) = &field.kind else {
            return None;
        };
        Some(ComboChoices {
            identity: format!("plugin:{}:{}", plugin.id, field.id),
            title: field.label.clone(),
            options: options.clone(),
            selected: self.effective(&plugin.id, field).as_text(),
            disabled: Vec::new(),
        })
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
        self.start(
            plugin_id.clone(),
            PluginChange::Configure,
            PluginsRequest::Configure { plugin_id, values },
        );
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

/// Flattens untrusted fault messages and sandbox logs into a single safe line
/// by stripping Unicode BiDi overrides/isolates, collapsing `\n`/`\r`/control
/// characters into single spaces, and clamping length.
fn flatten_untrusted_line(text: &str, max_chars: usize) -> String {
    let mut out = String::with_capacity(text.len().min(max_chars));
    let mut prev_space = true;
    for ch in text.chars() {
        if matches!(
            ch,
            '\u{202A}'..='\u{202E}'
                | '\u{2066}'..='\u{2069}'
                | '\u{200E}'
                | '\u{200F}'
                | '\u{061C}'
        ) {
            continue;
        }
        if ch.is_control() || ch.is_whitespace() {
            if !prev_space {
                out.push(' ');
                prev_space = true;
            }
        } else {
            out.push(ch);
            prev_space = false;
        }
    }
    truncated(out.trim_end(), max_chars)
}

fn runtime_label(runtime: PluginRuntimeKind) -> &'static str {
    match runtime {
        PluginRuntimeKind::Rust => "rust",
        PluginRuntimeKind::Python => "python",
        PluginRuntimeKind::Go => "go",
        PluginRuntimeKind::Luau => "luau",
        PluginRuntimeKind::Wasm => "wasm",
        PluginRuntimeKind::Unknown => "unknown runtime",
    }
}

fn role_label(role: PluginRole) -> &'static str {
    match role {
        PluginRole::Source => "source",
        PluginRole::Enricher => "enricher",
        PluginRole::Layout => "layout",
        PluginRole::Action => "action",
        PluginRole::Viewer => "viewer",
        PluginRole::Reactive => "reactive",
        PluginRole::Unknown => "other",
    }
}

fn status_label(plugin: &PluginSummary) -> &'static str {
    if plugin.not_responding {
        return "Not responding";
    }
    match plugin.status {
        PluginStatus::Running => "Running",
        PluginStatus::Disabled => "Disabled",
        PluginStatus::Starting => "Starting",
        PluginStatus::Building => "Building",
        PluginStatus::Crashed => "Crashed",
        PluginStatus::Error => "Error",
        PluginStatus::Unknown => "Unknown",
    }
}

fn status_ink(plugin: &PluginSummary) -> MenuInk {
    if plugin.not_responding {
        return MenuInk::Error;
    }
    match plugin.status {
        PluginStatus::Running => MenuInk::Readout,
        PluginStatus::Disabled | PluginStatus::Unknown => MenuInk::MUTED,
        PluginStatus::Starting | PluginStatus::Building => MenuInk::SECONDARY,
        PluginStatus::Crashed | PluginStatus::Error => MenuInk::Error,
    }
}

/// Where the plugin comes from, as its id says.
fn origin_label(plugin: &PluginSummary) -> Option<&'static str> {
    if plugin.bundled_override {
        Some("built-in · updated")
    } else if plugin.builtin || plugin.id.starts_with("builtin:") {
        Some("built-in")
    } else if plugin.id.starts_with("path:") {
        Some("local path")
    } else {
        None
    }
}

/// The runtime, roles, viewer surfaces, and origin of a plugin as one line of
/// badges.
pub fn badges(plugin: &PluginSummary) -> String {
    let runtime = if plugin.runtime == PluginRuntimeKind::Wasm && !plugin.os_trusted {
        "wasm (sandboxed)".to_owned()
    } else {
        runtime_label(plugin.runtime).to_owned()
    };
    let mut parts = vec![runtime];
    parts.extend(plugin.roles.iter().map(|role| role_label(*role).to_owned()));
    let mut surfaces = Vec::new();
    for module in &plugin.viewer_modules {
        for &surface in &module.surfaces {
            let label = surface_badge_label(surface);
            if !surfaces.contains(&label) {
                surfaces.push(label);
            }
        }
    }
    parts.extend(surfaces.into_iter().map(str::to_owned));
    parts.extend(origin_label(plugin).map(str::to_owned));
    parts.join(" · ")
}

/// A plugin's id and alias, its whole version, and its badges.
fn facts_line(plugin: &PluginSummary) -> String {
    let id = if plugin.alias.is_empty() || plugin.alias == plugin.id {
        plugin.id.clone()
    } else {
        format!("{} ({})", plugin.id, plugin.alias)
    };
    format!("{id} · version {} · {}", plugin.version, badges(plugin))
}

pub(crate) fn spawn_plugins_page(pages: &mut ChildSpawnerCommands) {
    spawn_page(pages, PauseScreen::Plugins, |screen| {
        spawn_menu_body(screen, MenuScrollBody::Page(PauseScreen::Plugins), |body| {
            spawn_menu_text(body, ViewerUiText::PluginsStatus, MenuInk::SECONDARY);
            spawn_install_bar(body);
            spawn_plan_panel(body);
            spawn_install_progress(body);
            body.spawn(Node {
                flex_direction: FlexDirection::Column,
                row_gap: Val::Px(4.0),
                ..default()
            })
            .with_children(|rows| {
                for row_index in 0..PLUGIN_ROWS {
                    spawn_plugin_row(rows, row_index);
                }
            });
            body.spawn((
                Node {
                    align_items: AlignItems::Center,
                    column_gap: Val::Px(8.0),
                    ..default()
                },
                ViewerUiPanel::PluginsPager,
            ))
            .with_children(|pager| {
                spawn_small_key_content(
                    pager,
                    ViewerUiButton::PluginsPage(Step::Lower),
                    chevron(Step::Lower),
                );
                spawn_menu_text(pager, ViewerUiText::PluginsPageLabel, MenuInk::SECONDARY);
                spawn_small_key_content(
                    pager,
                    ViewerUiButton::PluginsPage(Step::Higher),
                    chevron(Step::Higher),
                );
            });
        });
        spawn_key_row(
            screen,
            &[(ViewerUiButton::PluginsRefresh, "Refresh")],
            KeyRow::Raised,
        );
    });
}

/// One plugin on one line: its name, what needs the user, its version, its
/// state and its switch. A press on the line opens the rest under it. A
/// question about the plugin shows under it whether it is open or not.
fn spawn_plugin_row(parent: &mut ChildSpawnerCommands, row_index: usize) {
    parent
        .spawn((
            Node {
                display: Display::None,
                width: Val::Percent(100.0),
                min_height: Val::Px(WELL_ROW_HEIGHT),
                flex_direction: FlexDirection::Column,
                padding: UiRect::new(Val::Px(4.0), Val::Px(10.0), Val::Px(3.0), Val::Px(3.0)),
                ..default()
            },
            Chassis::well(),
            ViewerUiPanel::PluginRow(row_index),
        ))
        .with_children(|card| {
            card.spawn(Node {
                width: Val::Percent(100.0),
                align_items: AlignItems::Center,
                column_gap: Val::Px(8.0),
                ..default()
            })
            .with_children(|line| {
                spawn_plugin_header(line, row_index);
                line.spawn((
                    switch(SwitchSize::Page, HudToggle::default()),
                    ViewerUiButton::PluginSwitch(row_index),
                ));
            });
            spawn_plugin_body(card, row_index);
            spawn_plugin_question(card, row_index);
        });
}

/// The part of a row's line that opens and closes the row.
fn spawn_plugin_header(line: &mut ChildSpawnerCommands, row_index: usize) {
    // Each text has its own room, so the columns of all rows line up.
    let cell = |kind, role, ink, room: Node| {
        (
            Text::default(),
            MenuText::new(role, ink),
            TextLayout::new_with_no_wrap(),
            FitText::to_node(role),
            room,
            kind,
        )
    };
    let shared = |share| Node {
        flex_grow: share,
        flex_basis: Val::Px(0.0),
        min_width: Val::Px(0.0),
        ..default()
    };
    // In a very narrow window the version gives way first.
    let column = |width, shrink| Node {
        width: Val::Px(width),
        min_width: Val::Px(0.0),
        flex_shrink: shrink,
        ..default()
    };
    let node = Node {
        flex_grow: 1.0,
        flex_basis: Val::Px(0.0),
        justify_content: JustifyContent::FlexStart,
        column_gap: Val::Px(8.0),
        padding: UiRect::horizontal(Val::Px(8.0)),
        ..KeySize::Drawer.node()
    };
    let marker = (ViewerUiButton::PluginOpen(row_index), TipWhenCut);
    spawn_key_with(line, HudKey::flat(), node, marker, |header| {
        spawn_expand_arrow(header, ExpandArrowTarget::PluginRow(row_index));
        header.spawn(cell(
            ViewerUiText::PluginRowTitle(row_index),
            TextRole::Body,
            MenuInk::PRIMARY,
            Node {
                min_width: Val::Px(NAME_MIN_WIDTH),
                ..shared(1.0)
            },
        ));
        header.spawn((
            cell(
                ViewerUiText::PluginRowNote(row_index),
                TextRole::Body,
                MenuInk::Error,
                shared(1.2),
            ),
            ViewerUiPanel::PluginRowPart(row_index, PluginRowPart::Note),
        ));
        header.spawn(cell(
            ViewerUiText::PluginRowVersion(row_index),
            TextRole::Mono,
            MenuInk::MUTED,
            column(72.0, 20.0),
        ));
        header.spawn(cell(
            ViewerUiText::PluginRowStatus(row_index),
            TextRole::Body,
            MenuInk::MUTED,
            column(104.0, 1.0),
        ));
    });
}

/// What a row opens to: what the plugin is and how it is doing, its keys, and
/// the form or log one of them opens.
fn spawn_plugin_body(card: &mut ChildSpawnerCommands, row_index: usize) {
    let part = |part| ViewerUiPanel::PluginRowPart(row_index, part);
    card.spawn((
        Node {
            display: Display::None,
            width: Val::Percent(100.0),
            flex_direction: FlexDirection::Column,
            row_gap: Val::Px(6.0),
            // Under the name.
            padding: UiRect::new(Val::Px(28.0), Val::Px(0.0), Val::Px(4.0), Val::Px(6.0)),
            ..default()
        },
        part(PluginRowPart::Body),
    ))
    .with_children(|body| {
        body.spawn((
            wrapping_text(
                ViewerUiText::PluginRowAbout(row_index),
                MenuText::body(MenuInk::SECONDARY),
            ),
            part(PluginRowPart::About),
        ));
        body.spawn((
            wrapping_text(
                ViewerUiText::PluginRowMessage(row_index),
                MenuText::body(MenuInk::SECONDARY),
            ),
            part(PluginRowPart::Message),
        ));
        body.spawn(wrapping_text(
            ViewerUiText::PluginRowFacts(row_index),
            MenuText::new(TextRole::Mono, MenuInk::MUTED),
        ));
        body.spawn((
            Node {
                display: Display::None,
                width: Val::Percent(100.0),
                flex_direction: FlexDirection::Column,
                padding: UiRect::all(Val::Px(6.0)),
                ..default()
            },
            Chassis::tray(),
            part(PluginRowPart::ViewerModules),
        ))
        .with_child(wrapping_text(
            ViewerUiText::PluginRowViewerModules(row_index),
            MenuText::new(TextRole::Mono, MenuInk::SECONDARY),
        ));
        body.spawn(Node {
            width: Val::Percent(100.0),
            column_gap: Val::Px(24.0),
            ..default()
        })
        .with_children(|line| {
            line.spawn(Node {
                flex_grow: 1.0,
                flex_basis: Val::Px(0.0),
                min_width: Val::Px(0.0),
                flex_wrap: FlexWrap::Wrap,
                column_gap: Val::Px(6.0),
                row_gap: Val::Px(6.0),
                ..default()
            })
            .with_children(|keys| {
                // Those that come and go with the plugin's state are last, so
                // the others stay where they are.
                for (button, label) in [
                    (ViewerUiButton::PluginToggleConfig(row_index), "Settings"),
                    (ViewerUiButton::PluginToggleLogs(row_index), "Logs"),
                    (ViewerUiButton::PluginRestart(row_index), "Restart"),
                    (
                        ViewerUiButton::PluginReloadViewerModule(row_index),
                        "Reload module",
                    ),
                ] {
                    spawn_plugin_key(keys, button, label);
                }
            });
            // At the far end, where none of the others ever is.
            spawn_plugin_key(
                line,
                ViewerUiButton::PluginUninstall(row_index),
                "Uninstall",
            );
        });
        body.spawn((
            Node {
                width: Val::Percent(100.0),
                flex_direction: FlexDirection::Column,
                ..default()
            },
            PluginDetailSlot(row_index),
        ))
        .with_children(|slot| {
            // One for the page: it moves to the row it is opened for.
            if row_index == 0 {
                spawn_plugin_detail(slot);
            }
        });
    });
}

/// What a switch or an uninstall asks before it goes ahead.
fn spawn_plugin_question(card: &mut ChildSpawnerCommands, row_index: usize) {
    card.spawn((
        Node {
            display: Display::None,
            width: Val::Percent(100.0),
            flex_direction: FlexDirection::Column,
            row_gap: Val::Px(6.0),
            padding: UiRect::new(Val::Px(28.0), Val::Px(0.0), Val::Px(4.0), Val::Px(6.0)),
            ..default()
        },
        ViewerUiPanel::PluginConfirm(row_index),
        FocusRegion::dialog(),
    ))
    .with_children(|confirm| {
        confirm.spawn(wrapping_text(
            ViewerUiText::PluginConfirmText(row_index),
            MenuText::body(MenuInk::Highlight),
        ));
        confirm
            .spawn(Node {
                column_gap: Val::Px(6.0),
                ..default()
            })
            .with_children(|keys| {
                spawn_plugin_key(keys, ViewerUiButton::PluginConfirm(row_index), "Confirm");
                spawn_plugin_key(
                    keys,
                    (ViewerUiButton::PluginCancel(row_index), SafeAnswer),
                    "Cancel",
                );
            });
    });
}

/// The specifier box and the Resolve, Check updates and Rollback keys, with
/// the rollback confirmation under them.
fn spawn_install_bar(body: &mut ChildSpawnerCommands) {
    body.spawn((
        Node {
            display: Display::None,
            width: Val::Percent(100.0),
            flex_direction: FlexDirection::Column,
            row_gap: Val::Px(8.0),
            padding: UiRect::all(Val::Px(10.0)),
            ..default()
        },
        Chassis::tray(),
        ViewerUiPanel::PluginInstallBar,
    ))
    .with_children(|bar| {
        bar.spawn(Node {
            width: Val::Percent(100.0),
            flex_wrap: FlexWrap::Wrap,
            align_items: AlignItems::Center,
            column_gap: Val::Px(6.0),
            row_gap: Val::Px(6.0),
            ..default()
        })
        .with_children(|line| {
            line.spawn(Node {
                flex_grow: 1.0,
                flex_basis: Val::Px(SPEC_WIDTH),
                min_width: Val::Px(0.0),
                ..default()
            })
            .with_children(|room| {
                spawn_text_field(
                    room,
                    TextField::new(
                        TextFieldBinding::Entry(TextEntryTarget::PluginSpec),
                        "owner/repo, owner/repo//dir@1.2.0 or path:/dir",
                    )
                    .mono()
                    .in_row(FieldWidth::Full),
                    (
                        ViewerUiButton::PluginSpecEdit,
                        TextEntryBox(TextEntryTarget::PluginSpec),
                    ),
                    ViewerUiText::PluginSpecValue,
                );
            });
            line.spawn(Node {
                flex_wrap: FlexWrap::Wrap,
                column_gap: Val::Px(6.0),
                row_gap: Val::Px(6.0),
                ..default()
            })
            .with_children(|keys| {
                spawn_plugin_key(keys, ViewerUiButton::PluginResolve, "Resolve");
                spawn_plugin_key(keys, ViewerUiButton::PluginCheckUpdates, "Check updates");
                spawn_plugin_key(keys, ViewerUiButton::PluginRollback, "Rollback");
            });
        });
        bar.spawn((
            Node {
                display: Display::None,
                width: Val::Percent(100.0),
                flex_direction: FlexDirection::Column,
                row_gap: Val::Px(6.0),
                ..default()
            },
            ViewerUiPanel::PluginRollbackPrompt,
            FocusRegion::dialog(),
        ))
        .with_children(|prompt| {
            prompt.spawn((
                Text::default(),
                MenuText::body(MenuInk::Highlight),
                ViewerUiText::PluginRollbackText,
            ));
            prompt
                .spawn(Node {
                    column_gap: Val::Px(6.0),
                    ..default()
                })
                .with_children(|keys| {
                    spawn_plugin_key(keys, ViewerUiButton::PluginRollbackConfirm, "Confirm");
                    spawn_plugin_key(
                        keys,
                        (ViewerUiButton::PluginRollbackCancel, SafeAnswer),
                        "Cancel",
                    );
                });
        });
    });
}

/// A text that wraps between words, and inside one too long for its column,
/// such as a host name, so nothing a plan asks for runs off the panel.
fn wrapping_text(kind: ViewerUiText, style: MenuText) -> impl Bundle {
    (
        Text::default(),
        style,
        TextLayout::new_with_linebreak(LineBreak::WordOrCharacter),
        Node {
            min_width: Val::Px(0.0),
            max_width: Val::Percent(100.0),
            ..default()
        },
        kind,
    )
}

/// The approval view: every node of the resolved plan with what it asks for.
fn spawn_plan_panel(body: &mut ChildSpawnerCommands) {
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
        ViewerUiPanel::PluginPlan,
        FocusRegion::dialog(),
    ))
    .with_children(|plan| {
        plan.spawn(wrapping_text(
            ViewerUiText::PluginPlanSummary,
            MenuText::body(MenuInk::PRIMARY),
        ));
        for node_index in 0..PLAN_ROWS {
            plan.spawn((
                Node {
                    display: Display::None,
                    width: Val::Percent(100.0),
                    min_width: Val::Px(0.0),
                    flex_direction: FlexDirection::Column,
                    row_gap: Val::Px(2.0),
                    padding: UiRect::all(Val::Px(8.0)),
                    ..default()
                },
                Chassis::well(),
                ViewerUiPanel::PluginPlanNode(node_index),
            ))
            .with_children(|node| {
                node.spawn(wrapping_text(
                    ViewerUiText::PluginPlanNodeTitle(node_index),
                    MenuText::body(MenuInk::PRIMARY),
                ));
                // Nothing here is clipped: a long line wraps, so a node's
                // permissions are all there to read.
                for (kind, ink) in [
                    (
                        ViewerUiText::PluginPlanNodeMeta(node_index),
                        MenuInk::SECONDARY,
                    ),
                    (
                        ViewerUiText::PluginPlanNodePermissions(node_index),
                        MenuInk::MUTED,
                    ),
                    (
                        ViewerUiText::PluginPlanNodeAdded(node_index),
                        MenuInk::Highlight,
                    ),
                ] {
                    node.spawn(wrapping_text(kind, MenuText::new(TextRole::Mono, ink)));
                }
            });
        }
        plan.spawn((
            Node {
                column_gap: Val::Px(6.0),
                align_items: AlignItems::Center,
                ..default()
            },
            ViewerUiPanel::PluginPlanPager,
        ))
        .with_children(|pager| {
            spawn_plugin_key(
                pager,
                ViewerUiButton::PluginPlanPage(Step::Lower),
                "Previous",
            );
            spawn_plugin_key(pager, ViewerUiButton::PluginPlanPage(Step::Higher), "Next");
            pager.spawn(wrapping_text(
                ViewerUiText::PluginPlanMore,
                MenuText::body(MenuInk::MUTED),
            ));
        });
        for (kind, ink) in [
            (ViewerUiText::PluginPlanDisclosure, MenuInk::Highlight),
            (ViewerUiText::PluginPlanPreflight, MenuInk::Error),
            (ViewerUiText::PluginPlanLoss, MenuInk::Highlight),
        ] {
            plan.spawn(wrapping_text(kind, MenuText::body(ink)));
        }
        plan.spawn(Node {
            column_gap: Val::Px(6.0),
            ..default()
        })
        .with_children(|keys| {
            spawn_plugin_key(keys, ViewerUiButton::PluginPlanApprove, "Approve & Install");
            spawn_plugin_key(
                keys,
                (ViewerUiButton::PluginPlanCancel, SafeAnswer),
                "Cancel",
            );
        });
    });
}

/// The live log of a streamed install and, when it ends, how it ended.
fn spawn_install_progress(body: &mut ChildSpawnerCommands) {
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
        ViewerUiPanel::PluginInstallProgress,
    ))
    .with_children(|progress| {
        progress
            .spawn((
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
                ViewerUiText::PluginInstallText,
            ));
        spawn_plugin_key(progress, ViewerUiButton::PluginInstallDismiss, "Dismiss");
    });
}

fn spawn_plugin_key(parent: &mut ChildSpawnerCommands, button: impl Bundle, label: &str) {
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
                        flex_direction: FlexDirection::Column,
                        padding: UiRect::all(Val::Px(8.0)),
                        overflow: Overflow::clip(),
                        ..default()
                    },
                    Chassis::well(),
                ))
                .with_children(|well| {
                    for line in 0..LOG_LINES_SHOWN {
                        well.spawn((
                            Text::default(),
                            MenuText::new(TextRole::Mono, MenuInk::SECONDARY),
                            TextLayout::new_with_no_wrap(),
                            FitText::to_node(TextRole::Mono),
                            Node {
                                width: Val::Percent(100.0),
                                height: Val::Px(LOG_LINE_HEIGHT),
                                ..default()
                            },
                            // For its tip.
                            Interaction::None,
                            TipWhenCut,
                            ViewerUiText::PluginLogLine(line),
                        ));
                    }
                });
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
            // What the label leaves, however wide the value in it is.
            row.spawn(Node {
                flex_grow: 1.0,
                flex_basis: Val::Px(0.0),
                min_width: Val::Px(180.0),
                justify_content: JustifyContent::FlexEnd,
                align_items: AlignItems::Center,
                column_gap: Val::Px(4.0),
                ..default()
            })
            .with_children(|controls| {
                spawn_text_field(
                    controls,
                    TextField::new(TextFieldBinding::PluginField(field_index), "")
                        .mono()
                        .in_row(FieldWidth::Fixed(240.0, 160.0))
                        .hidden_if(true),
                    (
                        ViewerUiButton::PluginFieldEdit(field_index),
                        TextEntryBox(TextEntryTarget::PluginField),
                        ViewerUiPanel::PluginFieldPart(field_index, FieldPart::Well),
                    ),
                    ViewerUiText::PluginFieldValue(field_index),
                );
                controls
                    .spawn((
                        Node {
                            display: Display::None,
                            column_gap: Val::Px(4.0),
                            ..default()
                        },
                        ViewerUiPanel::PluginFieldPart(field_index, FieldPart::Steps),
                    ))
                    .with_children(|steppers| {
                        spawn_step_keys(steppers, |step| {
                            ViewerUiButton::PluginFieldStep(field_index, step)
                        });
                    });
                spawn_choice_parts(
                    controls,
                    &ChoiceKeys {
                        pick: &|key| ViewerUiButton::PluginFieldPick(field_index, key),
                        open: ViewerUiButton::PluginFieldOpen(field_index),
                        part: &|part| ViewerUiPanel::PluginFieldPart(field_index, part),
                        option_text: &|key| ViewerUiText::PluginFieldOption(field_index, key),
                        choice_text: ViewerUiText::PluginFieldChoice(field_index),
                    },
                );
            });
        });
}

/// Opening the page asks for the list, and leaving it cancels an open
/// question, as Escape does; each key queues what it asks.
pub fn handle_plugins_buttons(
    pause_menu: Res<PauseMenuState>,
    mut panel: ResMut<PluginsPanel>,
    mut text_entry: ResMut<TextEntry>,
    mut combo: ResMut<MenuCombobox>,
    mut was_open: Local<bool>,
    interaction_query: ButtonInteractionQuery,
) {
    let open = pause_menu.shows(PauseScreen::Plugins);
    let was_open = std::mem::replace(&mut *was_open, open);
    if open && !was_open {
        panel.begin_visit();
    }
    if was_open && !open {
        panel.end_visit();
    }
    if let Some(typed) = text_entry.take_submitted(TextEntryTarget::PluginField) {
        if let Some(field_index) = panel.editing_field.take() {
            panel.set_text_field(field_index, typed);
        }
    }
    if let Some(typed) = text_entry.take_submitted(TextEntryTarget::PluginSpec) {
        panel.set_spec(typed);
    }
    for (interaction, button) in &interaction_query {
        if *interaction != Interaction::Pressed {
            continue;
        }
        match *button {
            ViewerUiButton::PluginsRefresh => panel.request_list(),
            ViewerUiButton::PluginsPage(step) => panel.step_page(step),
            ViewerUiButton::PluginOpen(index) => panel.toggle_open(index),
            ViewerUiButton::PluginSwitch(index) => {
                let enable = !panel.is_switched_on(index);
                panel.begin_toggle(index, enable);
            }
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
                panel.step_field(field_index, step);
            }
            ViewerUiButton::PluginFieldPick(field_index, key) => {
                panel.press_field_choice(field_index, key);
            }
            ViewerUiButton::PluginFieldOpen(field_index) => {
                if let Some(choices) = panel.field_choices(field_index) {
                    text_entry.cancel();
                    combo.toggle(ComboOwner::PluginField(field_index), choices);
                }
            }
            ViewerUiButton::MenuComboOption(row) => {
                if let Some(ComboOwner::PluginField(field_index)) = combo.owner() {
                    let current = panel.field_choices(field_index);
                    if !combo.still_offered(current.as_ref()) {
                        combo.close();
                    } else if let Some((ComboOwner::PluginField(field_index), value)) =
                        combo.pick(row)
                    {
                        panel.pick_field_value(field_index, value);
                    }
                }
            }
            ViewerUiButton::PluginFieldEdit(field_index) => {
                begin_text_edit(&mut panel, &mut text_entry, field_index);
            }
            ViewerUiButton::PluginSaveConfig => panel.save_config(),
            ViewerUiButton::PluginResetConfig => panel.reset_config(),
            ViewerUiButton::PluginRefreshLogs => panel.refresh_logs(),
            ViewerUiButton::PluginSpecEdit => {
                if text_entry.editing() != Some(TextEntryTarget::PluginSpec) {
                    let current = panel.spec().to_owned();
                    text_entry.begin(TextEntryTarget::PluginSpec, &current);
                }
            }
            ViewerUiButton::PluginResolve => {
                // A press that ends the edit may land before its text does.
                if let Some(typed) = text_entry.take_submitted(TextEntryTarget::PluginSpec) {
                    panel.set_spec(typed);
                }
                panel.begin_resolve();
            }
            ViewerUiButton::PluginCheckUpdates => panel.begin_check_updates(),
            ViewerUiButton::PluginRollback => panel.begin_rollback(),
            ViewerUiButton::PluginRollbackConfirm => panel.confirm_rollback(),
            ViewerUiButton::PluginRollbackCancel => panel.cancel_rollback(),
            ViewerUiButton::PluginPlanApprove => panel.approve_plan(),
            ViewerUiButton::PluginPlanCancel => panel.cancel_plan(),
            ViewerUiButton::PluginPlanPage(step) => panel.step_plan_page(step),
            ViewerUiButton::PluginInstallDismiss => panel.dismiss_install(),
            ViewerUiButton::PluginUninstall(index) => panel.begin_uninstall(index),
            ViewerUiButton::PluginReloadViewerModule(index) => panel.reload_viewer_module(index),
            _ => {}
        }
    }
}

fn begin_text_edit(panel: &mut PluginsPanel, text_entry: &mut TextEntry, field_index: usize) {
    if panel.editing_field == Some(field_index)
        && text_entry.editing() == Some(TextEntryTarget::PluginField)
    {
        return;
    }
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
    if field.submit_on_enter {
        text_entry.begin(TextEntryTarget::PluginField, &current);
    } else {
        text_entry.begin_multiline(TextEntryTarget::PluginField, &current);
    }
}

/// Throttles the open log's refreshes against real time.
pub fn tick_plugins_panel(
    time: Res<Time<Real>>,
    pause_menu: Res<PauseMenuState>,
    mut panel: ResMut<PluginsPanel>,
) {
    let open = pause_menu.shows(PauseScreen::Plugins);
    if matches!(panel.detail, Some((_, PluginDetail::Logs))) {
        panel.tick(time.elapsed_secs_f64(), open);
    }
}

pub fn update_plugins_text(
    panel: Res<PluginsPanel>,
    text_entry: Res<TextEntry>,
    pause_menu: Option<Res<PauseMenuState>>,
    added: Query<(), Added<ViewerUiText>>,
    mut initialized: Local<bool>,
    mut was_open: Local<bool>,
    mut text_query: UiTextQuery,
    mut fields: Query<&mut TextFieldViewport>,
) {
    let open = pause_menu
        .as_deref()
        .is_none_or(|menu| menu.shows(PauseScreen::Plugins));
    if !open {
        *was_open = false;
        return;
    }
    let just_opened = !*was_open;
    let changed = panel.is_changed() || text_entry.is_changed();
    if *initialized && !just_opened && !changed && added.is_empty() {
        return;
    }
    *initialized = true;
    *was_open = true;

    let config = panel.open_config();
    let log = log_text(&panel);
    set_field_hints(&mut fields, |binding| match (binding, &config) {
        (TextFieldBinding::PluginField(index), Some((_, form))) => form.get(*index).map(field_hint),
        _ => None,
    });
    for (mut text, kind) in &mut text_query {
        match *kind {
            ViewerUiText::PluginsStatus => set_text_if_neq(&mut text, panel.status_line()),
            ViewerUiText::PluginsPageLabel => {
                set_text_if_neq(
                    &mut text,
                    format!("{} / {}", panel.page + 1, panel.page_count()),
                );
            }
            ViewerUiText::PluginRowTitle(index) => {
                let name = panel.row(index).map_or("", |(_, name)| name);
                set_text_if_neq(&mut text, name);
            }
            ViewerUiText::PluginRowVersion(index) => {
                let version = panel.plugin_at(index).map_or("", |plugin| &plugin.version);
                set_text_if_neq(&mut text, version);
            }
            ViewerUiText::PluginRowNote(index) => {
                let note = (panel.plugin_at(index)).and_then(|plugin| panel.row_note(plugin));
                set_text_if_neq(&mut text, note.map_or(String::new(), |(note, _)| note));
            }
            ViewerUiText::PluginRowStatus(index) => {
                set_text_if_neq(&mut text, panel.row_state(index).0);
            }
            ViewerUiText::PluginRowAbout(index) => {
                let about = panel.plugin_at(index).map_or("", |it| &it.description);
                set_text_if_neq(&mut text, about);
            }
            ViewerUiText::PluginRowMessage(index) => {
                let plugin = panel.plugin_at(index);
                let message = plugin.map_or(String::new(), |plugin| panel.row_message(plugin));
                set_text_if_neq(&mut text, message);
            }
            ViewerUiText::PluginRowFacts(index) => {
                let facts = panel.plugin_at(index).map(facts_line).unwrap_or_default();
                set_text_if_neq(&mut text, facts);
            }
            ViewerUiText::PluginRowViewerModules(index) => {
                let value = panel
                    .plugin_at(index)
                    .map(|plugin| panel.viewer_modules_summary_text(plugin))
                    .unwrap_or_default();
                set_text_if_neq(&mut text, value);
            }
            ViewerUiText::PluginConfirmText(index) => {
                let here = |id: &str| panel.is_row_of(index, id);
                let value = panel
                    .confirm
                    .as_ref()
                    .filter(|pending| here(&pending.plugin_id))
                    .map(PendingToggle::text)
                    .or_else(|| {
                        panel
                            .uninstall
                            .as_ref()
                            .filter(|pending| here(&pending.plugin_id))
                            .map(PendingUninstall::text)
                    })
                    .unwrap_or_default();
                set_text_if_neq(&mut text, value);
            }
            ViewerUiText::PluginSpecValue => {
                let value =
                    if let Some(before) = text_entry.before_text(TextEntryTarget::PluginSpec) {
                        before.to_owned()
                    } else {
                        panel.spec.clone()
                    };
                set_text_if_neq(&mut text, value);
            }
            ViewerUiText::PluginRollbackText => {
                let value = panel
                    .rollback
                    .as_ref()
                    .map(PendingRollback::text)
                    .unwrap_or_default();
                set_text_if_neq(&mut text, value);
            }
            ViewerUiText::PluginPlanSummary => {
                let value = panel
                    .plan
                    .as_ref()
                    .map(PlanReview::summary)
                    .unwrap_or_default();
                set_text_if_neq(&mut text, value);
            }
            ViewerUiText::PluginPlanDisclosure => {
                let value = panel
                    .plan
                    .as_ref()
                    .map(PlanReview::disclosure)
                    .unwrap_or_default();
                set_text_if_neq(&mut text, value);
            }
            ViewerUiText::PluginPlanPreflight => {
                let value = panel
                    .plan
                    .as_ref()
                    .map(PlanReview::preflight)
                    .unwrap_or_default();
                set_text_if_neq(&mut text, value);
            }
            ViewerUiText::PluginPlanLoss => {
                let value = panel
                    .plan
                    .as_ref()
                    .map(PlanReview::loss)
                    .unwrap_or_default();
                set_text_if_neq(&mut text, value);
            }
            ViewerUiText::PluginPlanMore => {
                let value = panel
                    .plan
                    .as_ref()
                    .map(PlanReview::paging_text)
                    .unwrap_or_default();
                set_text_if_neq(&mut text, value);
            }
            ViewerUiText::PluginPlanNodeTitle(index) => {
                let value = plan_node(&panel, index).map(node_title).unwrap_or_default();
                set_text_if_neq(&mut text, value);
            }
            ViewerUiText::PluginPlanNodeMeta(index) => {
                let value = plan_node(&panel, index).map(node_meta).unwrap_or_default();
                set_text_if_neq(&mut text, value);
            }
            ViewerUiText::PluginPlanNodePermissions(index) => {
                let value = plan_node(&panel, index)
                    .map(node_permissions)
                    .unwrap_or_default();
                set_text_if_neq(&mut text, value);
            }
            ViewerUiText::PluginPlanNodeAdded(index) => {
                let value = plan_node(&panel, index)
                    .map(node_added_permissions)
                    .unwrap_or_default();
                set_text_if_neq(&mut text, value);
            }
            ViewerUiText::PluginInstallText => {
                let value = panel
                    .install
                    .as_ref()
                    .map(InstallProgress::text)
                    .unwrap_or_default();
                set_text_if_neq(&mut text, value);
            }
            ViewerUiText::PluginDetailTitle => {
                let value = match panel.detail {
                    Some((_, PluginDetail::Config)) if panel.config_edited() => {
                        "Settings (unsaved changes)"
                    }
                    Some((_, PluginDetail::Config)) => "Settings",
                    Some((_, PluginDetail::Logs)) => "Log",
                    None => "",
                };
                set_text_if_neq(&mut text, value);
            }
            ViewerUiText::PluginFieldLabel(index) => {
                let value = config
                    .as_ref()
                    .and_then(|(_, fields)| fields.get(index))
                    .map(|field| field.label.as_str())
                    .unwrap_or_default();
                set_text_if_neq(&mut text, value);
            }
            ViewerUiText::PluginFieldValue(index) => {
                let value = match &config {
                    Some((plugin, fields)) => match fields.get(index) {
                        Some(_)
                            if panel.editing_field == Some(index)
                                && text_entry
                                    .before_text(TextEntryTarget::PluginField)
                                    .is_some() =>
                        {
                            text_entry
                                .before_text(TextEntryTarget::PluginField)
                                .unwrap_or_default()
                                .to_owned()
                        }
                        Some(field)
                            if field_form(field) == FieldForm::Choice(ChoiceForm::Unavailable) =>
                        {
                            String::new()
                        }
                        Some(field) if field.kind == FieldKind::Text => {
                            field_text(field, &panel.effective(&plugin.id, field))
                        }
                        Some(field) => truncated(
                            &field_text(field, &panel.effective(&plugin.id, field)),
                            DETAIL_VALUE_CHARS,
                        ),
                        None => String::new(),
                    },
                    None => String::new(),
                };
                set_text_if_neq(&mut text, value);
            }
            ViewerUiText::PluginFieldChoice(index) => {
                let value = match &config {
                    Some((plugin, fields)) => match fields.get(index) {
                        Some(field) => match field_form(field) {
                            FieldForm::Choice(ChoiceForm::Checkbox | ChoiceForm::Fixed) => {
                                choice_option_label(field, 0)
                            }
                            FieldForm::Choice(ChoiceForm::Combobox) => truncated(
                                &field_text(field, &panel.effective(&plugin.id, field)),
                                CHOICE_CHARS,
                            ),
                            _ => String::new(),
                        },
                        None => String::new(),
                    },
                    None => String::new(),
                };
                set_text_if_neq(&mut text, value);
            }
            ViewerUiText::PluginFieldOption(index, key) => {
                let value = config
                    .as_ref()
                    .and_then(|(_, fields)| fields.get(index))
                    .map(|field| truncated(&choice_option_label(field, key), DETAIL_VALUE_CHARS))
                    .unwrap_or_default();
                set_text_if_neq(&mut text, value);
            }
            ViewerUiText::PluginLogLine(index) => {
                set_text_if_neq(&mut text, log.lines().nth(index).unwrap_or_default());
            }
            _ => {}
        }
    }
}

fn plan_node(panel: &PluginsPanel, index: usize) -> Option<&PluginInstallPlanNode> {
    let plan = panel.plan.as_ref()?;
    plan.page_nodes().get(index)
}

/// Colors what each row says of its plugin's state.
fn style_plugin_status(
    panel: Res<PluginsPanel>,
    added: Query<(), Added<ViewerUiText>>,
    mut initialized: Local<bool>,
    mut texts: Query<(&ViewerUiText, &mut MenuText)>,
) {
    if *initialized && !panel.is_changed() && added.is_empty() {
        return;
    }
    *initialized = true;

    for (kind, mut style) in &mut texts {
        let ink = match *kind {
            ViewerUiText::PluginRowStatus(index) => panel.row_state(index).1,
            ViewerUiText::PluginRowNote(index) | ViewerUiText::PluginRowMessage(index) => panel
                .plugin_at(index)
                .and_then(|plugin| panel.row_note(plugin))
                .map_or(MenuInk::SECONDARY, |(_, ink)| ink),
            _ => continue,
        };
        style.set_if_neq(MenuText::body(ink));
    }
}

/// Puts the settings form or log in the row it is open for.
fn place_plugin_detail(
    mut commands: Commands,
    panel: Res<PluginsPanel>,
    slots: Query<(Entity, &PluginDetailSlot)>,
    details: Query<(Entity, &ViewerUiPanel, &ChildOf)>,
) {
    let Some((id, _)) = panel.detail.as_ref().filter(|_| panel.is_changed()) else {
        return;
    };
    let Some((slot, _)) = (slots.iter()).find(|(_, slot)| panel.is_row_of(slot.0, id)) else {
        return;
    };
    for (detail, kind, parent) in &details {
        if matches!(kind, ViewerUiPanel::PluginDetail) && parent.parent() != slot {
            commands.entity(detail).insert(ChildOf(slot));
        }
    }
}

/// Shows the keys that make sense now, and has those off for a moment keep
/// the focus.
fn show_plugin_keys(
    mut commands: Commands,
    panel: Res<PluginsPanel>,
    added: Query<(), Added<ViewerUiButton>>,
    mut keys: Query<(Entity, &ViewerUiButton, &mut Node, Has<BrieflyOff>), With<Button>>,
) {
    if !panel.is_changed() && added.is_empty() {
        return;
    }
    for (entity, button, mut node, is_briefly_off) in &mut keys {
        let Some(offer) = panel.offer(*button) else {
            continue;
        };
        let shown = display_if(offer != Offer::Hidden);
        set_field(&mut node, |node| &mut node.display, shown);
        if (offer == Offer::Waiting) != is_briefly_off {
            if is_briefly_off {
                commands.entity(entity).remove::<BrieflyOff>();
            } else {
                commands.entity(entity).insert(BrieflyOff);
            }
        }
    }
}

/// The newest lines of the open log (merging host worker logs with any
/// viewer-module fault diagnostics and sandbox logs), or why there are none.
fn log_text(panel: &PluginsPanel) -> String {
    let Some((id, PluginDetail::Logs)) = &panel.detail else {
        return String::new();
    };
    let mut viewer_lines = Vec::new();
    for ((plugin_id, module_id), info) in &panel.viewer_module_states {
        if plugin_id != id {
            continue;
        }
        let clean_module_id = flatten_untrusted_line(module_id, LOG_LINE_CHARS);
        if let Some(fault) = &info.fault_detail {
            let clean_fault = flatten_untrusted_line(fault, LOG_LINE_CHARS);
            viewer_lines.push(format!(
                "[viewer:{clean_module_id}] {} — {clean_fault}",
                info.status.label()
            ));
        }
        for line in &info.recent_logs {
            let clean_line = flatten_untrusted_line(line, LOG_LINE_CHARS);
            viewer_lines.push(format!("[viewer:{clean_module_id}] {clean_line}"));
        }
    }
    match (panel.logs.get(id), viewer_lines.is_empty()) {
        (None, true) => "Loading log...".to_owned(),
        (Some(lines), true) if lines.is_empty() => "The log is empty.".to_owned(),
        (host_lines, _) => {
            let mut combined: Vec<&str> = host_lines
                .map(|lines| lines.iter().map(String::as_str).collect())
                .unwrap_or_default();
            combined.extend(viewer_lines.iter().map(String::as_str));
            let from = combined.len().saturating_sub(LOG_LINES_SHOWN);
            combined[from..]
                .iter()
                .map(|line| flatten_untrusted_line(line, MESSAGE_CHARS))
                .collect::<Vec<_>>()
                .join("\n")
        }
    }
}

pub fn update_plugins_panels(
    pause_menu: Res<PauseMenuState>,
    panel: Res<PluginsPanel>,
    added: Query<(), Added<ViewerUiPanel>>,
    mut was_open: Local<bool>,
    mut panel_query: UiPanelQuery,
) {
    let open = pause_menu.shows(PauseScreen::Plugins);
    if !open {
        *was_open = false;
        return;
    }
    let just_opened = !*was_open;
    if !just_opened && !pause_menu.is_changed() && !panel.is_changed() && added.is_empty() {
        return;
    }
    *was_open = true;

    let config = panel.open_config();
    let field_count = config.as_ref().map_or(0, |(_, fields)| fields.len());
    let detail = panel.detail.as_ref().map(|(_, kind)| *kind);
    for (mut node, kind) in &mut panel_query {
        match *kind {
            ViewerUiPanel::PluginRow(index) => {
                let shown = display_if(panel.row(index).is_some());
                set_field(&mut node, |node| &mut node.display, shown);
            }
            ViewerUiPanel::PluginRowPart(index, part) => {
                let plugin = panel.plugin_at(index);
                let shown = match part {
                    PluginRowPart::Body => panel.is_open(index),
                    PluginRowPart::Note => {
                        plugin.is_some_and(|plugin| panel.row_note(plugin).is_some())
                    }
                    PluginRowPart::About => {
                        plugin.is_some_and(|plugin| !plugin.description.is_empty())
                    }
                    PluginRowPart::Message => {
                        plugin.is_some_and(|plugin| !panel.row_message(plugin).is_empty())
                    }
                    PluginRowPart::ViewerModules => {
                        plugin.is_some_and(|plugin| !plugin.viewer_modules.is_empty())
                    }
                };
                set_field(&mut node, |node| &mut node.display, display_if(shown));
            }
            ViewerUiPanel::PluginsPager => {
                set_field(
                    &mut node,
                    |node| &mut node.display,
                    display_if(panel.page_count() > 1),
                );
            }
            ViewerUiPanel::PluginConfirm(index) => {
                let here = |id: &str| panel.is_row_of(index, id);
                set_field(
                    &mut node,
                    |node| &mut node.display,
                    display_if(
                        panel
                            .confirm
                            .as_ref()
                            .is_some_and(|pending| here(&pending.plugin_id))
                            || panel
                                .uninstall
                                .as_ref()
                                .is_some_and(|pending| here(&pending.plugin_id)),
                    ),
                );
            }
            ViewerUiPanel::PluginInstallBar => {
                set_field(
                    &mut node,
                    |node| &mut node.display,
                    display_if(
                        panel.connected && panel.support == Support::Supported && panel.loaded,
                    ),
                );
            }
            ViewerUiPanel::PluginRollbackPrompt => {
                set_field(
                    &mut node,
                    |node| &mut node.display,
                    display_if(panel.rollback.is_some()),
                );
            }
            ViewerUiPanel::PluginPlan => {
                set_field(
                    &mut node,
                    |node| &mut node.display,
                    display_if(panel.plan.is_some()),
                );
            }
            ViewerUiPanel::PluginPlanNode(index) => {
                set_field(
                    &mut node,
                    |node| &mut node.display,
                    display_if(plan_node(&panel, index).is_some()),
                );
            }
            ViewerUiPanel::PluginPlanPager => {
                set_field(
                    &mut node,
                    |node| &mut node.display,
                    display_if(
                        panel
                            .plan
                            .as_ref()
                            .is_some_and(|plan| plan.page_count() > 1),
                    ),
                );
            }
            ViewerUiPanel::PluginInstallProgress => {
                set_field(
                    &mut node,
                    |node| &mut node.display,
                    display_if(panel.install.is_some()),
                );
            }
            ViewerUiPanel::PluginDetail => {
                set_field(
                    &mut node,
                    |node| &mut node.display,
                    display_if(detail.is_some()),
                );
            }
            ViewerUiPanel::PluginField(index) => {
                set_field(
                    &mut node,
                    |node| &mut node.display,
                    display_if(index < field_count),
                );
            }
            ViewerUiPanel::PluginFieldPart(index, part) => {
                let shown = config
                    .as_ref()
                    .and_then(|(_, fields)| fields.get(index).map(field_form))
                    .is_some_and(|form| form.shows(part));
                set_field(&mut node, |node| &mut node.display, display_if(shown));
            }
            ViewerUiPanel::PluginConfigActions => {
                set_field(
                    &mut node,
                    |node| &mut node.display,
                    display_if(detail == Some(PluginDetail::Config)),
                );
            }
            ViewerUiPanel::PluginLogs => {
                set_field(
                    &mut node,
                    |node| &mut node.display,
                    display_if(detail == Some(PluginDetail::Logs)),
                );
            }
            _ => {}
        }
    }
}

pub fn update_plugins_button_colors(
    panel: Res<PluginsPanel>,
    changed_interactions: Query<(), (With<ViewerUiButton>, Changed<Interaction>)>,
    added: Query<(), Added<ViewerUiButton>>,
    mut initialized: Local<bool>,
    mut button_query: UiButtonColorQuery,
) {
    if *initialized && !panel.is_changed() && changed_interactions.is_empty() && added.is_empty() {
        return;
    }
    *initialized = true;

    let config_open = panel.open_config();
    for (button, interaction, color) in &mut button_query {
        if let Some(offer) = panel.offer(*button) {
            let is_on = match *button {
                ViewerUiButton::PluginSwitch(index) => panel.is_switched_on(index),
                ViewerUiButton::PluginToggleConfig(index) => {
                    panel.shows_detail(index, PluginDetail::Config)
                }
                ViewerUiButton::PluginToggleLogs(index) => {
                    panel.shows_detail(index, PluginDetail::Logs)
                }
                _ => false,
            };
            if offer == Offer::Ready {
                set_button_color(color, is_on, interaction);
            } else {
                set_disabled_switch(color, is_on);
            }
            continue;
        }
        match *button {
            ViewerUiButton::PluginsRefresh => {
                if panel.connected && panel.support == Support::Supported {
                    set_button_color(color, false, interaction);
                } else {
                    set_disabled_button_color(color);
                }
            }
            ViewerUiButton::PluginsPage(step) => {
                if panel.can_step_page(step) {
                    set_button_color(color, false, interaction);
                } else {
                    set_disabled_button_color(color);
                }
            }
            ViewerUiButton::PluginOpen(_)
            | ViewerUiButton::PluginCancel(_)
            | ViewerUiButton::PluginSpecEdit => set_button_color(color, false, interaction),
            ViewerUiButton::PluginRollbackConfirm | ViewerUiButton::PluginRollbackCancel => {
                set_button_color(color, false, interaction);
            }
            ViewerUiButton::PluginPlanApprove => {
                if panel.actionable() && panel.plan.as_ref().is_some_and(PlanReview::approvable) {
                    set_button_color(color, false, interaction);
                } else {
                    set_disabled_button_color(color);
                }
            }
            ViewerUiButton::PluginPlanCancel => set_button_color(color, false, interaction),
            ViewerUiButton::PluginPlanPage(step) => {
                let can_step = panel.plan.as_ref().is_some_and(|plan| match step {
                    Step::Lower => plan.page() > 0,
                    Step::Higher => plan.page() + 1 < plan.page_count(),
                });
                if can_step {
                    set_button_color(color, false, interaction);
                } else {
                    set_disabled_button_color(color);
                }
            }
            ViewerUiButton::PluginInstallDismiss => {
                if panel
                    .install
                    .as_ref()
                    .is_some_and(InstallProgress::finished)
                {
                    set_button_color(color, false, interaction);
                } else {
                    set_disabled_button_color(color);
                }
            }
            ViewerUiButton::PluginFieldEdit(index) | ViewerUiButton::PluginFieldOpen(index) => {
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
            ViewerUiButton::PluginFieldStep(index, _) => {
                let editable = config_open
                    .as_ref()
                    .and_then(|(_, fields)| fields.get(index))
                    .is_some_and(|field| !field.disabled && field_form(field) == FieldForm::Number);
                if editable {
                    set_button_color(color, false, interaction);
                } else {
                    set_disabled_button_color(color);
                }
            }
            ViewerUiButton::PluginFieldPick(index, key) => {
                let Some((plugin, fields)) = config_open.as_ref() else {
                    continue;
                };
                let Some(field) = fields.get(index) else {
                    continue;
                };
                let active = choice_active(field, &panel.effective(&plugin.id, field), key);
                if choice_key_enabled(field, key) {
                    set_button_color(color, active, interaction);
                } else {
                    set_disabled_switch(color, active);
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
        app.init_resource::<PluginsPanel>()
            .init_resource::<MenuCombobox>()
            .add_systems(
                Update,
                (
                    // The page asks for its list on the frame it opens.
                    handle_plugins_buttons.after(crate::handle_pause_menu_buttons),
                    tick_plugins_panel,
                    (
                        update_plugins_text,
                        update_plugins_panels,
                        update_plugins_button_colors,
                        style_plugin_status,
                        place_plugin_detail,
                        show_plugin_keys,
                    )
                        .after(handle_plugins_buttons),
                ),
            )
            .add_systems(PostUpdate, tip_cut_texts.after(fit_texts));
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
            not_responding: false,
            dependencies: Vec::new(),
            dependents: Vec::new(),
            permissions: Vec::new(),
            os_trusted: false,
            config_panel: None,
            can_rollback: false,
            updatable: false,
            bundled_override: false,
            viewer_modules: Vec::new(),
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
                    scale: Default::default(),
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
                    commit_mode: Default::default(),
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
        assert_eq!(panel.status_line(), "12 plugins");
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
        assert_eq!(status_label(&crashed), "Crashed");
        assert_eq!(status_ink(&crashed), MenuInk::Error);
        assert_eq!(
            facts_line(&crashed),
            "builtin:x (alias) · version 1.0.0 · rust · source · layout · built-in"
        );

        let mut hung = plugin("builtin:x", true);
        hung.status = PluginStatus::Running;
        hung.not_responding = true;
        assert_eq!(status_label(&hung), "Not responding");
        assert_eq!(status_ink(&hung), MenuInk::Error);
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
        panel.fail("it is needed");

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
        // One change at a time.
        panel.begin_toggle(0, true);
        assert!(panel.take_requests().is_empty());
        panel.changed(
            list(vec![plugin("a", false), plugin("b", true)]),
            "Restarted b.",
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
        panel.press_field_choice(0, 0);
        panel.step_field(1, Step::Higher);
        panel.step_field(1, Step::Higher);
        panel.press_field_choice(2, 1);
        panel.set_text_field(3, "two".to_owned());
        assert!(panel.config_edited());
        // The depth stops at its maximum.
        let field = &panel.open_config().unwrap().1[1];
        assert_eq!(panel.effective("a", field), ControlValue::Number(3.0));
        panel.press_field_choice(0, 0);
        panel.reset_config();
        assert!(!panel.config_edited());

        panel.press_field_choice(0, 0);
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
        panel.press_field_choice(0, 0);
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
    fn only_numbers_step_and_choices_are_picked() {
        let panel = with_config(plugin("a", true)).config_panel.unwrap();
        let fields = config_fields(&panel);
        assert_eq!(
            stepped(&fields[0], &ControlValue::Bool(false), Step::Lower),
            None,
            "a switch is flipped by its own key"
        );
        assert_eq!(
            stepped(
                &fields[2],
                &ControlValue::Text("slow".to_owned()),
                Step::Higher
            ),
            None,
            "a choice is picked, not stepped"
        );
        assert_eq!(
            stepped(&fields[1], &ControlValue::Number(2.0), Step::Higher),
            Some(ControlValue::Number(3.0))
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
        assert_eq!(field_form(&fields[0]), FieldForm::Switch);
        assert_eq!(field_form(&fields[1]), FieldForm::Number);
        assert_eq!(field_form(&fields[3]), FieldForm::Text);
    }

    #[test]
    fn seven_settings_with_a_four_way_choice_fit_the_form() {
        let mut summary = with_config(plugin("a", true));
        let config = summary.config_panel.as_mut().unwrap();
        let mut apply = config.widgets[2].clone();
        let ControlWidget::Select {
            id, value, options, ..
        } = &mut apply
        else {
            unreachable!()
        };
        *id = "apply".to_owned();
        *value = "third".to_owned();
        *options = ["first", "second", "third", "fourth"]
            .map(|name| ControlOption {
                value: name.to_owned(),
                label: name.to_uppercase(),
                detail: None,
            })
            .into();
        let toggle = config.widgets[0].clone();
        config.widgets.extend([toggle.clone(), toggle, apply]);

        let mut panel = ready(vec![summary]);
        panel.toggle_detail(0, PluginDetail::Config);
        let fields = panel.open_config().unwrap().1;
        assert_eq!(fields.len(), 7);
        assert!(fields.len() <= PLUGIN_FIELD_ROWS);
        assert_eq!(
            field_form(&fields[6]),
            FieldForm::Choice(ChoiceForm::Combobox)
        );
        assert_eq!(field_text(&fields[6], &fields[6].saved), "THIRD");
        for name in ["first", "second", "fourth", "third"] {
            panel.pick_field_value(6, name.to_owned());
            assert_eq!(panel.field_choices(6).unwrap().selected, name);
        }
    }

    #[test]
    fn settings_choices_pick_through_their_keys_and_the_shared_combobox() {
        let mut panel = ready(vec![with_config(plugin("a", true))]);
        panel.toggle_detail(0, PluginDetail::Config);
        let fields = panel.open_config().unwrap().1;
        let choice = fields
            .iter()
            .position(|field| matches!(field.kind, FieldKind::Choice(_)))
            .unwrap();
        let FieldKind::Choice(options) = &fields[choice].kind else {
            unreachable!()
        };
        let options = options.clone();
        panel.press_field_choice(0, 0);
        assert!(panel.config_edited(), "the switch flips");
        panel.reset_config();
        let ComboChoices {
            title,
            options: listed,
            selected: current,
            ..
        } = panel.field_choices(choice).unwrap();
        assert_eq!(title, fields[choice].label);
        assert_eq!(listed, options);
        let other = options
            .iter()
            .find(|option| option.value != current)
            .unwrap()
            .value
            .clone();
        panel.pick_field_value(choice, other.clone());
        assert!(panel.config_edited());
        let held = panel
            .open_config()
            .map(|(plugin, fields)| panel.effective(&plugin.id, &fields[choice]))
            .unwrap();
        assert_eq!(held.as_text(), other);
        panel.pick_field_value(choice, "missing".to_owned());
        assert_eq!(
            panel
                .open_config()
                .map(|(plugin, fields)| panel.effective(&plugin.id, &fields[choice]))
                .unwrap()
                .as_text(),
            other,
            "a value the field does not offer is ignored"
        );
        assert!(panel.field_choices(0).is_none(), "a switch has no list");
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

    fn node(id: &str, version: &str) -> PluginInstallPlanNode {
        PluginInstallPlanNode {
            id: id.to_owned(),
            alias: "alias".to_owned(),
            name: "Demo".to_owned(),
            version: version.to_owned(),
            commit_sha: "0123456789abcdef0123456789abcdef01234567".to_owned(),
            runtime: PluginRuntimeKind::Rust,
            manifest_sha256: "m".repeat(64),
            asset_url: None,
            asset_sha256: None,
            build_recipe: "cargo build --release --locked".to_owned(),
            permissions: vec!["network:example.com".to_owned()],
            added_permissions: Vec::new(),
            os_trusted: true,
            digest_verified: true,
            is_update: false,
            previous_version: None,
            viewer_module_count: 0,
            viewer_modules: Vec::new(),
        }
    }

    fn plan(nodes: Vec<PluginInstallPlanNode>) -> PluginResolveResponse {
        PluginResolveResponse {
            plan_id: "plan-1".to_owned(),
            lockfile_generation: 3,
            nodes,
            disclosure: OS_TRUST_DISCLOSURE.to_owned(),
            preflight_errors: Vec::new(),
        }
    }

    fn github(id: &str) -> PluginSummary {
        plugin(id, true)
    }

    #[test]
    fn resolving_needs_a_specifier_and_an_idle_screen() {
        let mut panel = ready(vec![]);
        panel.begin_resolve();
        assert!(panel.take_requests().is_empty(), "nothing typed yet");
        panel.set_spec("  owner/repo//tools/one@1.2.0 ".to_owned());
        assert_eq!(panel.spec(), "owner/repo//tools/one@1.2.0");
        panel.begin_resolve();
        assert_eq!(
            panel.take_requests(),
            vec![PluginsRequest::Resolve {
                spec: "owner/repo//tools/one@1.2.0".to_owned(),
                update_all: false
            }]
        );
        panel.begin_check_updates();
        assert_eq!(
            panel.take_requests(),
            vec![PluginsRequest::Resolve {
                spec: String::new(),
                update_all: true
            }]
        );
        panel.set_busy(true);
        panel.begin_resolve();
        panel.begin_check_updates();
        assert!(
            panel.take_requests().is_empty(),
            "a busy screen takes no new work"
        );
    }

    #[test]
    fn the_approval_view_shows_digest_verification_disclosure_and_versions_without_claiming_a_signature(
    ) {
        let mut panel = ready(vec![]);
        let mut updated = node("github.com/o/app", "1.1.0");
        updated.is_update = true;
        updated.previous_version = Some("1.0.0".to_owned());
        updated.added_permissions = vec!["network:example.com".to_owned()];
        let mut sandboxed = node("github.com/o/lib", "2.0.0");
        sandboxed.runtime = PluginRuntimeKind::Luau;
        sandboxed.os_trusted = false;
        sandboxed.permissions.clear();
        panel.show_plan(plan(vec![updated.clone(), sandboxed.clone()]));
        let review = panel.plan().expect("a plan is waiting").clone();
        assert!(
            review.previewing,
            "an update is checked against saved arrangements first"
        );
        assert!(!review.approvable());
        assert_eq!(
            panel.take_requests(),
            vec![PluginsRequest::PreviewPlan {
                plan_id: "plan-1".to_owned(),
                plugin_ids: vec!["github.com/o/app".to_owned()]
            }]
        );

        assert_eq!(node_title(&updated), "Demo  1.0.0 -> 1.1.0");
        assert_eq!(node_title(&sandboxed), "Demo  2.0.0");
        let meta = node_meta(&updated);
        assert!(meta.contains("github.com/o/app"), "{meta}");
        assert!(
            meta.contains("rust") && meta.contains("commit 0123456"),
            "{meta}"
        );
        assert!(meta.contains("Digest verified"), "{meta}");
        assert!(!meta.to_lowercase().contains("signed"), "{meta}");
        assert!(meta.contains("your user privileges"), "{meta}");
        assert!(!node_meta(&sandboxed).contains("user privileges"));
        assert_eq!(
            node_permissions(&updated),
            "Permissions (1):\n- network:example.com"
        );
        assert_eq!(node_permissions(&sandboxed), "Asks for no permissions.");
        assert_eq!(
            node_added_permissions(&updated),
            "New in this update (1):\n- network:example.com"
        );
        assert_eq!(node_added_permissions(&sandboxed), "");
        assert_eq!(review.disclosure(), OS_TRUST_DISCLOSURE);
        assert_eq!(
            OS_TRUST_DISCLOSURE,
            "Building and running native, Python or Go plugins executes their code with your user privileges."
        );

        panel.resolve_plan_preview(
            "plan-1",
            Some("2 saved arrangements (1 cameras) won't carry over".to_owned()),
        );
        let review = panel.plan().unwrap();
        assert!(review.approvable());
        assert_eq!(
            review.loss(),
            "2 saved arrangements (1 cameras) won't carry over. They stay saved and return if the change is undone."
        );
        assert!(review
            .summary()
            .starts_with("2 plugins to install or update (1 update)"));
    }

    #[test]
    fn every_node_and_every_whole_permission_of_a_long_plan_can_be_inspected() {
        let long = |n: usize| format!("network:{}.example.com/{}", "sub".repeat(40), n);
        let nodes: Vec<PluginInstallPlanNode> = (0..10)
            .map(|index| {
                let mut node = node(&format!("github.com/o/app{index}"), "1.0.0");
                node.permissions = (0..4).map(|n| long(index * 10 + n)).collect();
                node.added_permissions = vec![long(index * 10 + 100), long(index * 10 + 101)];
                node
            })
            .collect();
        let mut panel = ready(vec![]);
        panel.show_plan(plan(nodes.clone()));

        let mut seen = Vec::new();
        let mut pages = 0;
        loop {
            let review = panel.plan().unwrap();
            pages += 1;
            assert_eq!(review.page_count(), 2);
            assert!(review.page_nodes().len() <= PLAN_ROWS);
            let first = review.first_index();
            assert!(review.paging_text().contains(&format!(
                "Showing {}\u{2013}{} of 10 plugins",
                first + 1,
                first + review.page_nodes().len()
            )));
            assert!(review
                .paging_text()
                .ends_with(&format!("Page {} / 2", review.page() + 1)));
            for node in review.page_nodes() {
                let permissions = node_permissions(node);
                let added = node_added_permissions(node);
                for permission in &node.permissions {
                    assert!(permissions.contains(permission.as_str()), "{permissions}");
                }
                for permission in &node.added_permissions {
                    assert!(added.contains(permission.as_str()), "{added}");
                }
                assert!(!permissions.contains('\u{2026}') && !added.contains('\u{2026}'));
                seen.push(node.id.clone());
            }
            if review.page() + 1 == review.page_count() {
                break;
            }
            panel.step_plan_page(Step::Higher);
        }
        assert_eq!(pages, 2);
        let expected: Vec<String> = nodes.iter().map(|node| node.id.clone()).collect();
        assert_eq!(seen, expected, "every node is on some page, once");

        // Stepping stays inside the plan, and one page needs no pager.
        panel.step_plan_page(Step::Higher);
        assert_eq!(panel.plan().unwrap().page(), 1);
        panel.step_plan_page(Step::Lower);
        panel.step_plan_page(Step::Lower);
        assert_eq!(panel.plan().unwrap().page(), 0);
        panel.show_plan(plan(nodes[..3].to_vec()));
        assert_eq!(panel.plan().unwrap().paging_text(), "");
    }

    #[test]
    fn a_sandboxed_only_plan_carries_no_native_disclosure() {
        let mut panel = ready(vec![]);
        let mut lua = node("github.com/o/lua", "1.0.0");
        lua.runtime = PluginRuntimeKind::Luau;
        lua.os_trusted = false;
        let mut response = plan(vec![lua]);
        response.disclosure = String::new();
        panel.show_plan(response);
        let review = panel.plan().unwrap();
        assert_eq!(review.disclosure(), "");
        assert!(
            review.approvable(),
            "a fresh install has nothing to preview"
        );
        assert!(panel.take_requests().is_empty());
    }

    #[test]
    fn preflight_errors_are_shown_and_block_approval() {
        let mut panel = ready(vec![]);
        let mut blocked = plan(vec![node("github.com/o/app", "1.0.0")]);
        blocked.preflight_errors =
            vec!["github.com/o/app needs `cargo` on PATH. Install Rust.".to_owned()];
        panel.show_plan(blocked);
        let review = panel.plan().unwrap();
        assert!(!review.approvable());
        assert!(review
            .preflight()
            .starts_with("Cannot install yet:\n- github.com/o/app needs `cargo`"));
        panel.approve_plan();
        assert!(panel.take_requests().is_empty());
        assert!(panel.install().is_none());
        panel.cancel_plan();
        assert!(panel.plan().is_none());
    }

    #[test]
    fn nothing_to_change_says_so_instead_of_asking_for_approval() {
        let mut panel = ready(vec![]);
        panel.show_plan(plan(Vec::new()));
        assert!(panel.plan().is_none());
        assert!(panel.status_line().ends_with("Everything is up to date."));
    }

    #[test]
    fn approving_spends_the_plan_and_streams_progress_to_the_end() {
        let mut panel = ready(vec![]);
        panel.show_plan(plan(vec![node("github.com/o/app", "1.0.0")]));
        panel.approve_plan();
        assert_eq!(
            panel.take_requests(),
            vec![PluginsRequest::Install {
                plan_id: "plan-1".to_owned()
            }]
        );
        assert!(panel.plan().is_none());
        assert!(panel.install().is_some_and(|install| !install.finished()));
        panel.install_event(PluginInstallEvent::Progress {
            plugin_id: Some("github.com/o/app".to_owned()),
            message: "Fetching".to_owned(),
        });
        panel.install_event(PluginInstallEvent::Log {
            plugin_id: "github.com/o/app".to_owned(),
            line: "compiling".to_owned(),
        });
        panel.install_event(PluginInstallEvent::Heartbeat);
        let shown = panel.install().unwrap().text();
        assert!(shown.contains("github.com/o/app: Fetching"), "{shown}");
        assert!(shown.contains("[github.com/o/app] compiling"), "{shown}");
        assert!(shown.ends_with("Working..."), "{shown}");
        panel.dismiss_install();
        assert!(
            panel.install().is_some(),
            "an unfinished install stays on screen"
        );

        panel.install_event(PluginInstallEvent::Done {
            plugins: vec![github("github.com/o/app")],
        });
        assert!(panel.install().unwrap().finished());
        assert_eq!(panel.plugins().len(), 1);
        assert!(panel.rollback_available(), "an install can be rolled back");
        assert!(panel.take_projection_refresh());
        assert_eq!(panel.take_requests(), vec![PluginsRequest::List]);
        assert!(panel.status_line().ends_with("Plugins installed."));
        panel.dismiss_install();
        assert!(panel.install().is_none());
    }

    #[test]
    fn a_failed_or_broken_install_says_what_happened() {
        let mut panel = ready(vec![]);
        panel.show_plan(plan(vec![node("github.com/o/app", "1.0.0")]));
        panel.approve_plan();
        panel.take_requests();
        panel.install_event(PluginInstallEvent::Error {
            message: "app 1.0.0 did not start".to_owned(),
        });
        let shown = panel.install().unwrap().text();
        assert!(
            shown.ends_with("Failed: app 1.0.0 did not start"),
            "{shown}"
        );
        assert!(panel.status_line().contains("nothing was changed"));
        panel.dismiss_install();

        panel.show_plan(plan(vec![node("github.com/o/app", "1.0.0")]));
        panel.approve_plan();
        panel.take_requests();
        panel.install_interrupted("connection reset");
        assert!(panel
            .install()
            .unwrap()
            .text()
            .ends_with("Failed: connection reset"));
        assert_eq!(panel.take_requests(), vec![PluginsRequest::List]);
        // A stream that already ended is not overwritten.
        panel.install_interrupted("again");
        assert!(panel
            .install()
            .unwrap()
            .text()
            .ends_with("Failed: connection reset"));
    }

    #[test]
    fn uninstall_is_offered_only_for_github_installs() {
        let mut builtin = plugin("builtin:shapes", true);
        builtin.builtin = true;
        let mut panel = ready(vec![
            builtin,
            plugin("path:/plugins/one", true),
            plugin("github.com/o/app", true),
        ]);
        panel.begin_uninstall(0);
        panel.begin_uninstall(1);
        assert!(panel.take_requests().is_empty());
        panel.begin_uninstall(2);
        assert_eq!(
            panel.take_requests(),
            vec![PluginsRequest::Preview {
                plugin_id: "github.com/o/app".to_owned(),
                op: PluginPreviewOp::Uninstall,
            }]
        );
    }

    #[test]
    fn an_updated_builtin_offers_uninstall_back_to_its_bundled_copy() {
        let mut updated = plugin("builtin:shapes", true);
        updated.bundled_override = true;
        updated.updatable = true;
        assert!(badges(&updated).ends_with("built-in · updated"));
        let mut panel = ready(vec![updated]);
        panel.begin_uninstall(0);
        assert_eq!(
            panel.take_requests(),
            vec![PluginsRequest::Preview {
                plugin_id: "builtin:shapes".to_owned(),
                op: PluginPreviewOp::Uninstall,
            }]
        );
        panel.resolve_uninstall("builtin:shapes", Vec::new(), None);
        let pending = panel.pending_uninstall().unwrap();
        assert!(pending.bundled_override);
        assert!(
            pending.text().contains("returns to the version bundled"),
            "{}",
            pending.text()
        );
    }

    #[test]
    fn reverting_an_updated_builtin_still_warns_about_arrangements() {
        let pending = PendingUninstall {
            plugin_id: "builtin:shapes".into(),
            name: "Shapes".into(),
            blocked_by: Vec::new(),
            arrangement_loss: Some("2 saved arrangements lose the Shapes layout".into()),
            bundled_override: true,
        };
        assert_eq!(
            pending.text(),
            "Uninstall the update of Shapes? It returns to the version bundled with the \
             viewer. 2 saved arrangements lose the Shapes layout."
        );
    }

    #[test]
    fn dependents_block_an_uninstall_with_a_notice_that_cannot_be_confirmed() {
        let mut panel = ready(vec![plugin("github.com/o/dep", true)]);
        panel.begin_uninstall(0);
        panel.take_requests();
        panel.resolve_uninstall(
            "github.com/o/dep",
            vec![
                "github.com/o/app".to_owned(),
                "github.com/o/other".to_owned(),
            ],
            None,
        );
        let pending = panel.pending_uninstall().unwrap();
        assert!(pending.blocked());
        let text = pending.text();
        assert!(text.contains("cannot be uninstalled"), "{text}");
        assert!(
            text.contains("github.com/o/app, github.com/o/other"),
            "{text}"
        );
        panel.confirm_pending();
        assert!(
            panel.take_requests().is_empty(),
            "Confirm does nothing while blocked"
        );
        assert!(panel.pending_uninstall().is_some());
        panel.cancel_pending();
        assert!(panel.pending_uninstall().is_none());
    }

    #[test]
    fn an_unblocked_uninstall_asks_first_and_names_stranded_arrangements() {
        let mut panel = ready(vec![plugin("github.com/o/app", true)]);
        panel.begin_uninstall(0);
        panel.take_requests();
        // A stale preview for another plugin is ignored.
        panel.resolve_uninstall("github.com/o/other", Vec::new(), None);
        assert!(panel.pending_uninstall().is_none());
        panel.resolve_uninstall(
            "github.com/o/app",
            Vec::new(),
            Some("1 saved arrangements (0 cameras) won't carry over".to_owned()),
        );
        let text = panel.pending_uninstall().unwrap().text();
        assert!(text.starts_with("Uninstall github.com/o/app?"), "{text}");
        assert!(
            text.contains("1 saved arrangements (0 cameras) won't carry over"),
            "{text}"
        );
        assert!(panel.take_requests().is_empty());
        panel.confirm_pending();
        assert_eq!(
            panel.take_requests(),
            vec![PluginsRequest::Uninstall {
                plugin_id: "github.com/o/app".to_owned()
            }]
        );
        panel.changed(list(vec![]), "Uninstalled github.com/o/app.");
        assert!(panel.pending_uninstall().is_none());
    }

    #[test]
    fn rollback_needs_something_to_roll_back_to_and_a_confirmation() {
        let mut panel = ready(vec![plugin("github.com/o/app", true)]);
        panel.begin_rollback();
        assert!(panel.take_requests().is_empty(), "nothing to roll back to");
        panel.show_list(PluginsListResponse {
            plugins: vec![plugin("github.com/o/app", true)],
            rollback_available: true,
        });
        panel.begin_rollback();
        assert_eq!(panel.take_requests(), vec![PluginsRequest::PreviewRollback]);
        panel.resolve_rollback_preview(Some(
            "1 saved arrangements (0 cameras) won't carry over".to_owned(),
        ));
        let text = panel.pending_rollback().unwrap().text();
        assert!(
            text.starts_with("Roll back to the previous plugin set?"),
            "{text}"
        );
        assert!(text.contains("won't carry over"), "{text}");
        assert!(panel.take_requests().is_empty());
        panel.cancel_rollback();
        assert!(panel.pending_rollback().is_none());

        panel.begin_rollback();
        panel.take_requests();
        panel.resolve_rollback_preview(None);
        panel.confirm_rollback();
        assert_eq!(panel.take_requests(), vec![PluginsRequest::Rollback]);
        panel.changed(list(vec![]), "Rolled back to the previous plugin set.");
        assert!(panel.pending_rollback().is_none());
        assert!(panel.take_projection_refresh());
    }

    fn ids(panel: &PluginsPanel) -> Vec<&str> {
        (0..PLUGIN_ROWS)
            .filter_map(|index| panel.plugin_at(index))
            .map(|plugin| plugin.id.as_str())
            .collect()
    }

    #[test]
    fn plugin_rows_follow_the_page_and_clamp_after_removal() {
        let last = PLUGIN_ROWS + 1;
        let plugins: Vec<_> = (0..=last)
            .map(|n| plugin(&format!("plugin-{n}"), true))
            .collect();
        let mut panel = ready(plugins.clone());
        assert_eq!(panel.page_count(), 2);
        assert_eq!(ids(&panel).len(), PLUGIN_ROWS);
        panel.step_page(Step::Higher);
        assert_eq!(
            ids(&panel),
            [format!("plugin-{PLUGIN_ROWS}"), format!("plugin-{last}")]
        );
        assert!(!panel.can_step_page(Step::Higher));
        panel.show_list(list(plugins[..4].to_vec()));
        panel.begin_visit();
        assert_eq!(panel.page, 0);
        assert_eq!(panel.plugin_at(0).unwrap().id, "plugin-0");
    }

    #[test]
    fn a_new_list_leaves_every_row_where_it_is_until_the_page_opens_again() {
        let mut panel = ready(vec![
            plugin("a", true),
            plugin("b", true),
            plugin("c", true),
        ]);
        panel.begin_visit();
        panel.toggle_open(1);
        panel.toggle_open(2);
        let new = vec![plugin("new", true), plugin("c", false), plugin("b", true)];
        panel.show_list(list(new));
        assert_eq!(panel.row_state(0).0, "Removed");
        assert!(panel.plugin_at(0).is_none());
        assert_eq!(ids(&panel), ["b", "c", "new"]);
        assert!(!panel.is_open(0) && panel.is_open(1) && panel.is_open(2));

        panel.end_visit();
        panel.begin_visit();
        assert_eq!(ids(&panel), ["new", "c", "b"]);
        assert!(!panel.is_open(0) && panel.is_open(1) && panel.is_open(2));
    }

    /// The keys of row 0 that show, and whether they can be pressed.
    fn offers(panel: &PluginsPanel) -> Vec<(&'static str, bool)> {
        [
            ("Switch", ViewerUiButton::PluginSwitch(0)),
            ("Settings", ViewerUiButton::PluginToggleConfig(0)),
            ("Logs", ViewerUiButton::PluginToggleLogs(0)),
            ("Restart", ViewerUiButton::PluginRestart(0)),
            ("Reload module", ViewerUiButton::PluginReloadViewerModule(0)),
            ("Uninstall", ViewerUiButton::PluginUninstall(0)),
        ]
        .into_iter()
        .filter_map(|(label, button)| match panel.offer(button).unwrap() {
            Offer::Hidden => None,
            offer => Some((label, offer == Offer::Ready)),
        })
        .collect()
    }

    fn labels(panel: &PluginsPanel) -> Vec<&'static str> {
        offers(panel).into_iter().map(|(label, _)| label).collect()
    }

    #[test]
    fn each_state_has_its_word_and_offers_only_what_makes_sense() {
        use PluginStatus::{Building, Crashed, Disabled, Error, Running, Starting, Unknown};

        for (status, word, ink) in [
            (Running, "Running", MenuInk::Readout),
            (Starting, "Starting", MenuInk::SECONDARY),
            (Building, "Building", MenuInk::SECONDARY),
            (Crashed, "Crashed", MenuInk::Error),
            (Error, "Error", MenuInk::Error),
            (Disabled, "Disabled", MenuInk::MUTED),
            (Unknown, "Unknown", MenuInk::MUTED),
        ] {
            let mut summary = plugin("builtin:a", status != Disabled);
            summary.status = status;
            summary.status_message = Some("it says why".to_owned());
            let panel = ready(vec![summary]);
            assert_eq!(panel.row_state(0), (word, ink));
            let expected: &[&str] = if status == Disabled {
                &["Switch", "Logs"]
            } else {
                &["Switch", "Logs", "Restart"]
            };
            assert_eq!(labels(&panel), expected, "{word}");
            let note = panel.row_note(&panel.plugins[0]);
            let is_trouble = ink == MenuInk::Error;
            assert_eq!(note.is_some(), is_trouble, "{word}");
            assert_eq!(panel.row_message(&panel.plugins[0]), "it says why");
        }

        let mut silent = plugin("a", true);
        silent.not_responding = true;
        silent.status_message = Some("Not responding: missed 3 health checks".to_owned());
        let panel = ready(vec![silent]);
        assert_eq!(panel.row_state(0), ("Not responding", MenuInk::Error));
        let note = panel.row_note(&panel.plugins[0]).unwrap();
        assert_eq!(note, ("Missed 3 health checks".to_owned(), MenuInk::Error));
    }

    #[test]
    fn a_plugin_with_everything_offers_every_key_and_one_without_offers_none_of_them() {
        let mut full = with_config(plugin("github.com/o/full", true));
        full.viewer_modules = vec![ViewerModuleSummary {
            id: "panel".to_owned(),
            label: "Panel".to_owned(),
            surfaces: vec![ViewerSurfaceKind::Ui],
            error: None,
        }];
        let mut panel = ready(vec![full.clone()]);
        assert_eq!(
            labels(&panel),
            [
                "Switch",
                "Settings",
                "Logs",
                "Restart",
                "Reload module",
                "Uninstall"
            ]
        );
        full.enabled = false;
        full.status = PluginStatus::Disabled;
        panel.show_list(list(vec![full.clone()]));
        assert_eq!(labels(&panel), ["Switch", "Settings", "Logs", "Uninstall"]);

        // A module that failed is told of without opening the row.
        full.enabled = true;
        full.status = PluginStatus::Running;
        full.viewer_modules[0].error = Some("bad import".to_owned());
        panel.show_list(list(vec![full]));
        let note = panel.row_note(&panel.plugins[0]).unwrap();
        assert_eq!(
            note,
            (
                "Viewer module quarantined: bad import".to_owned(),
                MenuInk::Error
            )
        );
    }

    #[test]
    fn a_running_action_shows_on_its_row_and_a_failed_one_says_why_there() {
        let mut panel = ready(vec![plugin("a", true), plugin("b", true)]);
        panel.restart(0);
        assert_eq!(panel.row_state(0).0, "Restarting");
        assert_eq!(panel.row_state(1).0, "Running");
        assert_eq!(
            offers(&panel),
            [("Switch", false), ("Logs", true), ("Restart", false)]
        );
        panel.fail("the port is taken");
        assert_eq!(panel.row_state(0).0, "Running");
        let note = |panel: &PluginsPanel| panel.row_note(&panel.plugins[0]);
        assert_eq!(note(&panel).unwrap().0, "the port is taken");
        assert_eq!(panel.row_note(&panel.plugins[1]), None);
        assert_eq!(panel.status_line(), "2 plugins");

        panel.begin_toggle(0, false);
        assert_eq!(panel.row_state(0).0, "Checking");
        assert_eq!(note(&panel), None, "tried again");
        panel.resolve_preview("a", false, vec![], None);
        assert_eq!(panel.row_state(0).0, "Disabling");
        assert!(!panel.is_switched_on(0));

        // What is asked for as the connection goes is never answered.
        panel.set_connected(false);
        panel.set_connected(true);
        assert_eq!(panel.row_state(0).0, "Running");
        assert!(offers(&panel).iter().all(|(_, is_ready)| *is_ready));
    }

    #[test]
    fn an_update_found_shows_on_its_row_until_it_is_installed() {
        let mut panel = ready(vec![plugin("github.com/o/app", true)]);
        let mut update = node("github.com/o/app", "2.0.0");
        update.is_update = true;
        update.previous_version = Some("1.0.0".to_owned());
        panel.show_plan(plan(vec![update]));
        panel.cancel_plan();
        let note = panel.row_note(&panel.plugins[0]).unwrap();
        assert_eq!(note, ("Update 2.0.0 available".to_owned(), MenuInk::Info));

        let mut updated = plugin("github.com/o/app", true);
        updated.version = "2.0.0".to_owned();
        panel.show_list(list(vec![updated]));
        assert_eq!(panel.row_note(&panel.plugins[0]), None);
    }

    #[test]
    fn closing_a_row_closes_its_log_and_a_blocked_uninstall_offers_no_confirm() {
        let mut panel = ready(vec![plugin("github.com/o/dep", true)]);
        panel.toggle_detail(0, PluginDetail::Logs);
        assert!(panel.is_open(0), "the log is in the row");
        panel.toggle_open(0);
        assert!(panel.detail().is_none() && !panel.is_open(0));

        for (blocked_by, offer) in [
            (vec![], Offer::Ready),
            (vec!["github.com/o/app".to_owned()], Offer::Hidden),
        ] {
            panel.begin_uninstall(0);
            panel.resolve_uninstall("github.com/o/dep", blocked_by, None);
            assert_eq!(panel.offer(ViewerUiButton::PluginConfirm(0)), Some(offer));
            panel.cancel_pending();
        }
    }

    #[test]
    fn viewer_modules_show_status_surface_badges_faults_and_emit_reload_command() {
        let mut wasm_plugin = plugin("builtin:spatial-minimap", true);
        wasm_plugin.runtime = PluginRuntimeKind::Wasm;
        wasm_plugin.os_trusted = false;
        wasm_plugin.roles = vec![PluginRole::Viewer];
        wasm_plugin.permissions = vec![
            "viewer:ui".to_owned(),
            "viewer:scene_3d".to_owned(),
            "viewer:pixel_buffer".to_owned(),
        ];
        wasm_plugin.viewer_modules = vec![ViewerModuleSummary {
            id: "minimap".to_owned(),
            label: "Spatial Minimap".to_owned(),
            surfaces: vec![
                ViewerSurfaceKind::Ui,
                ViewerSurfaceKind::Scene3d,
                ViewerSurfaceKind::PixelBuffer,
            ],
            error: None,
        }];

        let badge_line = badges(&wasm_plugin);
        assert!(badge_line.contains("wasm (sandboxed)"), "{badge_line}");
        assert!(badge_line.contains("UI"), "{badge_line}");
        assert!(badge_line.contains("3D"), "{badge_line}");
        assert!(badge_line.contains("2D Canvas"), "{badge_line}");

        let mut panel = ready(vec![wasm_plugin]);
        panel.set_viewer_module_state(
            "builtin:spatial-minimap",
            "minimap",
            ViewerModuleRuntimeInfo {
                status: ViewerModuleRuntimeStatus::Compiling,
                fault_detail: None,
                recent_logs: Vec::new(),
            },
        );
        let compiling_text = panel.viewer_modules_summary_text(&panel.plugins()[0]);
        assert!(compiling_text.contains("Compiling"), "{compiling_text}");
        assert!(
            compiling_text.contains("[UI, 3D, 2D Canvas]"),
            "{compiling_text}"
        );

        panel.set_viewer_module_state(
            "builtin:spatial-minimap",
            "minimap",
            ViewerModuleRuntimeInfo {
                status: ViewerModuleRuntimeStatus::Loaded,
                fault_detail: None,
                recent_logs: Vec::new(),
            },
        );
        assert!(panel
            .viewer_modules_summary_text(&panel.plugins()[0])
            .contains("Loaded"));

        // Quarantine with fault details + recent sandbox log lines.
        panel.set_viewer_module_state(
            "builtin:spatial-minimap",
            "minimap",
            ViewerModuleRuntimeInfo {
                status: ViewerModuleRuntimeStatus::Quarantined,
                fault_detail: Some("OutOfFuel: exceeded 2_000_000 fuel budget".to_owned()),
                recent_logs: vec![
                    "init ok".to_owned(),
                    "rendering frame 42".to_owned(),
                    "trap reached".to_owned(),
                ],
            },
        );
        let q_text = panel.viewer_modules_summary_text(&panel.plugins()[0]);
        assert!(q_text.contains("Quarantined"), "{q_text}");
        assert!(q_text.contains("OutOfFuel"), "{q_text}");
        assert!(q_text.contains("trap reached"), "{q_text}");

        // Manual Reload module emits PluginPanelCommand::ReloadViewerModule.
        panel.reload_viewer_module(0);
        assert_eq!(
            panel.take_commands(),
            vec![PluginPanelCommand::ReloadViewerModule {
                plugin_id: "builtin:spatial-minimap".to_owned(),
                module_id: "minimap".to_owned(),
            }]
        );
        assert!(panel.take_commands().is_empty());
    }

    #[test]
    fn wasm_install_and_enable_approval_show_viewer_permissions_and_sandboxed_status() {
        let node = PluginInstallPlanNode {
            id: "github.com/o/minimap".to_owned(),
            alias: "minimap".to_owned(),
            name: "Spatial Minimap".to_owned(),
            version: "0.1.0".to_owned(),
            commit_sha: "a".repeat(40),
            runtime: PluginRuntimeKind::Wasm,
            manifest_sha256: "b".repeat(64),
            asset_url: None,
            asset_sha256: None,
            build_recipe: "none".to_owned(),
            permissions: vec![
                "viewer:ui".to_owned(),
                "viewer:pixel_buffer".to_owned(),
                "viewer:scene_read".to_owned(),
            ],
            added_permissions: vec!["viewer:scene_3d".to_owned()],
            os_trusted: false,
            digest_verified: true,
            is_update: false,
            previous_version: None,
            viewer_module_count: 1,
            viewer_modules: vec![ViewerModuleSummary {
                id: "minimap".to_owned(),
                label: "Radar".to_owned(),
                surfaces: vec![ViewerSurfaceKind::Ui, ViewerSurfaceKind::PixelBuffer],
                error: None,
            }],
        };

        let meta = node_meta(&node);
        assert!(meta.contains("sandboxed Wasm (not OS-trusted)"), "{meta}");
        assert!(!meta.contains("runs with your user privileges"), "{meta}");
        assert!(meta.contains("Radar [UI, 2D Canvas]"), "{meta}");

        let perms = node_permissions(&node);
        assert!(perms.contains("viewer:ui (HUD panel surface)"), "{perms}");
        assert!(
            perms.contains("viewer:pixel_buffer (2D pixel canvas)"),
            "{perms}"
        );
        assert!(
            perms.contains("viewer:scene_read (privacy-scoped scene context)"),
            "{perms}"
        );

        let plan = PlanReview {
            response: PluginResolveResponse {
                plan_id: "p1".to_owned(),
                lockfile_generation: 1,
                nodes: vec![node],
                disclosure: String::new(),
                preflight_errors: Vec::new(),
            },
            arrangement_loss: None,
            previewing: false,
            page: 0,
        };
        assert_eq!(plan.disclosure(), WASM_SANDBOX_DISCLOSURE);

        // Enable approval prompts when viewer-scoped permissions are declared.
        let mut disabled_wasm = plugin("builtin:spatial-minimap", false);
        disabled_wasm.runtime = PluginRuntimeKind::Wasm;
        disabled_wasm.os_trusted = false;
        disabled_wasm.permissions = vec!["viewer:ui".to_owned(), "viewer:input".to_owned()];
        let mut panel = ready(vec![disabled_wasm]);
        panel.begin_toggle(0, true);
        panel.take_requests();
        panel.resolve_preview("builtin:spatial-minimap", true, vec![], None);
        let confirm = panel
            .confirmation()
            .expect("viewer permissions require enable confirmation");
        let text = confirm.text();
        assert!(text.contains("sandboxed, not OS-trusted"), "{text}");
        assert!(text.contains("viewer:ui (HUD panel surface)"), "{text}");
        assert!(text.contains("viewer:input"), "{text}");
    }

    #[test]
    fn disabled_plugins_prune_viewer_states_reload_guards_modals_and_logs_flatten_control_chars() {
        let mut wasm_plugin = plugin("builtin:spatial-minimap", true);
        wasm_plugin.runtime = PluginRuntimeKind::Wasm;
        wasm_plugin.viewer_modules = vec![ViewerModuleSummary {
            id: "minimap".to_owned(),
            label: "Minimap".to_owned(),
            surfaces: vec![ViewerSurfaceKind::Ui],
            error: None,
        }];
        let mut panel = ready(vec![wasm_plugin.clone()]);
        panel.set_viewer_module_state(
            "builtin:spatial-minimap",
            "minimap",
            ViewerModuleRuntimeInfo {
                status: ViewerModuleRuntimeStatus::Quarantined,
                fault_detail: Some("line1\r\n\u{202E}spoof\t\x07line2".to_owned()),
                recent_logs: vec!["ok\n\u{2066}injected\r\x1b[31mred".to_owned()],
            },
        );

        // Untrusted fault/log lines flatten newlines, control chars, and BiDi overrides
        // in both the summary drawer and the merged Logs drawer.
        let summary = panel.viewer_modules_summary_text(&panel.plugins()[0]);
        assert!(summary.contains("  Fault: line1 spoof line2"), "{summary}");
        assert!(summary.contains("  Log: ok injected [31mred"), "{summary}");
        assert!(!summary.contains('\u{202E}'));
        assert!(!summary.contains('\u{2066}'));
        assert!(!summary.contains('\r'));
        assert_eq!(summary.lines().count(), 3);

        panel.detail = Some(("builtin:spatial-minimap".to_owned(), PluginDetail::Logs));
        panel.set_viewer_module_state(
            "builtin:spatial-minimap",
            "mod\n\u{202E}bad",
            ViewerModuleRuntimeInfo {
                status: ViewerModuleRuntimeStatus::Quarantined,
                fault_detail: Some("f1\r\n\u{2066}f2".to_owned()),
                recent_logs: vec!["l1\n\u{202E}l2".to_owned()],
            },
        );
        let merged_logs = log_text(&panel);
        assert!(
            merged_logs.contains("[viewer:mod bad] Quarantined — f1 f2"),
            "{merged_logs}"
        );
        assert!(
            merged_logs.contains("[viewer:mod bad] l1 l2"),
            "{merged_logs}"
        );
        assert!(!merged_logs.contains('\u{202E}'));
        assert!(!merged_logs.contains('\u{2066}'));
        assert!(!merged_logs.contains('\r'));
        assert_eq!(merged_logs.lines().count(), 4);
        panel.detail = None;

        // `node_meta` also flattens untrusted viewer module labels/IDs.
        let mut dirty_node = PluginInstallPlanNode {
            id: "github.com/o/dirty".to_owned(),
            alias: "dirty".to_owned(),
            name: "Dirty".to_owned(),
            version: "0.1.0".to_owned(),
            commit_sha: "a".repeat(40),
            runtime: PluginRuntimeKind::Wasm,
            manifest_sha256: "b".repeat(64),
            asset_url: None,
            asset_sha256: None,
            build_recipe: "none".to_owned(),
            permissions: vec!["viewer:ui".to_owned()],
            added_permissions: vec![],
            os_trusted: false,
            digest_verified: true,
            is_update: false,
            previous_version: None,
            viewer_module_count: 1,
            viewer_modules: vec![ViewerModuleSummary {
                id: "m1".to_owned(),
                label: "Radar\r\n\u{202E}Spoof".to_owned(),
                surfaces: vec![ViewerSurfaceKind::Ui],
                error: None,
            }],
        };
        let clean_meta = node_meta(&dirty_node);
        assert!(clean_meta.contains("Radar Spoof [UI]"), "{clean_meta}");
        assert!(!clean_meta.contains('\n'));
        assert!(!clean_meta.contains('\u{202E}'));
        dirty_node.viewer_modules[0].label.clear();
        dirty_node.viewer_modules[0].id = "id\n\u{2066}x".to_owned();
        let clean_meta_id = node_meta(&dirty_node);
        assert!(clean_meta_id.contains("id x [UI]"), "{clean_meta_id}");
        assert!(!clean_meta_id.contains('\u{2066}'));

        // Pending preview or confirmation blocks reload_viewer_module.
        panel.begin_toggle(0, false);
        panel.take_requests();
        panel.reload_viewer_module(0);
        assert!(
            panel.take_commands().is_empty(),
            "previewing must block reload_viewer_module"
        );
        panel.resolve_preview(
            "builtin:spatial-minimap",
            false,
            vec!["dependent".to_owned()],
            None,
        );
        panel.reload_viewer_module(0);
        assert!(
            panel.take_commands().is_empty(),
            "pending confirmation must block reload_viewer_module"
        );
        panel.cancel_pending();

        // Disabled plugin always reports Disabled status and show_list prunes its cached state.
        let mut disabled = wasm_plugin;
        disabled.enabled = false;
        assert_eq!(
            panel.viewer_module_status(&disabled, &disabled.viewer_modules[0]),
            ViewerModuleRuntimeStatus::Disabled
        );
        panel.show_list(PluginsListResponse {
            plugins: vec![disabled],
            rollback_available: false,
        });
        assert!(panel
            .viewer_module_info("builtin:spatial-minimap", "minimap")
            .is_none());
        let disabled_summary = panel.viewer_modules_summary_text(&panel.plugins()[0]);
        assert!(disabled_summary.contains("Disabled"), "{disabled_summary}");
        assert!(!disabled_summary.contains("Fault:"), "{disabled_summary}");
    }

    /// A question left open is asked again, not found still open, whether the
    /// menu closes or shows another page.
    #[test]
    fn leaving_the_page_cancels_its_question() {
        let mut app = App::new();
        app.init_resource::<Time<Real>>()
            .init_resource::<PauseMenuState>()
            .init_resource::<TextEntry>()
            .add_plugins(PluginsPanelPlugin);
        let leave: [fn(&mut PauseMenuState); 2] = [PauseMenuState::resume, |menu| {
            menu.open_page(PauseScreen::Settings);
        }];
        for leave in leave {
            app.world_mut()
                .resource_mut::<PauseMenuState>()
                .open_page(PauseScreen::Plugins);
            let mut panel = ready(vec![]);
            panel.show_plan(plan(vec![node("github.com/o/app", "1.0.0")]));
            app.insert_resource(panel);
            app.update();
            assert!(app.world().resource::<PluginsPanel>().plan().is_some());

            leave(&mut app.world_mut().resource_mut::<PauseMenuState>());
            app.update();
            assert!(app.world().resource::<PluginsPanel>().plan().is_none());
        }
    }
}
