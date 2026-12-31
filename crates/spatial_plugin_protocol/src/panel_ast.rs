//! Lossless JSON-AST Schema v2 panel rewriter and multi-plugin composer.
//!
//! Rewriting operates on raw `serde_json::Value` trees so unknown future widget
//! kinds pass through intact. Every plugin-authored section id, widget id,
//! `submit_action`, `Group.header_widget`, and `SwapValues { first, second }`
//! reference is namespaced to `<alias>::<id>`. Any section containing deferred
//! (`submits: false`) widgets with no effective `submit_action` receives a
//! synthetic host Apply button `<alias>::__apply::<section_id>` so scopes never
//! collide across sections or plugins.

use std::collections::{BTreeMap, HashSet};

use serde_json::{json, Map, Value};
use spatial_api::{
    ControlPanel, ControlValue, ControlValues, ControlWidget, PanelLayoutHint, StatLine,
    WidgetAccent,
};
use thiserror::Error;

use crate::identity::{PluginAlias, RESERVED_HOST_PREFIX, WIDGET_NAMESPACE_SEP};

#[derive(Debug, Error, PartialEq, Eq)]
pub enum PanelAstError {
    #[error("plugin `{alias}` emitted a non-object section")]
    SectionNotObject { alias: String },
    #[error("plugin `{alias}` emitted an invalid local id `{id}`: {reason}")]
    InvalidLocalId {
        alias: String,
        id: String,
        reason: &'static str,
    },
    #[error("plugin `{alias}` nested a `sections` container inside a plugin section")]
    NestedSections { alias: String },
    #[error("duplicate composed widget or section id `{0}`")]
    DuplicateId(String),
    #[error("dangling reference `{target}` from `{source_id}` ({kind})")]
    DanglingReference {
        source_id: String,
        target: String,
        kind: &'static str,
    },
    #[error("failed to deserialize composed panel: {0}")]
    Deserialize(String),
}

/// Persistent status condition surfaced as a badge + accent + info row
/// (never as `section.error`, which the viewer treats as a submit rejection).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginSectionStatus {
    pub badge: String,
    pub accent: WidgetAccent,
    pub info_label: String,
    pub info_value: String,
}

/// One plugin's raw JSON `ControlSection`s handed to the composer.
#[derive(Debug, Clone)]
pub struct PluginSectionInput {
    pub alias: PluginAlias,
    pub sections: Vec<Value>,
    /// Rejection error ONLY when the current submit targeted this plugin's scope.
    pub submit_rejection: Option<(String, String)>,
    /// Persistent health/status condition (rendered as badge + info row, never `error`).
    pub status: Option<PluginSectionStatus>,
    /// Non-active plugin stats rendered as `Info` rows inside its first section.
    pub extra_stats: Vec<StatLine>,
}

/// Composed panel output: both raw lossless JSON (preserving unknown widget kinds)
/// and parsed `ControlPanel` ready for wire delivery.
#[derive(Debug, Clone)]
pub struct ComposedPanelResult {
    pub panel: ControlPanel,
    pub raw_sections_json: Vec<Value>,
    /// Synthetic apply button ids (`<alias>::__apply::<section_id>`) mapped to
    /// the plugin alias that owns them; the host commits these scopes locally
    /// without forwarding a plugin button activation.
    pub synthetic_apply_ids: BTreeMap<String, PluginAlias>,
}

const MAX_TOP_STATS: usize = 6;
const MAX_STAT_CHARS: usize = 30;

fn truncate_chars(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        text.to_owned()
    } else {
        let mut out: String = text.chars().take(max.saturating_sub(1)).collect();
        out.push('…');
        out
    }
}

fn validate_local_id(alias: &str, id: &str) -> Result<(), PanelAstError> {
    if id.is_empty() {
        return Err(PanelAstError::InvalidLocalId {
            alias: alias.to_owned(),
            id: id.to_owned(),
            reason: "id must not be empty",
        });
    }
    if id.contains(WIDGET_NAMESPACE_SEP) {
        return Err(PanelAstError::InvalidLocalId {
            alias: alias.to_owned(),
            id: id.to_owned(),
            reason: "local id must not contain `::`",
        });
    }
    if id.starts_with(RESERVED_HOST_PREFIX) {
        return Err(PanelAstError::InvalidLocalId {
            alias: alias.to_owned(),
            id: id.to_owned(),
            reason: "local id must not start with host-reserved prefix `__`",
        });
    }
    Ok(())
}

