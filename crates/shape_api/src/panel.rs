//! The control panel this server publishes, and the snapshot it answers with.
//!
//! Nothing here knows about dimensions or axes: a shape API's controls are a
//! shape, a radius, a jitter toggle, a seed and a randomize button. That the
//! viewer renders them at all is the point — it renders whatever a server
//! describes.

use serde::Serialize;
use spatial_api::{
    structural_revision, ButtonVariant, ControlOption, ControlPanel, ControlValue, ControlValues,
    ControlWidget, GroupStyle, MeterDisplayStyle, PanelLayoutHint, StatLine, WidgetAccent,
};

use spatial_api::UrlCatalog;

use crate::hierarchy::PointGroup;
use crate::media::{collect_media, MediaFile};
use crate::shapes::{seed_from_text, Fill, Layout, Rng, Shape};

pub const SHAPE_CONTROL: &str = "shape";
/// Only published while a shape with a fill choice is selected.
pub const FILL_CONTROL: &str = "fill";
pub const RADIUS_CONTROL: &str = "radius";
pub const DEBUG_SCORES_CONTROL: &str = "debug_scores";
pub const JITTER_CONTROL: &str = "jitter";
pub const SEED_CONTROL: &str = "seed";
pub const RANDOMIZE_CONTROL: &str = "randomize";

// In cubes, the viewer's unit: one cube holds one image.
const DEFAULT_RADIUS: f64 = 5.0;
const MIN_RADIUS: f64 = 1.0;
const MAX_RADIUS: f64 = 40.0;
const RADIUS_STEP: f64 = 0.5;

/// A point as the viewer's `ProjectionPoint` expects it.
#[derive(Debug, Serialize)]
pub struct ProjectionPoint {
    pub image_id: usize,
    pub path: String,
    /// In cubes, with every group laid out whole.
    pub position: [f32; 3],
    /// Only the Folders shape groups its points; the geometric shapes send
    /// none, and the viewer uses `position` as sent.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub group: Option<PointGroup>,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub media_type: &'static str,
    pub duration_seconds: Option<f32>,
    pub coordinate_labels: [Option<String>; 3],
    #[serde(skip_serializing_if = "Option::is_none")]
    pub web: Option<spatial_api::WebMedia>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub score: Option<f32>,
}

#[derive(Debug, Serialize)]
pub struct ProjectionPage {
    pub axis_labels: [Option<String>; 3],
    #[serde(skip_serializing_if = "Option::is_none")]
    pub score_label: Option<String>,
    pub offset: usize,
    pub limit: usize,
    pub total: usize,
    pub points: Vec<ProjectionPoint>,
}

#[derive(Debug, Serialize)]
pub struct CatalogSnapshot {
    pub panel: ControlPanel,
    pub projection: ProjectionPage,
}

/// The controls a request submitted, resolved against this server's rules.
pub struct Controls {
    pub shape: Shape,
    pub fill: Fill,
    pub radius: f64,
    pub jitter: bool,
    pub debug_scores: bool,
    pub seed_text: String,
    /// Bumped each time Randomize is pressed, so repeated presses keep
    /// producing new arrangements while the same seed still reproduces one.
    pub shuffle_round: u64,
    pub error: Option<String>,
}

impl Controls {
    /// Reads the submitted values, reporting anything it could not honor
    /// rather than silently substituting a default.
    ///
    /// A catalog with URL catalogs opens on the Folders shape, nested by
    /// catalog, page and linked page; one of folders alone, on the sphere.
    pub fn from_values(
        values: &ControlValues,
        activated: Option<&str>,
        has_url_catalogs: bool,
    ) -> Self {
        let mut error = None;
        let default_shape = if has_url_catalogs {
            Shape::Folders
        } else {
            Shape::Sphere
        };

        let shape_text = values
            .get(SHAPE_CONTROL)
            .map(ControlValue::as_text)
            .unwrap_or_else(|| default_shape.id().to_owned());
        let shape = Shape::from_id(&shape_text).unwrap_or_else(|| {
            error = Some(format!("Unknown shape '{shape_text}'."));
            default_shape
        });

        // Validated whatever the shape, so a bad value from `--control` is
        // reported rather than silently carried until the sphere is chosen.
        let fill_text = values
            .get(FILL_CONTROL)
            .map(ControlValue::as_text)
            .unwrap_or_else(|| Fill::Surface.id().to_owned());
        let fill = Fill::from_id(&fill_text).unwrap_or_else(|| {
            error.get_or_insert_with(|| format!("Unknown fill '{fill_text}'."));
            Fill::Surface
        });

        let radius = values
            .get(RADIUS_CONTROL)
            .and_then(ControlValue::as_number)
            .unwrap_or(DEFAULT_RADIUS)
            .clamp(MIN_RADIUS, MAX_RADIUS);

        let jitter = values
            .get(JITTER_CONTROL)
            .map(ControlValue::as_bool)
            .unwrap_or(false);

        let seed_text = values
            .get(SEED_CONTROL)
            .map(ControlValue::as_text)
            .unwrap_or_else(|| "1".to_owned());

        Self {
            shape,
            fill,
            radius,
            jitter,
            debug_scores: values
                .get(DEBUG_SCORES_CONTROL)
                .is_some_and(ControlValue::as_bool),
            seed_text,
            shuffle_round: 0,
            error,
        }
        .with_randomize(activated)
    }

