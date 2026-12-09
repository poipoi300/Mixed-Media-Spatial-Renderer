use std::collections::BTreeSet;

use serde_json::{json, Value};
use spatial_pca::PcaFrame;
use spatial_sdk::api::{
    structural_revision, ControlPanel, ControlValue, ControlValues, PanelLayoutHint,
};

const MODES: [(&str, &str); 3] = [
    ("pca_3d", "PCA 3D"),
    ("pick_components", "Pick PCs"),
    ("text_axes", "Text Axes"),
];
const SEARCH_MODES: [(&str, &str); 3] = [
    ("highlight", "Highlight"),
    ("filter", "Filter"),
    ("place", "Place"),
];
const AXES: [(&str, &str, &str); 3] = [("x", "X", "red"), ("y", "Y", "green"), ("z", "Z", "blue")];

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum Mode {
    Pca,
    Pick,
    Text,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum SearchMode {
    Highlight,
    Filter,
    Place,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) enum Axis {
    Pc(Option<usize>),
    Text { negative: String, positive: String },
}

pub(crate) struct Controls {
    pub mode: Mode,
    pub axes: [Axis; 3],
    pub scale: f64,
    pub query: String,
    pub search_mode: SearchMode,
    pub threshold: f32,
    pub top_k: usize,
    pub error: Option<String>,
}

pub(crate) fn read(values: &ControlValues, id: &str) -> String {
    values
        .get(id)
        .map(ControlValue::as_text)
        .unwrap_or_default()
}

fn read_legacy(values: &ControlValues, id: &str, legacy: &str) -> String {
    if values.contains_key(id) {
        read(values, id)
    } else {
        read(values, legacy)
    }
}

#[cfg(unix)]
pub(crate) fn roots(values: &ControlValues) -> Vec<String> {
    read(values, "roots")
        .lines()
        .map(str::trim)
        .filter(|root| !root.is_empty())
        .map(str::to_owned)
        .collect()
}

pub(crate) fn query(values: &ControlValues) -> String {
    read_legacy(values, "query", "search_query")
        .trim()
        .to_owned()
}

pub(crate) fn number(values: &ControlValues, id: &str, default: f64, min: f64, max: f64) -> f64 {
    values
        .get(id)
        .and_then(ControlValue::as_number)
        .filter(|value| value.is_finite())
        .map_or(default, |value| value.clamp(min, max))
}

impl Controls {
    pub fn read(values: &ControlValues, frame: Option<&PcaFrame>) -> Self {
        let mut error = None;
        let mode = match read_legacy(values, "mode", "layout").as_str() {
            "" | "pca_3d" => Mode::Pca,
            "pick_components" => Mode::Pick,
            "text_axes" => Mode::Text,
            other => {
                error = Some(format!("Unknown layout '{other}'."));
                Mode::Pca
            }
        };
        let search_mode = match read(values, "search_mode").as_str() {
            "" | "highlight" => SearchMode::Highlight,
            "filter" => SearchMode::Filter,
            "place" => SearchMode::Place,
            other => {
                error.get_or_insert_with(|| format!("Unknown search mode '{other}'."));
                SearchMode::Highlight
            }
        };
        let retained = frame.map_or(0, |frame| frame.explained_variance_ratio.len());
        let axes = std::array::from_fn(|axis| {
            let (letter, name, _) = AXES[axis];
            match mode {
                Mode::Pca => Axis::Pc((axis < retained).then_some(axis)),
                Mode::Pick => {
                    let selected =
                        read_legacy(values, &format!("pc_{letter}"), &format!("{letter}_pc"));
                    let index = selected
                        .parse::<usize>()
                        .ok()
                        .filter(|&index| index < retained)
                        .unwrap_or_else(|| {
                            if retained > 0 && !selected.is_empty() {
                                error.get_or_insert_with(|| {
                                    format!("Unavailable {name} component '{selected}'.")
                                });
                            }
                            axis.min(retained.saturating_sub(1))
                        });
                    Axis::Pc((retained > 0).then_some(index))
                }
                Mode::Text => {
                    let axis_id = format!("text_axis_{letter}");
                    let source = read_legacy(
                        values,
                        &format!("{axis_id}_source"),
                        &format!("{letter}_source"),
                    );
                    if let Some(index) = source
                        .strip_prefix("pc:")
                        .and_then(|index| index.parse::<usize>().ok())
                    {
                        if index < retained {
                            return Axis::Pc(Some(index));
                        }
                        if retained > 0 {
                            error.get_or_insert_with(|| {
                                format!("Unavailable {name} source '{source}'.")
                            });
                        }
                    } else if !matches!(source.as_str(), "" | "text") {
                        error.get_or_insert_with(|| {
                            format!("Unavailable {name} source '{source}'.")
                        });
                    }
                    Axis::Text {
                        negative: read_legacy(
                            values,
                            &format!("{axis_id}_neg"),
                            &format!("{letter}_neg"),
                        )
                        .trim()
                        .to_owned(),
                        positive: read_legacy(
                            values,
                            &format!("{axis_id}_pos"),
                            &format!("{letter}_pos"),
                        )
                        .trim()
                        .to_owned(),
                    }
                }
            }
        });
        let top_k_id = if values.contains_key("top_k") {
            "top_k"
        } else {
            "search_top_k"
        };
        if let Some(value) = values.get(top_k_id) {
            if !value.as_number().is_some_and(f64::is_finite) {
                error.get_or_insert_with(|| "Top matches must be a number.".to_owned());
            }
        }
        Self {
            mode,
            axes,
            scale: number(values, "scale", 1.0, 0.1, 10.0),
            query: query(values),
            search_mode,
            threshold: number(values, "threshold", 0.0, 0.0, 1.0) as f32,
            top_k: number(values, top_k_id, 25.0, 1.0, 500.0).round() as usize,
            error,
        }
    }

    pub fn text_axis_prompts(&self, values: &ControlValues, place: bool) -> [Vec<String>; 2] {
        let mut native = BTreeSet::new();
        let mut cosine = BTreeSet::new();
        for ((letter, _, _), axis) in
            AXES.into_iter()
                .zip(&self.axes)
                .take(if place { 2 } else { 3 })
        {
            let Axis::Text { negative, positive } = axis else {
                continue;
            };
            let source = read_legacy(
                values,
                &format!("text_axis_{letter}_source"),
                &format!("{letter}_source"),
            );
            if source.starts_with("pc:") {
                continue;
            }
            match (negative.is_empty(), positive.is_empty()) {
                (false, false) => cosine.extend([negative.clone(), positive.clone()]),
                (false, true) => {
                    native.insert(negative.clone());
                }
                (true, false) => {
                    native.insert(positive.clone());
                }
                (true, true) => {}
            }
        }
        [native.into_iter().collect(), cosine.into_iter().collect()]
    }

    pub fn projection_values(&self, values: &ControlValues) -> Vec<String> {
        let mut projection = Vec::new();
        for (letter, _, _) in AXES {
            match self.mode {
                Mode::Pca => break,
                Mode::Pick => projection.push(read_legacy(
                    values,
                    &format!("pc_{letter}"),
                    &format!("{letter}_pc"),
                )),
                Mode::Text => {
                    let read_axis = |part| {
                        read_legacy(
                            values,
                            &format!("text_axis_{letter}_{part}"),
                            &format!("{letter}_{part}"),
                        )
                    };
                    let source = read_axis("source");
                    if source.starts_with("pc:") {
                        projection.push(source);
                    } else {
                        projection.extend([
                            "text".into(),
                            read_axis("neg").trim().to_owned(),
                            read_axis("pos").trim().to_owned(),
                        ]);
                    }
                }
            }
        }
        projection
    }

    pub fn label(&self) -> &'static str {
        MODES[self.mode as usize].1
    }

    pub fn sections(
        &self,
        frame: Option<&PcaFrame>,
        hits: usize,
        best_hit: Option<&str>,
    ) -> Vec<Value> {
        let pcs = frame.map_or(&[][..], |frame| frame.explained_variance_ratio.as_slice());
        let mut widgets = vec![json!({
            "kind": "row", "id": "mode_row", "weights": [1.0, 0.0], "persist": "none",
            "children": [
                { "kind": "segmented", "id": "mode", "label": "Layout", "accent": "hardware",
                  "value": MODES[self.mode as usize].0, "options": options(&MODES),
                  "submits": true, "persist": "view" },
                { "kind": "button", "id": "refit", "label": "Refit PCA", "variant": "ghost",
                  "disabled": frame.is_none(), "icon": "refresh", "compact": true,
                  "submits": true, "persist": "none" }
            ]
        })];

        for ((letter, name, accent), axis) in AXES.into_iter().zip(&self.axes) {
            let component_options = |prefix: &str| -> Vec<Value> {
                pcs.iter()
                    .enumerate()
                    .map(|(i, ratio)| {
                        json!({
                            "value": format!("{prefix}{i}"),
                            "label": format!("PC{}", i + 1),
                            "detail": format!("{:.1}%", ratio * 100.0),
                        })
                    })
                    .collect()
            };
            let axis_id = format!("text_axis_{letter}");
            let (select, children) = match (self.mode, axis) {
                (Mode::Pca, _) => continue,
                (Mode::Pick, axis) => {
                    let current = match axis {
                        Axis::Pc(Some(index)) => index.to_string(),
                        _ => String::new(),
                    };
                    (
                        json!({
                            "kind": "select", "id": format!("pc_{letter}"), "label": format!("{name} component"),
                            "value": current, "options": component_options(""), "disabled": pcs.is_empty(),
                            "submits": true, "searchable": true, "compact": true, "persist": "view"
                        }),
                        Vec::new(),
                    )
                }
                (Mode::Text, axis) => {
                    let mut sources = options(&[("text", "Text")]);
                    sources.extend(component_options("pc:"));
                    let negative_id = format!("{axis_id}_neg");
                    let positive_id = format!("{axis_id}_pos");
                    let (value, children) = match axis {
                        Axis::Pc(Some(index)) => (format!("pc:{index}"), Vec::new()),
                        Axis::Text { negative, positive } => (
                            "text".into(),
                            vec![json!({
                                "kind": "row", "id": format!("{axis_id}_poles"),
                                "weights": [1.0, 0.0, 1.0], "persist": "none",
                                "children": [
                                    { "kind": "text", "id": negative_id, "label": format!("{name} negative"),
                                      "value": negative, "placeholder": "Negative pole", "prefix": "-",
                                      "submits": false, "submit_on_enter": true, "persist": "view" },
                                    { "kind": "local_action", "id": format!("{axis_id}_swap"),
                                      "label": format!("Swap {name} poles"), "icon": "swap", "persist": "none",
                                      "action": { "kind": "swap_values", "first": negative_id, "second": positive_id } },
                                    { "kind": "text", "id": positive_id, "label": format!("{name} positive"),
                                      "value": positive, "placeholder": "Positive pole", "prefix": "+",
                                      "submits": false, "submit_on_enter": true, "persist": "view" }
                                ]
                            })],
                        ),
                        Axis::Pc(None) => unreachable!("Text Axes selects a retained PC or text"),
                    };
                    (
                        json!({
                            "kind": "select", "id": format!("{axis_id}_source"),
                            "label": format!("{name} source"), "value": value, "options": sources,
                            "submits": true, "compact": true, "persist": "view"
                        }),
                        children,
                    )
                }
            };
            widgets.push(json!({
                "kind": "group", "id": format!("{letter}_axis"), "label": format!("{name} Axis"),
                "style": "card", "accent": accent, "header_widget": select, "children": children,
                "persist": "none"
            }));
        }
        let apply_axes = self.mode == Mode::Text
            && self
                .axes
                .iter()
                .any(|axis| matches!(axis, Axis::Text { .. }));
        if apply_axes {
            widgets.push(button("apply_axes", "Apply axes"));
        }
        widgets.push(slider(
            "scale",
            "Scale",
            self.scale,
            [0.1, 10.0, 0.1],
            "view",
        ));
        if !pcs.is_empty() {
            let tones = ["primary", "secondary", "tertiary"];
            let segments: Vec<_> = pcs
                .iter()
                .take(3)
                .enumerate()
                .map(|(i, ratio)| {
                    json!({
                        "label": format!("PC{} {:.1}%", i + 1, ratio * 100.0),
                        "fraction": ratio, "tone": tones[i]
                    })
                })
                .collect();
            widgets.push(json!({
                "kind": "meter", "id": "pca_basis_variance", "label": "PCA Top-3 Variance",
                "value_text": format!("{:.1}%", pcs.iter().take(3).sum::<f64>() * 100.0),
                "segments": segments, "style": "matrix", "persist": "none"
            }));
        }
        vec![
            json!({
                "id": "axes", "label": "Axes", "accent": "hardware",
                "submit_action": apply_axes.then_some("apply_axes"), "children": widgets
            }),
            {
                let mut section = self.search_section(hits);
                if let Some(detail) = best_hit {
                    section["children"].as_array_mut().expect("search controls").push(json!({
                        "kind": "info", "id": "search_match", "label": "Best unit match", "value": detail
                    }));
                }
                section
            },
        ]
    }

    pub fn search_section(&self, hits: usize) -> Value {
        json!({
            "id": "search", "label": "Semantic Search", "accent": "search",
            "badge": (!self.query.is_empty()).then(|| format!("{hits} hits")), "submit_action": "search_apply",
            "children": [
                { "kind": "row", "id": "search_row", "weights": [1.0, 0.0], "persist": "none",
                  "children": [
                    { "kind": "text", "id": "query", "label": "Query", "value": self.query,
                      "placeholder": "Describe a concept", "clearable": true, "submits": false, "submit_on_enter": true,
                      "persist": "none" },
                    button("search_apply", "Apply")
                  ] },
                { "kind": "segmented", "id": "search_mode", "label": "Search mode", "accent": "search",
                  "value": SEARCH_MODES[self.search_mode as usize].0, "options": options(&SEARCH_MODES),
                  "submits": true, "persist": "none" },
                slider("threshold", "Similarity threshold", f64::from(self.threshold), [0.0, 1.0, 0.01], "none"),
                slider("top_k", "Top K", self.top_k as f64, [1.0, 500.0, 1.0], "none")
            ]
        })
    }
}

