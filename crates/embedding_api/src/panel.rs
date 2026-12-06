//! Interpret submitted controls and describe the controls available for a fitted layout.

use spatial_api::{
    structural_revision, ButtonVariant, ControlOption, ControlPanel, ControlSection, ControlValue,
    ControlValues, ControlWidget, GroupStyle, LocalActionKind, MeterDisplayStyle, MeterSegment,
    MeterTone, PanelLayoutHint, StatLine, WidgetAccent,
};
use spatial_pca::PcaFrame;

const AXES: [(&str, &str, WidgetAccent); 3] = [
    ("x", "X", WidgetAccent::Red),
    ("y", "Y", WidgetAccent::Green),
    ("z", "Z", WidgetAccent::Blue),
];
const LAYOUTS: [(&str, &str); 3] = [
    ("pca_3d", "PCA 3D"),
    ("pick_components", "Pick components"),
    ("text_axes", "Text axes"),
];
const LAYOUTS_V2: [(&str, &str); 3] = [
    ("pca_3d", "PCA 3D"),
    ("pick_components", "Pick PCs"),
    ("text_axes", "Text Axes"),
];
const SEARCH_MODES: [(&str, &str); 3] = [
    ("highlight", "Highlight"),
    ("filter", "Filter"),
    ("place", "Place"),
];
pub const REFIT_PCA: &str = "refit_pca";

const DEFAULT_TOP_K: usize = 25;
const MAX_TOP_K: usize = 500;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Layout {
    Pca3d,
    Components,
    TextAxes,
}