    fn with_randomize(mut self, activated: Option<&str>) -> Self {
        if activated == Some(RANDOMIZE_CONTROL) {
            self.shuffle_round = 1;
        }
        self
    }

    pub fn seed(&self) -> u64 {
        seed_from_text(&self.seed_text)
    }
}

/// This server's whole state: which files it found, and how many times
/// Randomize has been pressed. Kept because the button must produce a new
/// arrangement on each press while the seed still reproduces one — the values
/// alone cannot express "again".
#[derive(Default)]
pub struct ServerState {
    pub roots: Vec<String>,
    /// Files under the roots.
    pub local_media: Vec<MediaFile>,
    /// The URL catalogs `url_media` was fetched for.
    pub url_catalogs: Vec<UrlCatalog>,
    /// Files fetched from the URL catalogs, in crawl order.
    pub url_media: Vec<MediaFile>,
    /// What fetching the URL catalogs carried on past.
    pub url_warnings: Vec<String>,
    pub shuffle_round: u64,
    /// Counts URL catalog loads as they start. Loads run side by side, and
    /// only the newest one's files may replace what the server shows.
    pub latest_url_load: u64,
}

impl ServerState {
    /// Rescans when the roots changed; a reprojection reuses what it has.
    /// No roots also reuse it, unless the catalog is URL catalogs alone.
    pub fn ensure_media(&mut self, roots: &[String], has_url_catalogs: bool) {
        if roots != self.roots.as_slice() && (!roots.is_empty() || has_url_catalogs) {
            self.roots = roots.to_vec();
            self.local_media = collect_media(roots);
        }
    }

    /// Every file, folder roots first. A file's index here is its point's
    /// image id, so fetched files appended later never renumber the rest.
    pub fn media(&self) -> Vec<&MediaFile> {
        self.local_media.iter().chain(&self.url_media).collect()
    }
}

/// Convenience wrapper for unit tests and legacy v1 callers without capability
/// negotiation.
#[cfg_attr(not(test), allow(dead_code))]
pub fn build_snapshot(state: &ServerState, controls: &Controls, limit: usize) -> CatalogSnapshot {
    build_snapshot_for_capabilities(state, controls, limit, false)
}

/// Builds the snapshot for one request, selecting the v2 compact layout when
/// the viewer advertises `panel_layout_v2`.
pub fn build_snapshot_for_capabilities(
    state: &ServerState,
    controls: &Controls,
    limit: usize,
    panel_v2: bool,
) -> CatalogSnapshot {
    let media = state.media();
    let total = media.len();
    let shown = total.min(limit.max(1));

    // Which file lands in which slot is what Randomize changes; the slots
    // themselves are fixed by the shape.
    let mut order: Vec<usize> = (0..total).collect();
    if state.shuffle_round > 0 {
        Rng::new(controls.seed() ^ state.shuffle_round.wrapping_mul(0x9E37_79B9))
            .shuffle(&mut order);
    }

    let layout = Layout {
        shape: controls.shape,
        fill: controls.fill,
        radius: controls.radius as f32,
        jitter: controls.jitter,
        seed: controls.seed(),
    };
    // The levels follow the shuffled order, so Randomize reorders files
    // within their folders.
    let levels: Vec<&[String; 3]> = order.iter().map(|&index| &media[index].levels).collect();
    let ranking: Vec<&[String; 3]> = media.iter().map(|file| &file.levels).collect();
    let placements = layout.placements(&levels, &ranking);
    let axis_labels = controls.shape.axis_labels();

    let points = order
        .iter()
        .take(shown)
        .enumerate()
        .map(|(slot, &file_index)| {
            let file = media[file_index];
            let placement = &placements[slot];
            let coordinate_labels = if placement.group.is_some() {
                file.levels.clone().map(Some)
            } else {
                placement.position.map(|axis| Some(format!("{axis:.1}")))
            };
            // A streamed video is known by what yt-dlp told of it; its
            // file is only the thumbnail.
            let stream = file.web.as_ref().and_then(|web| web.item.stream.as_ref());
            ProjectionPoint {
                // Stable per file, not per slot, so the viewer keeps a
                // decoded texture with its image across a reshuffle.
                image_id: file_index,
                path: file.path.to_string_lossy().into_owned(),
                position: placement.position,
                group: placement.group.clone(),
                width: stream.and_then(|stream| stream.width),
                height: stream.and_then(|stream| stream.height),
                media_type: if file.is_video { "video" } else { "image" },
                duration_seconds: stream.and_then(|stream| stream.duration_seconds),
                coordinate_labels,
                score: (controls.debug_scores && file_index % 3 != 0)
                    .then(|| ((file_index % 101) * 37 % 101) as f32 / 100.0),
                web: file.web.as_ref().map(|web| spatial_api::WebMedia {
                    source_url: web
                        .item
                        .stream
                        .as_ref()
                        .map_or_else(|| web.item.media_url.clone(), |stream| stream.url.clone()),
                    streamed: web.item.stream.is_some(),
                    links_to: web.item.links_to.clone(),
                }),
            }
        })
        .collect();

    CatalogSnapshot {
        panel: build_panel(state, controls, shown, total, panel_v2),
        projection: ProjectionPage {
            axis_labels,
            score_label: controls.debug_scores.then(|| "Debug scores".to_owned()),
            offset: 0,
            limit,
            total,
            points,
        },
    }
}