fn options(entries: &[(&str, &str)]) -> Vec<Value> {
    entries
        .iter()
        .map(|(value, label)| json!({ "value": value, "label": label }))
        .collect()
}

fn button(id: &str, label: &str) -> Value {
    json!({ "kind": "button", "id": id, "label": label, "submits": true,
            "variant": "primary", "compact": true, "persist": "none" })
}

fn slider(id: &str, label: &str, value: f64, [min, max, step]: [f64; 3], persist: &str) -> Value {
    json!({ "kind": "slider", "id": id, "label": label, "value": value,
            "minimum": min, "maximum": max, "step": step, "submits": true,
            "editable": true, "meter_style": "matrix", "persist": persist })
}

/// Build the configuration panel for the host's plugin summary.
pub fn config_panel(settings: &ControlValues) -> ControlPanel {
    let device = read(settings, "device");
    let gpu_contention = read(settings, "gpu_contention");
    let auto_index = read(settings, "auto_index");
    let widgets: Vec<_> = serde_json::from_value(json!([{
        "kind": "sections", "id": "embedding_config",
        "sections": [{
            "id": "media_index", "label": "Media index",
            "children": [
                { "kind": "text", "id": "daemon_command", "label": "Daemon command",
                  "value": read(settings, "daemon_command"), "placeholder": "Connect to an existing daemon",
                  "detail": "Use media-index or a command with {socket} as a separate argument.", "persist": "none" },
                { "kind": "text", "id": "socket_path", "label": "Socket path",
                  "value": read(settings, "socket_path"), "placeholder": "Use the default socket",
                  "persist": "none" },
                { "kind": "select", "id": "device", "label": "Device",
                  "value": if device.is_empty() { "auto" } else { &device },
                  "options": options(&[("auto", "Auto"), ("cpu", "CPU"), ("gpu", "GPU")]), "persist": "none" },
                { "kind": "select", "id": "gpu_contention", "label": "When GPU memory is low",
                  "value": if gpu_contention.is_empty() { "wait" } else { &gpu_contention },
                  "options": options(&[("wait", "Wait"), ("cpu", "Use CPU"), ("borrow_viewer", "Ask viewer to lend")]), "persist": "none" },
                { "kind": "select", "id": "auto_index", "label": "Automatic indexing",
                  "value": if auto_index.is_empty() { "idle" } else { &auto_index },
                  "options": options(&[("idle", "When idle"), ("always", "Always"), ("off", "Off")]), "persist": "none" },
                slider("batch_time_ms", "Batch time (ms)", number(settings, "batch_time_ms", 2000.0, 50.0, 10_000.0),
                       [50.0, 10_000.0, 50.0], "none")
            ]
        }]
    }])).expect("embedding configuration panel is valid");
    ControlPanel {
        revision: structural_revision(&widgets),
        title: "Embeddings".into(),
        layout_hint: PanelLayoutHint::Wide,
        widgets,
        ..ControlPanel::default()
    }
}

#[cfg(unix)]
pub(crate) fn indexing_section(roots: &[(std::borrow::Cow<'_, str>, String)]) -> Option<Value> {
    (!roots.is_empty()).then(|| {
        json!({
            "id": "indexing", "label": "Media index",
            "children": roots.iter().enumerate().map(|(i, (root, status))| json!({
                "kind": "info", "id": format!("index_root_{i}"), "label": root, "value": status
            })).collect::<Vec<_>>()
        })
    })
}