fn qualify(alias: &str, local: &str) -> String {
    format!("{alias}{WIDGET_NAMESPACE_SEP}{local}")
}

/// Rewrites one raw JSON `ControlSection` for `alias`, injecting a synthetic
/// Apply button `<alias>::__apply::<section_id>` if the section contains any
/// deferred (`submits: false`) widget lacking an effective `submit_action`.
pub fn namespace_section_json(
    alias: &PluginAlias,
    mut section: Value,
) -> Result<(Value, Option<String>), PanelAstError> {
    let alias_str = alias.as_str();
    let obj = section
        .as_object_mut()
        .ok_or_else(|| PanelAstError::SectionNotObject {
            alias: alias_str.to_owned(),
        })?;

    let local_section_id = obj
        .get("id")
        .and_then(Value::as_str)
        .ok_or_else(|| PanelAstError::InvalidLocalId {
            alias: alias_str.to_owned(),
            id: String::new(),
            reason: "section missing string `id`",
        })?
        .to_owned();
    validate_local_id(alias_str, &local_section_id)?;
    let qualified_section_id = qualify(alias_str, &local_section_id);
    obj.insert("id".to_owned(), Value::String(qualified_section_id));

    // Never allow a plugin to smuggle a raw `error` field directly; the host
    // applies rejection errors strictly on the targeted submit scope.
    obj.remove("error");

    let section_scope = match obj.get("submit_action").and_then(Value::as_str) {
        Some(local_action) => {
            validate_local_id(alias_str, local_action)?;
            let qualified = qualify(alias_str, local_action);
            obj.insert("submit_action".to_owned(), Value::String(qualified.clone()));
            Some(qualified)
        }
        None => None,
    };

    let mut needs_synthetic_scope = false;
    if let Some(children) = obj.get_mut("children").and_then(Value::as_array_mut) {
        for child in children.iter_mut() {
            rewrite_widget_json(
                alias_str,
                child,
                section_scope.as_deref(),
                &mut needs_synthetic_scope,
            )?;
        }
    }

    let synthetic_apply_id = if needs_synthetic_scope {
        let apply_id = format!(
            "{alias_str}{WIDGET_NAMESPACE_SEP}__apply{WIDGET_NAMESPACE_SEP}{local_section_id}"
        );
        if let Some(children) = obj.get_mut("children").and_then(Value::as_array_mut) {
            for child in children.iter_mut() {
                assign_missing_deferred_scope(child, section_scope.as_deref(), &apply_id);
            }
            children.push(json!({
                "kind": "button",
                "id": apply_id,
                "label": "Apply",
                "variant": "primary",
                "compact": true,
                "submits": true
            }));
        }
        Some(apply_id)
    } else {
        None
    };

    Ok((section, synthetic_apply_id))
}