fn build_panel(
    state: &ServerState,
    controls: &Controls,
    shown: usize,
    total: usize,
    panel_v2: bool,
) -> ControlPanel {
    let videos = state.media().iter().filter(|file| file.is_video).count();
    let widgets = if panel_v2 {
        panel_widgets_v2(controls, total)
    } else {
        panel_widgets(controls, total)
    };
    ControlPanel {
        revision: structural_revision(&widgets),
        title: "Shape".to_owned(),
        summary: format!("{}  {shown} pts", shape_description(controls)),
        layout_hint: if panel_v2 {
            PanelLayoutHint::Compact
        } else {
            PanelLayoutHint::Standard
        },
        stats: vec![
            StatLine {
                label: "shape".to_owned(),
                value: shape_description(controls),
            },
            StatLine {
                label: "shown".to_owned(),
                value: format!("{shown} / {total}"),
            },
            StatLine {
                label: "videos".to_owned(),
                value: videos.to_string(),
            },
            StatLine {
                label: "radius".to_owned(),
                value: format!("{:.1}", controls.radius),
            },
            StatLine {
                label: "shuffles".to_owned(),
                value: state.shuffle_round.to_string(),
            },
            StatLine {
                label: "from URLs".to_owned(),
                value: state.url_media.len().to_string(),
            },
            StatLine {
                label: "URL warnings".to_owned(),
                value: state.url_warnings.len().to_string(),
            },
        ],
        error: controls.error.clone(),
        clear_drafts: false,
        theme: None,
        widgets,
    }
}

/// "Cube" alone is ambiguous once it has two fills, so name the fill too.
fn shape_description(controls: &Controls) -> String {
    if controls.shape.has_fill() {
        format!(
            "{} ({})",
            controls.shape.label(),
            controls.fill.label().to_lowercase()
        )
    } else {
        controls.shape.label().to_owned()
    }
}