impl Layout {
    fn option(self) -> (&'static str, &'static str) {
        match self {
            Self::Pca3d => LAYOUTS[0],
            Self::Components => LAYOUTS[1],
            Self::TextAxes => LAYOUTS[2],
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum SearchMode {
    Highlight,
    Filter,
    Place,
}

impl SearchMode {
    fn id(self) -> &'static str {
        match self {
            Self::Highlight => SEARCH_MODES[0].0,
            Self::Filter => SEARCH_MODES[1].0,
            Self::Place => SEARCH_MODES[2].0,
        }
    }
}

pub enum Axis {
    Pc(Option<usize>),
    Text { negative: String, positive: String },
}

pub struct Controls {
    pub layout: Layout,
    pub axes: [Axis; 3],
    pub query: String,
    pub search_mode: SearchMode,
    pub top_k: usize,
    pub error: Option<String>,
}

impl Controls {
    pub fn from_values(values: &ControlValues, frame: Option<&PcaFrame>) -> Self {
        let mut error = None;
        let read = |id: &str| {
            values
                .get(id)
                .map(ControlValue::as_text)
                .unwrap_or_default()
        };
        let layout = match read("layout").as_str() {
            "" | "pca_3d" => Layout::Pca3d,
            "pick_components" => Layout::Components,
            "text_axes" => Layout::TextAxes,
            other => {
                error = Some(format!("Unknown layout '{other}'."));
                Layout::Pca3d
            }
        };
        let search_mode = match read("search_mode").as_str() {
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
            let (prefix, name, _) = AXES[axis];
            match layout {
                Layout::Pca3d => Axis::Pc((axis < retained).then_some(axis)),
                Layout::Components => {
                    let selected = read(&format!("{prefix}_pc"));
                    let index = selected
                        .parse::<usize>()
                        .ok()
                        .filter(|&index| index < retained)
                        .unwrap_or_else(|| {
                            if !selected.is_empty() {
                                error.get_or_insert_with(|| {
                                    format!("Unavailable {name} component '{selected}'.")
                                });
                            }
                            axis.min(retained.saturating_sub(1))
                        });
                    Axis::Pc((retained > 0).then_some(index))
                }
                Layout::TextAxes => {
                    let source = read(&format!("{prefix}_source"));
                    if let Some(index) = source
                        .strip_prefix("pc:")
                        .and_then(|index| index.parse::<usize>().ok())
                        .filter(|&index| index < retained)
                    {
                        Axis::Pc(Some(index))
                    } else {
                        if !matches!(source.as_str(), "" | "text") {
                            error.get_or_insert_with(|| {
                                format!("Unavailable {name} source '{source}'.")
                            });
                        }
                        Axis::Text {
                            negative: read(&format!("{prefix}_neg")).trim().to_owned(),
                            positive: read(&format!("{prefix}_pos")).trim().to_owned(),
                        }
                    }
                }
            }
        });
        let top_k = values.get("search_top_k").map_or(DEFAULT_TOP_K, |value| {
            match value.as_number().filter(|value| value.is_finite()) {
                Some(value) => value.round().clamp(1.0, MAX_TOP_K as f64) as usize,
                None => {
                    error.get_or_insert_with(|| "Top matches must be a number.".to_owned());
                    DEFAULT_TOP_K
                }
            }
        });
        Self {
            layout,
            axes,
            query: read("search_query").trim().to_owned(),
            search_mode,
            top_k,
            error,
        }
    }

    pub fn panel_for_capabilities(
        &self,
        frame: Option<&PcaFrame>,
        shown: usize,
        total: usize,
        panel_v2: bool,
    ) -> ControlPanel {
        if panel_v2 {
            self.panel_v2(frame, shown, total)
        } else {
            self.panel_v1(frame, shown, total)
        }
    }

    fn panel_v1(&self, frame: Option<&PcaFrame>, shown: usize, total: usize) -> ControlPanel {
        let (layout_id, layout_label) = self.layout.option();
        let mut widgets = vec![select("layout", "Layout", layout_id, options(LAYOUTS))];

        let pcs = frame.map_or(&[][..], |frame| frame.explained_variance_ratio.as_slice());
        if self.layout == Layout::Components {
            let components: Vec<_> = pcs
                .iter()
                .enumerate()
                .map(|(index, &ratio)| option(index.to_string(), pc_label(index, ratio)))
                .collect();
            for ((prefix, name, _), axis) in AXES.into_iter().zip(&self.axes) {
                let value = match axis {
                    Axis::Pc(Some(index)) => index.to_string(),
                    _ => String::new(),
                };
                widgets.push(select(
                    format!("{prefix}_pc"),
                    name,
                    value,
                    components.clone(),
                ));
            }
        }
        if self.layout == Layout::TextAxes {
            let mut sources = vec![option("text", "Text")];
            sources.extend(
                pcs.iter()
                    .enumerate()
                    .map(|(index, &ratio)| option(format!("pc:{index}"), pc_label(index, ratio))),
            );
            for ((prefix, name, _), axis) in AXES.into_iter().zip(&self.axes) {
                let mut fields = Vec::new();
                let value = match axis {
                    Axis::Text { negative, positive } => {
                        fields.push(text(
                            format!("{prefix}_neg"),
                            format!("{name} negative"),
                            negative,
                        ));
                        fields.push(text(
                            format!("{prefix}_pos"),
                            format!("{name} positive"),
                            positive,
                        ));
                        "text".to_owned()
                    }
                    Axis::Pc(Some(index)) => format!("pc:{index}"),
                    Axis::Pc(None) => unreachable!("a selected PC in text layout is retained"),
                };
                widgets.push(select(
                    format!("{prefix}_source"),
                    format!("{name} source"),
                    value,
                    sources.clone(),
                ));
                widgets.extend(fields);
            }
            if self
                .axes
                .iter()
                .any(|axis| matches!(axis, Axis::Text { .. }))
            {
                widgets.push(button("apply_axes", "Apply axes"));
            }
        }

        widgets.extend([
            ControlWidget::Button {
                id: REFIT_PCA.to_owned(),
                label: "Refit PCA".to_owned(),
                detail: None,
                disabled: frame.is_none(),
                submits: true,
                variant: ButtonVariant::Secondary,
                icon: None,
                compact: false,
            },
            text("search_query", "Search", &self.query),
            select(
                "search_mode",
                "Search mode",
                self.search_mode.id(),
                options(SEARCH_MODES),
            ),
            ControlWidget::Slider {
                id: "search_top_k".to_owned(),
                label: "Top matches".to_owned(),
                detail: None,
                value: self.top_k as f64,
                minimum: 1.0,
                maximum: MAX_TOP_K as f64,
                step: 1.0,
                disabled: false,
                submits: true,
                unit: None,
                editable: false,
                submit_action: None,
                meter_style: None,
                persist: Default::default(),
            },
            button("search_apply", "Apply search"),
        ]);

        ControlPanel {
            revision: structural_revision(&widgets),
            title: "Embeddings".to_owned(),
            summary: format!("{layout_label}  {shown} pts"),
            layout_hint: PanelLayoutHint::Standard,
            stats: vec![StatLine {
                label: "shown".to_owned(),
                value: format!("{shown} / {total}"),
            }],
            error: self.error.clone(),
            clear_drafts: false,
            theme: None,
            widgets,
        }
    }

    fn panel_v2(&self, frame: Option<&PcaFrame>, shown: usize, total: usize) -> ControlPanel {
        let (layout_id, layout_label) = self.layout.option();
        let pcs = frame.map_or(&[][..], |frame| frame.explained_variance_ratio.as_slice());

        let mut axes_children = vec![ControlWidget::Row {
            id: "mode_row".to_owned(),
            weights: vec![1.0, 0.0],
            children: vec![
                ControlWidget::Segmented {
                    id: "layout".to_owned(),
                    label: "Layout".to_owned(),
                    detail: None,
                    value: layout_id.to_owned(),
                    options: options(LAYOUTS_V2),
                    disabled: false,
                    submits: true,
                    accent: WidgetAccent::Hardware,
                    submit_action: None,
                    persist: Default::default(),
                },
                ControlWidget::Button {
                    id: REFIT_PCA.to_owned(),
                    label: "Refit PCA".to_owned(),
                    detail: None,
                    disabled: frame.is_none(),
                    submits: true,
                    variant: ButtonVariant::Ghost,
                    icon: Some("refresh".to_owned()),
                    compact: true,
                },
            ],
        }];

        if self.layout == Layout::Components {
            let components = pc_options(pcs, "");
            for ((prefix, name, accent), axis) in AXES.into_iter().zip(&self.axes) {
                let value = match axis {
                    Axis::Pc(Some(index)) => index.to_string(),
                    _ => String::new(),
                };
                axes_children.push(axis_card(
                    prefix,
                    name,
                    accent,
                    ControlWidget::Select {
                        id: format!("{prefix}_pc"),
                        label: format!("{name} component"),
                        detail: None,
                        value,
                        disabled: components.is_empty(),
                        options: components.clone(),
                        submits: true,
                        searchable: true,
                        compact: true,
                        placeholder: None,
                        submit_action: None,
                        persist: Default::default(),
                    },
                    Vec::new(),
                ));
            }
        }

        if self.layout == Layout::TextAxes {
            let mut sources = vec![option("text", "Text")];
            sources.extend(pc_options(pcs, "pc:"));
            for ((prefix, name, accent), axis) in AXES.into_iter().zip(&self.axes) {
                let (source_value, children) = match axis {
                    Axis::Text { negative, positive } => (
                        "text".to_owned(),
                        vec![ControlWidget::Row {
                            id: format!("{prefix}_poles"),
                            weights: vec![1.0, 0.0, 1.0],
                            children: vec![
                                ControlWidget::Text {
                                    id: format!("{prefix}_neg"),
                                    label: format!("{name} negative"),
                                    detail: None,
                                    value: negative.clone(),
                                    disabled: false,
                                    submits: false,
                                    placeholder: Some("Negative pole".to_owned()),
                                    prefix: Some("-".to_owned()),
                                    clearable: false,
                                    submit_on_enter: true,
                                    submit_action: None,
                                    persist: Default::default(),
                                },
                                ControlWidget::LocalAction {
                                    id: format!("{prefix}_swap"),
                                    label: format!("Swap {name} poles"),
                                    icon: Some("swap".to_owned()),
                                    action: LocalActionKind::SwapValues {
                                        first: format!("{prefix}_neg"),
                                        second: format!("{prefix}_pos"),
                                    },
                                    disabled: false,
                                },
                                ControlWidget::Text {
                                    id: format!("{prefix}_pos"),
                                    label: format!("{name} positive"),
                                    detail: None,
                                    value: positive.clone(),
                                    disabled: false,
                                    submits: false,
                                    placeholder: Some("Positive pole".to_owned()),
                                    prefix: Some("+".to_owned()),
                                    clearable: false,
                                    submit_on_enter: true,
                                    submit_action: None,
                                    persist: Default::default(),
                                },
                            ],
                        }],
                    ),
                    Axis::Pc(Some(index)) => (format!("pc:{index}"), Vec::new()),
                    Axis::Pc(None) => unreachable!("a selected PC in text layout is retained"),
                };
                axes_children.push(axis_card(
                    prefix,
                    name,
                    accent,
                    ControlWidget::Select {
                        id: format!("{prefix}_source"),
                        label: format!("{name} source"),
                        detail: None,
                        value: source_value,
                        disabled: sources.is_empty(),
                        options: sources.clone(),
                        submits: true,
                        searchable: false,
                        compact: true,
                        placeholder: None,
                        submit_action: None,
                        persist: Default::default(),
                    },
                    children,
                ));
            }
            if self
                .axes
                .iter()
                .any(|axis| matches!(axis, Axis::Text { .. }))
            {
                axes_children.push(ControlWidget::Button {
                    id: "apply_axes".to_owned(),
                    label: "Apply axes".to_owned(),
                    detail: None,
                    disabled: false,
                    submits: true,
                    variant: ButtonVariant::Primary,
                    icon: None,
                    compact: true,
                });
            }
        }

        if !pcs.is_empty() {
            let tones = [
                MeterTone::Primary,
                MeterTone::Secondary,
                MeterTone::Tertiary,
            ];
            let segments: Vec<MeterSegment> = pcs
                .iter()
                .take(3)
                .enumerate()
                .map(|(index, &ratio)| MeterSegment {
                    label: format!("PC{} {:.1}%", index + 1, ratio * 100.0),
                    fraction: ratio as f32,
                    tone: tones[index],
                })
                .collect();
            let top3_pct: f64 = pcs.iter().take(3).copied().sum::<f64>() * 100.0;
            axes_children.push(ControlWidget::Meter {
                id: "pca_basis_variance".to_owned(),
                label: "PCA Top-3 Variance".to_owned(),
                value_text: Some(format!("{top3_pct:.1}%")),
                segments,
                style: MeterDisplayStyle::Matrix,
            });
        }

        let search_section = ControlSection {
            id: "search".to_owned(),
            label: "Semantic Search".to_owned(),
            badge: (!self.query.is_empty()).then(|| format!("{shown} hits")),
            error: None,
            accent: WidgetAccent::Search,
            submit_action: Some("search_apply".to_owned()),
            children: vec![
                ControlWidget::Row {
                    id: "search_row".to_owned(),
                    weights: vec![1.0, 0.0],
                    children: vec![
                        ControlWidget::Text {
                            id: "search_query".to_owned(),
                            label: "Query".to_owned(),
                            detail: None,
                            value: self.query.clone(),
                            disabled: false,
                            submits: false,
                            placeholder: Some("Describe concept...".to_owned()),
                            prefix: None,
                            clearable: true,
                            submit_on_enter: true,
                            submit_action: None,
                            persist: Default::default(),
                        },
                        ControlWidget::Button {
                            id: "search_apply".to_owned(),
                            label: "Apply".to_owned(),
                            detail: None,
                            disabled: false,
                            submits: true,
                            variant: ButtonVariant::Primary,
                            icon: None,
                            compact: true,
                        },
                    ],
                },
                ControlWidget::Segmented {
                    id: "search_mode".to_owned(),
                    label: "Search mode".to_owned(),
                    detail: None,
                    value: self.search_mode.id().to_owned(),
                    options: options(SEARCH_MODES),
                    disabled: false,
                    submits: true,
                    accent: WidgetAccent::Search,
                    submit_action: None,
                    persist: Default::default(),
                },
                ControlWidget::Slider {
                    id: "search_top_k".to_owned(),
                    label: "Top K".to_owned(),
                    detail: None,
                    value: self.top_k as f64,
                    minimum: 1.0,
                    maximum: MAX_TOP_K as f64,
                    step: 1.0,
                    disabled: false,
                    submits: true,
                    unit: None,
                    editable: true,
                    submit_action: None,
                    meter_style: Some(MeterDisplayStyle::Matrix),
                    persist: Default::default(),
                },
            ],
        };

        let widgets = vec![ControlWidget::Sections {
            id: "embeddings_sections".to_owned(),
            sections: vec![
                ControlSection {
                    id: "axes".to_owned(),
                    label: "Axes".to_owned(),
                    badge: None,
                    error: None,
                    accent: WidgetAccent::Hardware,
                    submit_action: Some("apply_axes".to_owned()),
                    children: axes_children,
                },
                search_section,
            ],
        }];

        ControlPanel {
            revision: structural_revision(&widgets),
            title: "Embeddings".to_owned(),
            summary: format!("{layout_label}  {shown} pts"),
            layout_hint: PanelLayoutHint::Wide,
            stats: vec![StatLine {
                label: "shown".to_owned(),
                value: format!("{shown} / {total}"),
            }],
            error: self.error.clone(),
            clear_drafts: false,
            theme: None,
            widgets,
        }
    }
}

pub fn pc_label(index: usize, ratio: f64) -> String {
    format!("PC{} ({:.1}%)", index + 1, ratio * 100.0)
}

fn pc_options(pcs: &[f64], value_prefix: &str) -> Vec<ControlOption> {
    pcs.iter()
        .enumerate()
        .map(|(index, &ratio)| ControlOption {
            value: format!("{value_prefix}{index}"),
            label: format!("PC{}", index + 1),
            detail: Some(format!("{:.1}%", ratio * 100.0)),
        })
        .collect()
}

fn axis_card(
    prefix: &str,
    name: &str,
    accent: WidgetAccent,
    header_select: ControlWidget,
    children: Vec<ControlWidget>,
) -> ControlWidget {
    ControlWidget::Group {
        id: format!("{prefix}_axis"),
        label: format!("{name} Axis"),
        detail: None,
        collapsible: false,
        default_collapsed: false,
        style: GroupStyle::Card,
        accent,
        header_widget: Some(Box::new(header_select)),
        submit_action: None,
        children,
    }
}

fn option(value: impl Into<String>, label: impl Into<String>) -> ControlOption {
    ControlOption {
        value: value.into(),
        label: label.into(),
        detail: None,
    }
}

fn options<const N: usize>(entries: [(&str, &str); N]) -> Vec<ControlOption> {
    entries
        .into_iter()
        .map(|(value, label)| option(value, label))
        .collect()
}

fn select(
    id: impl Into<String>,
    label: impl Into<String>,
    value: impl Into<String>,
    options: Vec<ControlOption>,
) -> ControlWidget {
    ControlWidget::Select {
        id: id.into(),
        label: label.into(),
        detail: None,
        value: value.into(),
        disabled: options.is_empty(),
        options,
        submits: true,
        searchable: false,
        compact: false,
        placeholder: None,
        submit_action: None,
        persist: Default::default(),
    }
}

fn text(id: impl Into<String>, label: impl Into<String>, value: &str) -> ControlWidget {
    ControlWidget::Text {
        id: id.into(),
        label: label.into(),
        detail: None,
        value: value.to_owned(),
        disabled: false,
        submits: false,
        placeholder: None,
        prefix: None,
        clearable: false,
        submit_on_enter: false,
        submit_action: None,
        persist: Default::default(),
    }
}

fn button(id: &str, label: &str) -> ControlWidget {
    ControlWidget::Button {
        id: id.to_owned(),
        label: label.to_owned(),
        detail: None,
        disabled: false,
        submits: true,
        variant: ButtonVariant::Secondary,
        icon: None,
        compact: false,
    }
}