fn rewrite_widget_json(
    alias: &str,
    widget: &mut Value,
    inherited_scope: Option<&str>,
    needs_synthetic_scope: &mut bool,
) -> Result<(), PanelAstError> {
    let Some(obj) = widget.as_object_mut() else {
        return Ok(());
    };
    let kind = obj
        .get("kind")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    if kind == "sections" {
        return Err(PanelAstError::NestedSections {
            alias: alias.to_owned(),
        });
    }

    if let Some(local_id) = obj.get("id").and_then(Value::as_str).map(str::to_owned) {
        validate_local_id(alias, &local_id)?;
        obj.insert("id".to_owned(), Value::String(qualify(alias, &local_id)));
    }

    let own_scope = match obj.get("submit_action").and_then(Value::as_str) {
        Some(local_action) => {
            validate_local_id(alias, local_action)?;
            let qualified = qualify(alias, local_action);
            obj.insert("submit_action".to_owned(), Value::String(qualified.clone()));
            Some(qualified)
        }
        None => None,
    };
    let effective_scope = own_scope.as_deref().or(inherited_scope);

    // Check whether an interactive control is deferred without an effective scope.
    let is_value_control = matches!(
        kind.as_str(),
        "select" | "segmented" | "slider" | "text" | "toggle"
    );
    if is_value_control {
        let submits = obj.get("submits").and_then(Value::as_bool).unwrap_or(true);
        if !submits && effective_scope.is_none() {
            *needs_synthetic_scope = true;
        }
    }

    if kind == "local_action" {
        if let Some(action) = obj.get_mut("action").and_then(Value::as_object_mut) {
            if action.get("kind").and_then(Value::as_str) == Some("swap_values") {
                for field in ["first", "second"] {
                    if let Some(local_target) =
                        action.get(field).and_then(Value::as_str).map(str::to_owned)
                    {
                        validate_local_id(alias, &local_target)?;
                        action.insert(
                            field.to_owned(),
                            Value::String(qualify(alias, &local_target)),
                        );
                    }
                }
            }
        }
    }

    if let Some(header) = obj.get_mut("header_widget") {
        if !header.is_null() {
            rewrite_widget_json(alias, header, effective_scope, needs_synthetic_scope)?;
        }
    }

    if let Some(children) = obj.get_mut("children").and_then(Value::as_array_mut) {
        for child in children.iter_mut() {
            rewrite_widget_json(alias, child, effective_scope, needs_synthetic_scope)?;
        }
    }
    Ok(())
}

fn assign_missing_deferred_scope(
    widget: &mut Value,
    inherited_scope: Option<&str>,
    synthetic_apply_id: &str,
) {
    let Some(obj) = widget.as_object_mut() else {
        return;
    };
    let kind = obj
        .get("kind")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let own_scope = obj
        .get("submit_action")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let effective_scope = own_scope.as_deref().or(inherited_scope);

    let is_value_control = matches!(
        kind.as_str(),
        "select" | "segmented" | "slider" | "text" | "toggle"
    );
    if is_value_control
        && !obj.get("submits").and_then(Value::as_bool).unwrap_or(true)
        && effective_scope.is_none()
    {
        obj.insert(
            "submit_action".to_owned(),
            Value::String(synthetic_apply_id.to_owned()),
        );
    }

    if let Some(header) = obj.get_mut("header_widget") {
        if !header.is_null() {
            assign_missing_deferred_scope(header, effective_scope, synthetic_apply_id);
        }
    }
    if let Some(children) = obj.get_mut("children").and_then(Value::as_array_mut) {
        for child in children.iter_mut() {
            assign_missing_deferred_scope(child, effective_scope, synthetic_apply_id);
        }
    }
}