/// The widget set depends on the selected shape: the fill dropdown exists
/// only for shapes with an interior to fill, so it appears and disappears as
/// the shape changes. Sphere and cube share it, so switching between them
/// keeps the chosen fill and needs no widget rebuild.
fn panel_widgets(controls: &Controls, total: usize) -> Vec<ControlWidget> {
    let mut widgets = vec![ControlWidget::Select {
        id: SHAPE_CONTROL.to_owned(),
        label: "Shape".to_owned(),
        detail: Some(controls.shape.detail().to_owned()),
        value: controls.shape.id().to_owned(),
        options: Shape::ALL
            .into_iter()
            .map(|shape| ControlOption {
                value: shape.id().to_owned(),
                label: shape.label().to_owned(),
                detail: Some(shape.detail().to_owned()),
            })
            .collect(),
        disabled: false,
        submits: true,
        searchable: false,
        compact: false,
        placeholder: None,
        submit_action: None,
        persist: Default::default(),
    }];
    if controls.shape.has_fill() {
        let shape = controls.shape;
        widgets.push(ControlWidget::Select {
            id: FILL_CONTROL.to_owned(),
            label: "Fill".to_owned(),
            detail: shape.fill_detail(controls.fill).map(str::to_owned),
            value: controls.fill.id().to_owned(),
            options: Fill::ALL
                .into_iter()
                .map(|fill| ControlOption {
                    value: fill.id().to_owned(),
                    label: fill.label().to_owned(),
                    detail: shape.fill_detail(fill).map(str::to_owned),
                })
                .collect(),
            disabled: false,
            submits: true,
            searchable: false,
            compact: false,
            placeholder: None,
            submit_action: None,
            persist: Default::default(),
        });
    }
    widgets.extend([
        ControlWidget::Group {
            id: "layout".to_owned(),
            label: "Layout".to_owned(),
            detail: None,
            collapsible: true,
            default_collapsed: false,
            style: GroupStyle::Default,
            accent: WidgetAccent::None,
            header_widget: None,
            submit_action: None,
            children: vec![
                ControlWidget::Slider {
                    id: RADIUS_CONTROL.to_owned(),
                    label: "Radius".to_owned(),
                    detail: None,
                    value: controls.radius,
                    minimum: MIN_RADIUS,
                    maximum: MAX_RADIUS,
                    step: RADIUS_STEP,
                    disabled: false,
                    submits: true,
                    unit: None,
                    editable: false,
                    submit_action: None,
                    meter_style: None,
                    persist: Default::default(),
                },
                ControlWidget::Toggle {
                    id: JITTER_CONTROL.to_owned(),
                    label: "Jitter".to_owned(),
                    detail: Some("loosen the lattice".to_owned()),
                    value: controls.jitter,
                    disabled: false,
                    submits: true,
                    submit_action: None,
                    persist: Default::default(),
                },
            ],
        },
        ControlWidget::Toggle {
            id: DEBUG_SCORES_CONTROL.to_owned(),
            label: "Debug scores".to_owned(),
            detail: None,
            value: controls.debug_scores,
            disabled: false,
            submits: true,
            submit_action: None,
            persist: Default::default(),
        },
        ControlWidget::Group {
            id: "arrangement".to_owned(),
            label: "Arrangement".to_owned(),
            detail: None,
            collapsible: true,
            default_collapsed: false,
            style: GroupStyle::Default,
            accent: WidgetAccent::None,
            header_widget: None,
            submit_action: None,
            children: vec![
                ControlWidget::Text {
                    id: SEED_CONTROL.to_owned(),
                    label: "Seed".to_owned(),
                    detail: Some("press Randomize to apply".to_owned()),
                    value: controls.seed_text.clone(),
                    disabled: false,
                    // A form field: editing the seed alone changes
                    // nothing until Randomize submits it.
                    submits: false,
                    placeholder: None,
                    prefix: None,
                    clearable: false,
                    submit_on_enter: false,
                    submit_action: None,
                    persist: Default::default(),
                },
                ControlWidget::Button {
                    id: RANDOMIZE_CONTROL.to_owned(),
                    label: "Randomize".to_owned(),
                    detail: None,
                    // Nothing to shuffle without images.
                    disabled: total == 0,
                    submits: true,
                    variant: ButtonVariant::Secondary,
                    icon: None,
                    compact: false,
                },
            ],
        },
    ]);
    widgets
}

fn panel_widgets_v2(controls: &Controls, total: usize) -> Vec<ControlWidget> {
    let mut shape_children = Vec::new();
    if controls.shape.has_fill() {
        let shape = controls.shape;
        shape_children.push(ControlWidget::Segmented {
            id: FILL_CONTROL.to_owned(),
            label: "Fill".to_owned(),
            detail: shape.fill_detail(controls.fill).map(str::to_owned),
            value: controls.fill.id().to_owned(),
            options: Fill::ALL
                .into_iter()
                .map(|fill| ControlOption {
                    value: fill.id().to_owned(),
                    label: fill.label().to_owned(),
                    detail: shape.fill_detail(fill).map(str::to_owned),
                })
                .collect(),
            disabled: false,
            submits: true,
            accent: WidgetAccent::Hardware,
            submit_action: None,
            persist: Default::default(),
        });
    }
    vec![
        ControlWidget::Group {
            id: "shape_card".to_owned(),
            label: "Shape".to_owned(),
            detail: Some(controls.shape.detail().to_owned()),
            collapsible: false,
            default_collapsed: false,
            style: GroupStyle::Card,
            accent: WidgetAccent::Hardware,
            header_widget: Some(Box::new(ControlWidget::Select {
                id: SHAPE_CONTROL.to_owned(),
                label: "Shape".to_owned(),
                detail: None,
                value: controls.shape.id().to_owned(),
                options: Shape::ALL
                    .into_iter()
                    .map(|shape| ControlOption {
                        value: shape.id().to_owned(),
                        label: shape.label().to_owned(),
                        detail: Some(shape.detail().to_owned()),
                    })
                    .collect(),
                disabled: false,
                submits: true,
                searchable: false,
                compact: true,
                placeholder: None,
                submit_action: None,
                persist: Default::default(),
            })),
            submit_action: None,
            children: shape_children,
        },
        ControlWidget::Group {
            id: "layout".to_owned(),
            label: "Layout".to_owned(),
            detail: None,
            collapsible: true,
            default_collapsed: false,
            style: GroupStyle::Card,
            accent: WidgetAccent::None,
            header_widget: None,
            submit_action: None,
            children: vec![
                ControlWidget::Slider {
                    id: RADIUS_CONTROL.to_owned(),
                    label: "Radius".to_owned(),
                    detail: None,
                    value: controls.radius,
                    minimum: MIN_RADIUS,
                    maximum: MAX_RADIUS,
                    step: RADIUS_STEP,
                    disabled: false,
                    submits: true,
                    unit: Some("u".to_owned()),
                    editable: true,
                    submit_action: None,
                    meter_style: Some(MeterDisplayStyle::Matrix),
                    persist: Default::default(),
                },
                ControlWidget::Toggle {
                    id: JITTER_CONTROL.to_owned(),
                    label: "Jitter lattice".to_owned(),
                    detail: Some("Loosen grid spacing".to_owned()),
                    value: controls.jitter,
                    disabled: false,
                    submits: true,
                    submit_action: None,
                    persist: Default::default(),
                },
            ],
        },
        ControlWidget::Toggle {
            id: DEBUG_SCORES_CONTROL.to_owned(),
            label: "Debug scores".to_owned(),
            detail: None,
            value: controls.debug_scores,
            disabled: false,
            submits: true,
            submit_action: None,
            persist: Default::default(),
        },
        ControlWidget::Row {
            id: "seed_row".to_owned(),
            weights: vec![1.0, 0.0],
            children: vec![
                ControlWidget::Text {
                    id: SEED_CONTROL.to_owned(),
                    label: "Seed".to_owned(),
                    detail: None,
                    value: controls.seed_text.clone(),
                    disabled: false,
                    submits: false,
                    placeholder: Some("Seed".to_owned()),
                    prefix: Some("#".to_owned()),
                    clearable: false,
                    submit_on_enter: true,
                    submit_action: Some(RANDOMIZE_CONTROL.to_owned()),
                    persist: Default::default(),
                },
                ControlWidget::Button {
                    id: RANDOMIZE_CONTROL.to_owned(),
                    label: "Randomize".to_owned(),
                    detail: None,
                    disabled: total == 0,
                    submits: true,
                    variant: ButtonVariant::Primary,
                    icon: Some("refresh".to_owned()),
                    compact: true,
                },
            ],
        },
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn state(count: usize) -> ServerState {
        ServerState {
            roots: vec!["fixture".to_owned()],
            local_media: (0..count)
                .map(|index| MediaFile {
                    path: PathBuf::from(format!("{index}.png")),
                    is_video: index % 5 == 4,
                    levels: [
                        "fixture".to_owned(),
                        format!("{}", index % 3),
                        "(top level)".to_owned(),
                    ],
                    web: None,
                })
                .collect(),
            ..ServerState::default()
        }
    }

    fn controls(values: &[(&str, ControlValue)], activated: Option<&str>) -> Controls {
        let values: ControlValues = values
            .iter()
            .map(|(id, value)| ((*id).to_owned(), value.clone()))
            .collect();
        Controls::from_values(&values, activated, false)
    }

    fn snapshot(state: &ServerState, controls: &Controls) -> CatalogSnapshot {
        build_snapshot(state, controls, 1000)
    }

    fn widget_ids(panel: &ControlPanel) -> Vec<&str> {
        panel
            .walk()
            .into_iter()
            .map(|(widget, _)| widget.id())
            .collect()
    }

    #[test]
    fn debug_scores_are_opt_in_and_round_trip_through_the_viewer_contract() {
        for enabled in [false, true] {
            let state = state(12);
            let values = [(DEBUG_SCORES_CONTROL, ControlValue::Bool(true))];
            let controls = controls(if enabled { &values } else { &[] }, None);
            let snapshot = snapshot(&state, &controls);
            let widget = snapshot.panel.find(DEBUG_SCORES_CONTROL).unwrap();
            assert!(widget.submits());
            assert_eq!(widget.value(), Some(ControlValue::Bool(enabled)));

            let wire = serde_json::to_value(&snapshot).unwrap();
            assert_eq!(wire["projection"].get("score_label").is_some(), enabled);
            let read: spatial_api::CatalogSnapshot = serde_json::from_value(wire.clone()).unwrap();
            assert_eq!(
                read.projection.score_label.as_deref(),
                enabled.then_some("Debug scores")
            );
            for (index, point) in read.projection.points.iter().enumerate() {
                let scored = enabled && point.image_id % 3 != 0;
                assert_eq!(
                    wire["projection"]["points"][index].get("score").is_some(),
                    scored
                );
                assert_eq!(point.score.is_some(), scored);
                if let Some(score) = point.score {
                    assert!((0.0..=1.0).contains(&score));
                }
            }
            let scores = |snapshot: CatalogSnapshot| {
                snapshot
                    .projection
                    .points
                    .iter()
                    .map(|point| (point.image_id, point.score))
                    .collect::<std::collections::BTreeMap<_, _>>()
            };
            let reshuffled = ServerState {
                shuffle_round: 1,
                ..state
            };
            assert_eq!(
                scores(snapshot),
                scores(build_snapshot(&reshuffled, &controls, 1000))
            );
        }
    }

    #[test]
    fn the_panel_offers_a_shape_dropdown_and_a_randomize_button() {
        let snapshot = snapshot(&state(12), &controls(&[], None));

        assert_eq!(
            widget_ids(&snapshot.panel),
            vec![
                "shape",
                "fill",
                "layout",
                "radius",
                "jitter",
                "debug_scores",
                "arrangement",
                "seed",
                "randomize"
            ]
        );
        let shape = snapshot.panel.find("shape").unwrap();
        assert_eq!(
            shape.children().len(),
            0,
            "a select is a leaf; its options are not child widgets"
        );
        assert!(snapshot.panel.find("randomize").unwrap().submits());
        // Editing the seed alone must not reshuffle.
        assert!(!snapshot.panel.find("seed").unwrap().submits());
    }

    #[test]
    fn the_panel_reports_the_values_it_actually_used() {
        let snapshot = snapshot(
            &state(12),
            &controls(
                &[
                    ("shape", ControlValue::Text("cube".to_owned())),
                    ("radius", ControlValue::Number(40.0)),
                    ("jitter", ControlValue::Bool(true)),
                ],
                None,
            ),
        );

        assert_eq!(
            snapshot
                .panel
                .find("shape")
                .unwrap()
                .value()
                .unwrap()
                .as_text(),
            "cube"
        );
        assert_eq!(
            snapshot
                .panel
                .find("radius")
                .unwrap()
                .value()
                .unwrap()
                .as_number(),
            Some(40.0)
        );
        assert!(snapshot
            .panel
            .find("jitter")
            .unwrap()
            .value()
            .unwrap()
            .as_bool());
        assert_eq!(
            snapshot.projection.axis_labels[0].as_deref(),
            Some("Width"),
            "the gizmo follows the shape's own axis names"
        );
    }

    #[test]
    fn an_unknown_shape_is_reported_and_falls_back_to_a_usable_scene() {
        let snapshot = snapshot(
            &state(12),
            &controls(
                &[("shape", ControlValue::Text("dodecahedron".to_owned()))],
                None,
            ),
        );

        assert_eq!(
            snapshot.panel.error.as_deref(),
            Some("Unknown shape 'dodecahedron'.")
        );
        assert_eq!(snapshot.projection.points.len(), 12);
    }

    #[test]
    fn the_fill_dropdown_is_offered_for_the_sphere_and_cube_only() {
        let with_shape = |shape: &str| {
            snapshot(
                &state(12),
                &controls(&[("shape", ControlValue::Text(shape.to_owned()))], None),
            )
        };
        for shape in ["sphere", "cube"] {
            let snapshot = with_shape(shape);
            let fill = snapshot
                .panel
                .find(FILL_CONTROL)
                .unwrap_or_else(|| panic!("{shape} has a fill"));
            let ControlWidget::Select { options, value, .. } = fill else {
                panic!("fill is a dropdown");
            };
            assert_eq!(
                options
                    .iter()
                    .map(|option| option.label.as_str())
                    .collect::<Vec<_>>(),
                vec!["Surface", "Volume"]
            );
            assert_eq!(value, "surface", "{shape} defaults to its surface");
        }
        for shape in ["ring", "spiral"] {
            assert!(
                with_shape(shape).panel.find(FILL_CONTROL).is_none(),
                "a {shape} has no interior to fill"
            );
        }
    }

    #[test]
    fn revision_moves_with_the_widget_structure_and_nothing_else() {
        let sphere = |values: &[(&str, ControlValue)]| {
            snapshot(&state(12), &controls(values, None)).panel.revision
        };
        let surface = sphere(&[]);
        // Values, stats and detail text change; the widgets the viewer spawns
        // do not, so it must not rebuild them.
        assert_eq!(
            surface,
            sphere(&[
                ("fill", ControlValue::Text("volume".to_owned())),
                ("radius", ControlValue::Number(80.0)),
                ("jitter", ControlValue::Bool(true)),
            ])
        );
        // Sphere and cube publish the same widgets, so switching between them
        // must not rebuild either.
        assert_eq!(
            surface,
            sphere(&[("shape", ControlValue::Text("cube".to_owned()))])
        );
        // Dropping the fill dropdown is a structural change and must rebuild;
        // shapes without it must agree, so a round trip is not a new state.
        let ring = sphere(&[("shape", ControlValue::Text("ring".to_owned()))]);
        assert_ne!(surface, ring);
        assert_eq!(
            ring,
            sphere(&[("shape", ControlValue::Text("spiral".to_owned()))])
        );
    }

    #[test]
    fn volume_fill_reaches_the_layout() {
        let volume = snapshot(
            &state(400),
            &controls(&[("fill", ControlValue::Text("volume".to_owned()))], None),
        );
        let interior = volume
            .projection
            .points
            .iter()
            .filter(|point| {
                let [x, y, z] = point.position;
                (x * x + y * y + z * z).sqrt() < DEFAULT_RADIUS as f32 - 0.5
            })
            .count();
        assert!(interior > 0, "a volume sphere has points inside it");
        assert_eq!(
            volume.panel.stats[0].value, "Sphere (volume)",
            "the stats name the fill"
        );

        let grid = snapshot(
            &state(400),
            &controls(
                &[
                    ("shape", ControlValue::Text("cube".to_owned())),
                    ("fill", ControlValue::Text("volume".to_owned())),
                ],
                None,
            ),
        );
        let off_faces = grid
            .projection
            .points
            .iter()
            .filter(|point| {
                point
                    .position
                    .iter()
                    .all(|axis| axis.abs() < DEFAULT_RADIUS as f32 - 0.5)
            })
            .count();
        assert!(off_faces > 0, "a volume cube has points inside it");
        assert_eq!(grid.panel.stats[0].value, "Cube (volume)");
    }

    #[test]
    fn an_unknown_fill_is_reported_and_falls_back_to_the_surface() {
        let snapshot = snapshot(
            &state(12),
            &controls(&[("fill", ControlValue::Text("hollow".to_owned()))], None),
        );

        assert_eq!(
            snapshot.panel.error.as_deref(),
            Some("Unknown fill 'hollow'.")
        );
        assert_eq!(snapshot.projection.points.len(), 12);
    }

    #[test]
    fn radius_is_clamped_to_the_slider_range() {
        let huge = snapshot(
            &state(4),
            &controls(&[("radius", ControlValue::Number(5000.0))], None),
        );
        assert_eq!(
            huge.panel
                .find("radius")
                .unwrap()
                .value()
                .unwrap()
                .as_number(),
            Some(MAX_RADIUS)
        );

        let tiny = snapshot(
            &state(4),
            &controls(&[("radius", ControlValue::Number(-5.0))], None),
        );
        assert_eq!(
            tiny.panel
                .find("radius")
                .unwrap()
                .value()
                .unwrap()
                .as_number(),
            Some(MIN_RADIUS)
        );
    }

    #[test]
    fn randomize_reassigns_images_to_slots_without_moving_the_slots() {
        let mut state = state(40);
        let before = snapshot(&state, &controls(&[], None));

        state.shuffle_round = 1;
        let after = snapshot(&state, &controls(&[], Some(RANDOMIZE_CONTROL)));

        let slot_positions = |snapshot: &CatalogSnapshot| {
            snapshot
                .projection
                .points
                .iter()
                .map(|point| point.position.map(|axis| (axis * 1000.0) as i32))
                .collect::<Vec<_>>()
        };
        assert_eq!(
            slot_positions(&before),
            slot_positions(&after),
            "the shape is unchanged; only which image sits where"
        );
        let image_order = |snapshot: &CatalogSnapshot| {
            snapshot
                .projection
                .points
                .iter()
                .map(|point| point.image_id)
                .collect::<Vec<_>>()
        };
        assert_ne!(image_order(&before), image_order(&after));
        // Every image still appears exactly once.
        let mut shuffled = image_order(&after);
        shuffled.sort_unstable();
        assert_eq!(shuffled, (0..40).collect::<Vec<_>>());
    }

    #[test]
    fn the_same_seed_reproduces_an_arrangement() {
        let mut state = state(40);
        state.shuffle_round = 1;
        let seeded = |seed: &str| {
            snapshot(
                &state,
                &controls(
                    &[("seed", ControlValue::Text(seed.to_owned()))],
                    Some(RANDOMIZE_CONTROL),
                ),
            )
            .projection
            .points
            .iter()
            .map(|point| point.image_id)
            .collect::<Vec<_>>()
        };

        assert_eq!(seeded("42"), seeded("42"));
        assert_ne!(seeded("42"), seeded("43"));
    }

    #[test]
    fn an_empty_catalog_still_describes_its_controls() {
        let snapshot = snapshot(&state(0), &controls(&[], None));

        assert_eq!(widget_ids(&snapshot.panel).len(), 9);
        assert!(snapshot.projection.points.is_empty());
        assert!(
            snapshot.panel.find("randomize").unwrap().disabled(),
            "there is nothing to shuffle"
        );
    }

    #[test]
    fn the_limit_bounds_the_points_without_hiding_the_total() {
        let snapshot = build_snapshot(&state(500), &controls(&[], None), 100);

        assert_eq!(snapshot.projection.points.len(), 100);
        assert_eq!(snapshot.projection.total, 500);
    }

    #[test]
    fn media_is_rescanned_only_when_the_roots_change() {
        let mut state = ServerState::default();
        state.ensure_media(&["Z:/missing".to_owned()], false);
        assert_eq!(state.roots, vec!["Z:/missing".to_owned()]);

        state.local_media = vec![MediaFile {
            path: PathBuf::from("kept.png"),
            is_video: false,
            levels: Default::default(),
            web: None,
        }];
        // Same roots: a reprojection reuses the scan.
        state.ensure_media(&["Z:/missing".to_owned()], false);
        assert_eq!(state.local_media.len(), 1);
        // No roots (a plain reprojection) also reuses it.
        state.ensure_media(&[], false);
        assert_eq!(state.local_media.len(), 1);
        // A catalog of URLs alone has no folders.
        state.ensure_media(&[], true);
        assert!(state.local_media.is_empty());
    }

    #[test]
    fn url_catalogs_open_on_folders_nested_by_origin() {
        let mut state = state(3);
        state.url_media = (0..4)
            .map(|index| MediaFile {
                path: PathBuf::from(format!("url{index}.jpg")),
                is_video: false,
                levels: [
                    "example.com/*".to_owned(),
                    format!("page {}", 1 + index / 2),
                    "/".to_owned(),
                ],
                web: None,
            })
            .collect();
        let controls = Controls::from_values(&ControlValues::new(), None, true);
        assert_eq!(controls.shape, Shape::Folders);
        let snapshot = build_snapshot(&state, &controls, 1000);

        let points = &snapshot.projection.points;
        assert_eq!(points.len(), 7);
        assert!(points.iter().all(|point| point.group.is_some()));
        // Fetched files follow the folder files, so their ids stay put as
        // more arrive.
        assert_eq!(points[3].image_id, 3);
        assert_eq!(
            points[5].coordinate_labels,
            [
                Some("example.com/*".to_owned()),
                Some("page 2".to_owned()),
                Some("/".to_owned())
            ]
        );
        let page = |point: usize| points[point].group.as_ref().unwrap().index[1];
        assert_eq!((page(3), page(5)), (page(4), page(6)));
        assert_ne!(page(3), page(5));
        assert_eq!(
            snapshot.projection.axis_labels[0].as_deref(),
            Some("Source")
        );
    }

    #[test]
    fn v2_capability_emits_compact_cards_and_scoped_seed_without_duplicate_ids() {
        let s = state(12);
        let c = controls(&[("shape", ControlValue::Text("sphere".to_owned()))], None);
        let v2 = build_snapshot_for_capabilities(&s, &c, 100, true);
        assert_eq!(v2.panel.layout_hint, PanelLayoutHint::Compact);
        assert!(v2.panel.duplicate_ids().is_empty());
        assert!(matches!(
            v2.panel.find(FILL_CONTROL),
            Some(ControlWidget::Segmented { .. })
        ));
        assert_eq!(
            v2.panel.submit_action_for(SEED_CONTROL),
            Some(RANDOMIZE_CONTROL)
        );
        assert!(v2.panel.find(SHAPE_CONTROL).is_some());

        // Revision is deterministic and stays stable when values change.
        let c2 = controls(
            &[
                ("shape", ControlValue::Text("cube".to_owned())),
                ("radius", ControlValue::Number(18.0)),
            ],
            None,
        );
        let v2_cube = build_snapshot_for_capabilities(&s, &c2, 100, true);
        assert_eq!(v2.panel.revision, v2_cube.panel.revision);
    }
}