/// Composes host top-level controls (e.g. active layout selector) and all
/// plugin sections into one validated Schema v2 `ControlPanel`.
#[allow(clippy::too_many_arguments)]
pub fn compose_plugin_sections(
    title: String,
    summary: String,
    layout_hint: PanelLayoutHint,
    active_layout_stats: Vec<StatLine>,
    host_prefix_widgets: Vec<ControlWidget>,
    plugin_inputs: Vec<PluginSectionInput>,
    panel_error: Option<String>,
    clear_drafts: bool,
) -> Result<ComposedPanelResult, PanelAstError> {
    let mut raw_sections = Vec::new();
    let mut synthetic_apply_ids = BTreeMap::new();

    for input in plugin_inputs {
        let mut sections = input.sections;
        if sections.is_empty() && (input.status.is_some() || !input.extra_stats.is_empty()) {
            sections.push(json!({
                "id": "status",
                "label": input.alias.as_str(),
                "children": []
            }));
        }
        for (idx, raw_section) in sections.into_iter().enumerate() {
            let (mut rewritten, maybe_apply) = namespace_section_json(&input.alias, raw_section)?;
            if let Some(apply_id) = maybe_apply {
                synthetic_apply_ids.insert(apply_id, input.alias.clone());
            }
            if let Some(obj) = rewritten.as_object_mut() {
                let sec_id = obj
                    .get("id")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned();
                // Apply submit rejection ONLY to the targeted section.
                if let Some((ref target_sec_id, ref err_msg)) = input.submit_rejection {
                    if *target_sec_id == sec_id || *target_sec_id == "*" {
                        obj.insert("error".to_owned(), Value::String(err_msg.clone()));
                    }
                }
                if idx == 0 {
                    if let Some(ref status) = input.status {
                        obj.insert("badge".to_owned(), Value::String(status.badge.clone()));
                        obj.insert(
                            "accent".to_owned(),
                            Value::String(status.accent.as_wire_str().to_owned()),
                        );
                        ensure_children_array(obj).insert(
                            0,
                            json!({
                                "kind": "info",
                                "id": format!("{}::__status", input.alias),
                                "label": status.info_label,
                                "value": status.info_value,
                                "accent": status.accent.as_wire_str()
                            }),
                        );
                    }
                    if !input.extra_stats.is_empty() {
                        let children = ensure_children_array(obj);
                        for (stat_idx, stat) in input.extra_stats.iter().enumerate() {
                            children.push(json!({
                                "kind": "info",
                                "id": format!("{}::__stat_{stat_idx}", input.alias),
                                "label": stat.label,
                                "value": stat.value
                            }));
                        }
                    }
                }
            }
            raw_sections.push(rewritten);
        }
    }

    // Validate duplicate ids and dangling references across raw JSON sections.
    validate_composed_sections(&host_prefix_widgets, &raw_sections)?;

    let mut widgets = host_prefix_widgets;
    if !raw_sections.is_empty() {
        let sections_val = Value::Array(raw_sections.clone());
        let parsed_sections: Vec<spatial_api::ControlSection> =
            serde_json::from_value(sections_val)
                .map_err(|err| PanelAstError::Deserialize(err.to_string()))?;
        widgets.push(ControlWidget::Sections {
            id: "__host_sections".to_owned(),
            sections: parsed_sections,
        });
    }

    let capped_stats: Vec<StatLine> = active_layout_stats
        .into_iter()
        .take(MAX_TOP_STATS)
        .map(|stat| StatLine {
            label: truncate_chars(&stat.label, MAX_STAT_CHARS),
            value: truncate_chars(&stat.value, MAX_STAT_CHARS),
        })
        .collect();

    let revision = spatial_api::structural_revision(&widgets);
    let panel = ControlPanel {
        revision,
        title,
        summary,
        layout_hint,
        stats: capped_stats,
        error: panel_error,
        clear_drafts,
        theme: None, // Themes stay owned by the viewer.
        withheld: Default::default(),
        widgets,
    };

    Ok(ComposedPanelResult {
        panel,
        raw_sections_json: raw_sections,
        synthetic_apply_ids,
    })
}

fn ensure_children_array(obj: &mut Map<String, Value>) -> &mut Vec<Value> {
    if !obj.get("children").is_some_and(Value::is_array) {
        obj.insert("children".to_owned(), Value::Array(Vec::new()));
    }
    obj.get_mut("children")
        .and_then(Value::as_array_mut)
        .expect("children array ensured")
}

fn validate_composed_sections(
    host_widgets: &[ControlWidget],
    raw_sections: &[Value],
) -> Result<(), PanelAstError> {
    let mut seen_ids = HashSet::new();
    let mut known_buttons = HashSet::new();
    let mut known_value_controls = HashSet::new();
    let mut submit_refs: Vec<(String, String)> = Vec::new();
    let mut swap_refs: Vec<(String, String)> = Vec::new();

    // Seed with host widgets.
    let tmp_panel = ControlPanel {
        widgets: host_widgets.to_vec(),
        ..ControlPanel::default()
    };
    for (widget, _) in tmp_panel.walk() {
        let id = widget.id();
        if !id.is_empty() && !seen_ids.insert(id.to_owned()) {
            return Err(PanelAstError::DuplicateId(id.to_owned()));
        }
        if matches!(widget, ControlWidget::Button { .. }) {
            known_buttons.insert(id.to_owned());
        }
        if widget.value().is_some() {
            known_value_controls.insert(id.to_owned());
        }
    }

    for section in raw_sections {
        let Some(obj) = section.as_object() else {
            continue;
        };
        let sec_id = obj
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        if !sec_id.is_empty() && !seen_ids.insert(sec_id.clone()) {
            return Err(PanelAstError::DuplicateId(sec_id));
        }
        if let Some(action) = obj.get("submit_action").and_then(Value::as_str) {
            submit_refs.push((sec_id.clone(), action.to_owned()));
        }
        if let Some(children) = obj.get("children").and_then(Value::as_array) {
            for child in children {
                collect_json_refs(
                    child,
                    &mut seen_ids,
                    &mut known_buttons,
                    &mut known_value_controls,
                    &mut submit_refs,
                    &mut swap_refs,
                )?;
            }
        }
    }

    for (source_id, target) in submit_refs {
        if !known_buttons.contains(&target) {
            return Err(PanelAstError::DanglingReference {
                source_id,
                target,
                kind: "submit_action",
            });
        }
    }
    for (source_id, target) in swap_refs {
        if !known_value_controls.contains(&target) {
            return Err(PanelAstError::DanglingReference {
                source_id,
                target,
                kind: "swap_values",
            });
        }
    }
    Ok(())
}

fn collect_json_refs(
    widget: &Value,
    seen_ids: &mut HashSet<String>,
    known_buttons: &mut HashSet<String>,
    known_value_controls: &mut HashSet<String>,
    submit_refs: &mut Vec<(String, String)>,
    swap_refs: &mut Vec<(String, String)>,
) -> Result<(), PanelAstError> {
    let Some(obj) = widget.as_object() else {
        return Ok(());
    };
    let kind = obj.get("kind").and_then(Value::as_str).unwrap_or_default();
    let id = obj
        .get("id")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    if !id.is_empty() && !seen_ids.insert(id.clone()) {
        return Err(PanelAstError::DuplicateId(id));
    }
    if kind == "button" {
        known_buttons.insert(id.clone());
    }
    if matches!(kind, "select" | "segmented" | "slider" | "text" | "toggle") {
        known_value_controls.insert(id.clone());
    }
    if let Some(action) = obj.get("submit_action").and_then(Value::as_str) {
        submit_refs.push((id.clone(), action.to_owned()));
    }
    if kind == "local_action" {
        if let Some(action) = obj.get("action").and_then(Value::as_object) {
            if action.get("kind").and_then(Value::as_str) == Some("swap_values") {
                for field in ["first", "second"] {
                    if let Some(target) = action.get(field).and_then(Value::as_str) {
                        swap_refs.push((id.clone(), target.to_owned()));
                    }
                }
            }
        }
    }
    if let Some(header) = obj.get("header_widget") {
        if !header.is_null() {
            collect_json_refs(
                header,
                seen_ids,
                known_buttons,
                known_value_controls,
                submit_refs,
                swap_refs,
            )?;
        }
    }
    if let Some(children) = obj.get("children").and_then(Value::as_array) {
        for child in children {
            collect_json_refs(
                child,
                seen_ids,
                known_buttons,
                known_value_controls,
                submit_refs,
                swap_refs,
            )?;
        }
    }
    Ok(())
}

/// Extracts controls belonging to `alias` and strips the `<alias>::` prefix.
/// Synthetic `__apply::...` activations are NOT forwarded as plugin activations.
pub fn strip_plugin_controls(
    alias: &PluginAlias,
    values: &ControlValues,
    activated: Option<&str>,
) -> (ControlValues, Option<String>) {
    let prefix = format!("{}{WIDGET_NAMESPACE_SEP}", alias.as_str());
    let mut stripped: ControlValues = BTreeMap::new();
    for (key, value) in values {
        if let Some(local) = key.strip_prefix(&prefix) {
            if !local.starts_with(RESERVED_HOST_PREFIX) {
                stripped.insert(local.to_owned(), value.clone());
            }
        }
    }
    let stripped_activated = activated
        .and_then(|id| id.strip_prefix(&prefix))
        .filter(|local| !local.starts_with(RESERVED_HOST_PREFIX))
        .map(str::to_owned);
    (stripped, stripped_activated)
}

/// Resolves an unprefixed CLI `--control k=v` override when unambiguous against
/// the active layout alias.
pub fn resolve_cli_control_key(raw_key: &str, active_layout_alias: &PluginAlias) -> String {
    if raw_key.contains(WIDGET_NAMESPACE_SEP) {
        raw_key.to_owned()
    } else {
        qualify(active_layout_alias.as_str(), raw_key)
    }
}

/// Extracts `persist == View` control values from a composed panel for `ViewKeyInput`.
pub fn extract_view_persist_values(
    panel: &ControlPanel,
    accepted_values: &ControlValues,
    active_layout_alias: &PluginAlias,
) -> ControlValues {
    let layout_prefix = format!("{}{WIDGET_NAMESPACE_SEP}", active_layout_alias.as_str());
    let mut out = BTreeMap::new();
    for (widget, _) in panel.walk() {
        let id = widget.id();
        if id.is_empty() {
            continue;
        }
        let persist = widget.own_persist();
        let include = match persist {
            spatial_api::ControlPersist::View => true,
            spatial_api::ControlPersist::Auto => {
                // Default rule: layout controls that aren't buttons/info default to View.
                id.starts_with(&layout_prefix) && widget.value().is_some()
            }
            spatial_api::ControlPersist::Session
            | spatial_api::ControlPersist::None
            | spatial_api::ControlPersist::Unknown => false,
        };
        if include {
            if let Some(val) = accepted_values.get(id).cloned().or_else(|| widget.value()) {
                out.insert(id.to_owned(), val);
            }
        }
    }
    out
}

/// Convenience helper for converting a single control value map cleanly.
pub fn qualify_control_values(alias: &PluginAlias, local: &ControlValues) -> ControlValues {
    local
        .iter()
        .map(|(k, v)| (qualify(alias.as_str(), k), v.clone()))
        .collect::<BTreeMap<String, ControlValue>>()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rewrites_nested_header_widget_swap_values_and_preserves_unknown_kinds() {
        let alias = PluginAlias::new("emb").unwrap();
        let section = json!({
            "id": "axes",
            "label": "Axes",
            "submit_action": "apply",
            "children": [
                {
                    "kind": "group",
                    "id": "x_card",
                    "label": "X",
                    "header_widget": {
                        "kind": "select",
                        "id": "x_src",
                        "label": "Source",
                        "value": "text",
                        "options": [{"value": "text", "label": "Text"}]
                    },
                    "children": [
                        {
                            "kind": "row",
                            "id": "x_row",
                            "children": [
                                {"kind": "text", "id": "x_neg", "label": "Neg", "value": "", "submits": false},
                                {"kind": "local_action", "id": "x_swap", "icon": "swap", "action": {"kind": "swap_values", "first": "x_neg", "second": "x_pos"}},
                                {"kind": "text", "id": "x_pos", "label": "Pos", "value": "", "submits": false}
                            ]
                        }
                    ]
                },
                {"kind": "future_widget_v3", "id": "mystery", "extra": 42},
                {"kind": "button", "id": "apply", "label": "Apply"}
            ]
        });

        let composed = compose_plugin_sections(
            "View".to_owned(),
            "Summary".to_owned(),
            PanelLayoutHint::Wide,
            vec![],
            vec![],
            vec![PluginSectionInput {
                alias: alias.clone(),
                sections: vec![section],
                submit_rejection: None,
                status: None,
                extra_stats: vec![],
            }],
            None,
            false,
        )
        .unwrap();

        // Unknown widget survives untouched in raw JSON with rewritten id.
        let raw_children = composed.raw_sections_json[0]["children"]
            .as_array()
            .unwrap();
        assert_eq!(raw_children[1]["kind"], "future_widget_v3");
        assert_eq!(raw_children[1]["id"], "emb::mystery");
        assert_eq!(raw_children[1]["extra"], 42);

        // Header widget and SwapValues references are rewritten.
        assert!(composed.panel.find("emb::x_src").is_some());
        let Some(ControlWidget::LocalAction { action, .. }) = composed.panel.find("emb::x_swap")
        else {
            panic!("expected local_action");
        };
        assert_eq!(
            action,
            &spatial_api::LocalActionKind::SwapValues {
                first: "emb::x_neg".to_owned(),
                second: "emb::x_pos".to_owned()
            }
        );
    }

    #[test]
    fn injects_distinct_synthetic_apply_scopes_for_two_sections_and_isolates_status() {
        let a = PluginAlias::new("plug_a").unwrap();
        let b = PluginAlias::new("plug_b").unwrap();

        let composed = compose_plugin_sections(
            "View".to_owned(),
            "Summary".to_owned(),
            PanelLayoutHint::Standard,
            vec![],
            vec![],
            vec![
                PluginSectionInput {
                    alias: a.clone(),
                    sections: vec![
                        json!({
                            "id": "s1",
                            "label": "One",
                            "children": [
                                {"kind": "text", "id": "q1", "label": "Q1", "value": "", "submits": false}
                            ]
                        }),
                        json!({
                            "id": "s2",
                            "label": "Two",
                            "children": [
                                {"kind": "text", "id": "q2", "label": "Q2", "value": "", "submits": false}
                            ]
                        }),
                    ],
                    submit_rejection: None,
                    status: Some(PluginSectionStatus {
                        badge: "Crashed".to_owned(),
                        accent: WidgetAccent::Hardware,
                        info_label: "Status".to_owned(),
                        info_value: "Exited with code 1".to_owned(),
                    }),
                    extra_stats: vec![],
                },
                PluginSectionInput {
                    alias: b.clone(),
                    sections: vec![json!({
                        "id": "main",
                        "label": "B",
                        "children": [
                            {"kind": "text", "id": "term", "label": "Term", "value": "cat", "submits": false}
                        ]
                    })],
                    submit_rejection: None,
                    status: None,
                    extra_stats: vec![],
                },
            ],
            None,
            false,
        )
        .unwrap();

        assert_eq!(
            composed.panel.submit_action_for("plug_a::q1"),
            Some("plug_a::__apply::s1")
        );
        assert_eq!(
            composed.panel.submit_action_for("plug_a::q2"),
            Some("plug_a::__apply::s2")
        );
        assert_eq!(
            composed.panel.submit_action_for("plug_b::term"),
            Some("plug_b::__apply::main")
        );
        // Persistent crash status on plug_a MUST NOT trigger panel.rejection()!
        assert_eq!(composed.panel.rejection(), None);
        assert!(composed.panel.find("plug_a::__status").is_some());

        // Synthetic apply activation is never forwarded to plugin_b.
        let mut submitted = ControlValues::new();
        submitted.insert(
            "plug_b::term".to_owned(),
            ControlValue::Text("dog".to_owned()),
        );
        let (vals, act) = strip_plugin_controls(&b, &submitted, Some("plug_b::__apply::main"));
        assert_eq!(
            vals.get("term"),
            Some(&ControlValue::Text("dog".to_owned()))
        );
        assert_eq!(act, None);
    }

    #[test]
    fn rejects_reserved_prefixes_colons_and_dangling_references() {
        let alias = PluginAlias::new("demo").unwrap();
        let bad_prefix = json!({"id": "__bad", "label": "Bad", "children": []});
        assert!(matches!(
            namespace_section_json(&alias, bad_prefix),
            Err(PanelAstError::InvalidLocalId { .. })
        ));

        let bad_colon = json!({"id": "a::b", "label": "Bad", "children": []});
        assert!(matches!(
            namespace_section_json(&alias, bad_colon),
            Err(PanelAstError::InvalidLocalId { .. })
        ));

        let dangling = json!({
            "id": "sec",
            "label": "Sec",
            "submit_action": "missing_btn",
            "children": []
        });
        let err = compose_plugin_sections(
            "View".to_owned(),
            String::new(),
            PanelLayoutHint::Compact,
            vec![],
            vec![],
            vec![PluginSectionInput {
                alias,
                sections: vec![dangling],
                submit_rejection: None,
                status: None,
                extra_stats: vec![],
            }],
            None,
            false,
        )
        .unwrap_err();
        assert!(matches!(
            err,
            PanelAstError::DanglingReference {
                kind: "submit_action",
                ..
            }
        ));
    }
}
