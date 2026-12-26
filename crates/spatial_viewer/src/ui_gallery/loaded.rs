//! The gallery's second pass: the same pages over a viewer in full use. A
//! large catalog with many layouts, long names in every list, a selection, a
//! search with results, jobs running and failing, errors, and several plugins
//! with panels of their own.

use bevy::ecs::system::SystemParam;
use bevy::prelude::*;
use bevy::window::WindowEvent;
use serde_json::json;
use spatial_api::{
    ControlPanel, ControlValue, ControlValues, PluginResolveResponse, PluginRole,
    PluginRuntimeKind, PluginStatus, PluginSummary, PluginsListResponse, SourceEntry, SourceSchema,
    TaskEntry, TaskState, TaskSummary,
};
use spatial_viewer_ui::plugin_surfaces::{
    PluginLayoutBox, PluginPanelAnchor, PluginUiNode, PluginUiPanelSpec, PluginUiSurfaces,
    PluginUiTextRole, PluginUiTone, PluginUiWidget,
};
use spatial_viewer_ui::{
    tab_key_events, ComponentAction, ComponentRow, ComponentsPage, ControlPanelState,
    FolderControls, MenuFocus, MenuInk, PluginDetail, PluginsPanel, SearchControls,
    SessionHudState, SourcesForm, StartMenuState, StatusLine, TextEntry, TextEntryTarget,
    ViewerNotices, WindowPicker, WindowPickerEntry,
};

use super::GalleryPage;
use crate::manual_spacing::SelectionState;

/// A name as long as real ones get, with nowhere to break.
const LONG_NAME: &str =
    "2026-10-04_long-exposure-harbor-at-dusk_final-selection_v12_color-graded_4096x5120";
const LONG_TEXT: &str = "Groups pictures by what they show, by when they were taken and by the \
    folder they came from, then lays the groups out so that similar ones are neighbors";
const LONG_ERROR: &str = "The host answered 502 Bad Gateway while reading \
    https://gallery.example/api/v2/collections/harbor-at-dusk/items?page=14&sort=newest: \
    upstream connection was closed before the response headers were received";

/// Everything the second pass fills in that the first one leaves alone.
#[derive(SystemParam)]
pub struct Loaded<'w> {
    keyboard: MessageWriter<'w, WindowEvent>,
    components: Option<ResMut<'w, ComponentsPage>>,
    focus: ResMut<'w, MenuFocus>,
    folders: ResMut<'w, FolderControls>,
    picker: ResMut<'w, WindowPicker>,
    selection: ResMut<'w, SelectionState>,
    search: ResMut<'w, SearchControls>,
    session: ResMut<'w, SessionHudState>,
    sources: ResMut<'w, SourcesForm>,
    start: ResMut<'w, StartMenuState>,
    surfaces: ResMut<'w, PluginUiSurfaces>,
    text_entry: ResMut<'w, TextEntry>,
}

impl Loaded<'_> {
    pub(super) fn fill(
        &mut self,
        controls: &mut ControlPanelState,
        plugins: &mut PluginsPanel,
        notices: &mut ViewerNotices,
    ) {
        controls.apply_panel(catalog_panel(), 1_482_310, 1_510_044);
        controls.set_request_error(LONG_ERROR);
        plugins.show_list(PluginsListResponse {
            plugins: (0..14).map(plugin).collect(),
            rollback_available: true,
        });
        plugins.toggle_detail(0, PluginDetail::Config);
        notices.post(format!("Could not save {LONG_NAME}.png: {LONG_ERROR}"));

        self.folders.folder_count = 1_204;
        self.folders.open_count = 86;
        self.selection.select_only_images(0..8);
        self.session.status = Some(format!("Reconnecting to the host: {LONG_ERROR}"));
        self.session.tasks = Some(tasks());
        self.start.sources = (0..14).map(source).collect();
        self.start.set_status(StatusLine::error(LONG_ERROR));
        self.start.loading = true;
        self.sources.set_connected(true);
        self.sources.show_schemas(vec![source_schema()]);
        self.picker.show(
            (0..14)
                .map(|index| WindowPickerEntry {
                    title: format!("{LONG_NAME} ({index}) - Image Editor"),
                    executable: Some("org.example.ImageEditor".to_owned()),
                })
                .collect(),
            "14 windows".to_owned(),
        );
        self.picker.set_session_state(
            true,
            StatusLine::error(format!("Session failed: {LONG_ERROR}")),
        );
        if let Some(components) = self.components.as_mut() {
            components.rows = (0..spatial_viewer_ui::COMPONENT_ROWS)
                .map(component)
                .collect();
        }
        for index in 0..4 {
            self.surfaces.upsert_panel(plugin_panel(index));
        }
    }

    /// What only `page` shows: the job list, the catalog panel with a search
    /// being typed, or a plan to approve.
    pub(super) fn open(
        &mut self,
        page: GalleryPage,
        controls: &mut ControlPanelState,
        plugins: &mut PluginsPanel,
    ) {
        // The ring of the page captured before.
        self.focus.leave();
        self.session.popover_open = page == GalleryPage::HudLive;
        let is_catalog = page == GalleryPage::CatalogPanel;
        controls.pill_expanded = is_catalog;
        self.search.pill_expanded = is_catalog;
        if is_catalog {
            self.text_entry
                .begin(TextEntryTarget::Search, "harbor at dusk, long exposure");
        } else {
            self.text_entry.cancel();
        }
        plugins.cancel_question();
        if page == GalleryPage::PluginPlan {
            plugins.begin_check_updates();
            plugins.show_plan(plan());
        }
    }

    /// Tab, as the keyboard sends it.
    pub(super) fn press_tab(&mut self) {
        let events = tab_key_events().map(WindowEvent::from);
        self.keyboard.write_batch(events);
    }
}

fn layouts(count: usize) -> Vec<serde_json::Value> {
    (0..count)
        .map(|index| {
            json!({
                "value": format!("layout-{index}"),
                "label": format!("Layout {index} · {LONG_NAME}"),
                "detail": LONG_TEXT
            })
        })
        .collect()
}

fn catalog_panel() -> ControlPanel {
    serde_json::from_value(json!({
        "revision": 2,
        "title": LONG_NAME,
        "summary": format!("{LONG_NAME} · 1,482,310 of 1,510,044 items"),
        "stats": [
            { "label": "Space", "value": "SigLIP-2 so400m patch16 naflex, 1152 dimensions" },
            { "label": "Axes", "value": "X ↔ Y ▾ → Z · studio ↔ twilight · minimal ↔ ornate" },
            { "label": "Filtered out", "value": "27,734 without a caption, 12 unreadable" }
        ],
        "widgets": [
            {
                "kind": "select", "id": "layout", "label": "Layout", "value": "layout-2",
                "options": layouts(40)
            },
            {
                "kind": "group", "id": "arrange", "label": format!("Arrange by {LONG_NAME}"),
                "detail": LONG_TEXT, "collapsible": true,
                "children": [
                    {
                        "kind": "segmented", "id": "metric", "label": "Distance",
                        "value": "cosine",
                        "options": [
                            { "value": "cosine", "label": "Cosine similarity" },
                            { "value": "euclidean", "label": "Euclidean distance" },
                            { "value": "chebyshev", "label": "Chebyshev distance" }
                        ]
                    },
                    {
                        "kind": "slider", "id": "neighbors",
                        "label": "Neighbors considered for each item", "value": 45.0,
                        "minimum": 2.0, "maximum": 200.0, "step": 1.0
                    },
                    {
                        "kind": "text", "id": "caption", "label": "Caption contains",
                        "value": LONG_NAME, "placeholder": "Any word"
                    },
                    {
                        "kind": "toggle", "id": "balance",
                        "label": "Balance modalities so that text does not crowd out images",
                        "value": true
                    }
                ]
            },
            { "kind": "button", "id": "apply", "label": "Fit the layout again" }
        ]
    }))
    .expect("a valid control panel")
}

fn plugin(index: usize) -> PluginSummary {
    let status = [
        PluginStatus::Running,
        PluginStatus::Building,
        PluginStatus::Crashed,
        PluginStatus::Disabled,
        PluginStatus::Error,
    ][index % 5];
    let is_failing = matches!(status, PluginStatus::Crashed | PluginStatus::Error);
    PluginSummary {
        id: format!("github.com/an-organization/{LONG_NAME}-{index}"),
        alias: format!("arranger-{index}"),
        name: format!("Semantic arranger and duplicate finder {index}"),
        version: "12.4.0-beta.3+build.2026".into(),
        description: LONG_TEXT.into(),
        runtime: PluginRuntimeKind::Rust,
        roles: vec![PluginRole::Enricher, PluginRole::Layout, PluginRole::Source],
        enabled: status != PluginStatus::Disabled,
        builtin: false,
        status,
        status_message: Some(if is_failing {
            LONG_ERROR.into()
        } else {
            "Embedding 1,204 of 48,310 pictures".into()
        }),
        not_responding: index == 0,
        dependencies: vec!["github.com/an-organization/embedding-model-runtime".into()],
        dependents: vec![],
        permissions: vec!["catalog:read".into(), "network".into(), "gpu".into()],
        os_trusted: true,
        config_panel: Some(config_panel()),
        can_rollback: true,
        updatable: true,
        bundled_override: false,
        viewer_modules: vec![],
    }
}

fn config_panel() -> ControlPanel {
    serde_json::from_value(json!({
        "revision": 1,
        "widgets": [
            {
                "kind": "select", "id": "model", "label": "Model that reads the pictures",
                "value": "layout-1", "options": layouts(12)
            },
            {
                "kind": "text", "id": "folder", "label": "Folder for downloaded weights",
                "value": format!("/data/models/{LONG_NAME}"), "placeholder": "Default folder"
            },
            {
                "kind": "number", "id": "batch", "label": "Pictures read at once",
                "value": 128.0, "minimum": 1.0, "maximum": 4096.0, "step": 1.0
            },
            {
                "kind": "toggle", "id": "cache",
                "label": "Keep results on disk between sessions", "value": true
            }
        ]
    }))
    .expect("a valid settings form")
}

fn plan() -> PluginResolveResponse {
    let node = |index: usize| {
        json!({
            "id": format!("github.com/an-organization/{LONG_NAME}-{index}"),
            "alias": format!("arranger-{index}"),
            "name": format!("Semantic arranger and duplicate finder {index}"),
            "version": "12.4.0",
            "commit_sha": "0123456789abcdef0123456789abcdef01234567",
            "runtime": "rust",
            "manifest_sha256": "0".repeat(64),
            "build_recipe": "cargo build --release --locked --features cuda,tensorrt",
            "permissions": ["catalog:read", "network: gallery.example, cdn.gallery.example", "gpu"],
            "added_permissions": ["gpu"],
            "os_trusted": true,
            "digest_verified": index == 0,
            "is_update": true,
            "previous_version": "12.3.1"
        })
    };
    serde_json::from_value(json!({
        "plan_id": "plan-1",
        "lockfile_generation": 7,
        "nodes": (0..5).map(node).collect::<Vec<_>>(),
        "disclosure": "These plugins run as programs on this computer, with your permissions.",
        "preflight_errors": [LONG_ERROR]
    }))
    .expect("a valid install plan")
}

fn tasks() -> TaskSummary {
    let states = [
        TaskState::Running,
        TaskState::Running,
        TaskState::Paused,
        TaskState::Waiting,
        TaskState::Failed,
        TaskState::Queued,
    ];
    TaskSummary {
        rev: 1,
        running: 2,
        queued: 1,
        paused: 1,
        done: 48_310,
        total: 1_482_310,
        tasks: states
            .into_iter()
            .enumerate()
            .map(|(index, state)| TaskEntry {
                id: format!("task-{index}"),
                label: format!("Reading captions of {LONG_NAME}"),
                reason: (state == TaskState::Failed).then(|| LONG_ERROR.to_owned()),
                state,
                done: 12_310 * (index as u64 + 1),
                total: 1_482_310,
                lane: "gpu".into(),
                can_pause: true,
                can_cancel: true,
                eta_seconds: Some(48_600),
                ..default()
            })
            .collect(),
        resources: None,
    }
}

fn source(index: usize) -> SourceEntry {
    let mut config = ControlValues::new();
    if index.is_multiple_of(2) {
        config.insert(
            "path".into(),
            ControlValue::Text(format!("/data/pictures/{index}/{LONG_NAME}")),
        );
        spatial_viewer_ui::local_folder_entry(format!("/data/pictures/{index}/{LONG_NAME}"))
    } else {
        config.insert(
            "url".into(),
            ControlValue::Text(format!(
                "https://gallery.example/collections/{LONG_NAME}?page={index}"
            )),
        );
        SourceEntry {
            plugin_id: "builtin:url-catalog".into(),
            entry_id: format!("source-{index}"),
            config,
        }
    }
}

fn source_schema() -> SourceSchema {
    serde_json::from_value(json!({
        "plugin_id": "builtin:url-catalog",
        "alias": "url-catalog",
        "label": "Web gallery with paginated search results",
        "description": LONG_TEXT,
        "widgets": [
            {
                "kind": "text", "id": "url", "label": "Address",
                "value": "", "placeholder": "https://example.com/gallery?page=*"
            },
            {
                "kind": "number", "id": "pages", "label": "Pages to read",
                "value": 12.0, "minimum": 1.0, "maximum": 500.0, "step": 1.0
            },
            {
                "kind": "select", "id": "order", "label": "Order", "value": "layout-0",
                "options": layouts(9)
            },
            {
                "kind": "toggle", "id": "video", "label": "Include videos and animations",
                "value": true
            }
        ]
    }))
    .expect("a valid source form")
}

fn component(index: usize) -> ComponentRow {
    ComponentRow {
        id: "ffmpeg",
        name: format!("Media conversion tools {index}"),
        status: "Installing".to_owned(),
        status_ink: MenuInk::Info,
        used_for: LONG_TEXT.to_owned(),
        about: "Install runs the command below and may ask for your password.".to_owned(),
        command: format!("/usr/bin/pkexec package-manager install --needed {LONG_NAME}"),
        note: LONG_ERROR.to_owned(),
        note_ink: MenuInk::Error,
        output: format!("downloading {LONG_NAME}\n{LONG_ERROR}"),
        actions: vec![
            (ComponentAction::Install, "Install".to_owned()),
            (ComponentAction::CopyCommand, "Copy command".to_owned()),
            (ComponentAction::OpenPage, "Open download page".to_owned()),
            (ComponentAction::NotNow, "Not now".to_owned()),
        ],
    }
}

fn plugin_panel(index: usize) -> PluginUiPanelSpec {
    let node = |id: &str, widget| PluginUiNode::new(id, widget);
    PluginUiPanelSpec {
        module_key: format!("arranger-{index}/panel"),
        plugin_alias: format!("arranger-{index}"),
        title: LONG_NAME.into(),
        anchor: if index.is_multiple_of(2) {
            PluginPanelAnchor::LeftStack
        } else {
            PluginPanelAnchor::RightColumn
        },
        max_size: Vec2::new(340.0, 360.0),
        collapsible: true,
        expanded: index < 2,
        visible: true,
        root: node(
            "root",
            PluginUiWidget::Column {
                layout: PluginLayoutBox::default(),
                children: vec![
                    node(
                        "about",
                        PluginUiWidget::Text {
                            text: LONG_TEXT.into(),
                            role: PluginUiTextRole::Body,
                            tone: PluginUiTone::Secondary,
                        },
                    ),
                    node(
                        "count",
                        PluginUiWidget::Stat {
                            label: "Pictures in this group".into(),
                            value: "1,482,310 of 1,510,044".into(),
                            tone: PluginUiTone::Readout,
                        },
                    ),
                    node(
                        "strength",
                        PluginUiWidget::Slider {
                            label: "How strongly similar pictures pull together".into(),
                            value: 0.4,
                            min: 0.0,
                            max: 1.0,
                            step: 0.01,
                            unit: None,
                            enabled: true,
                        },
                    ),
                    node(
                        "follow",
                        PluginUiWidget::Toggle {
                            label: "Follow the selection as it changes".into(),
                            checked: true,
                            enabled: true,
                        },
                    ),
                    node(
                        "name",
                        PluginUiWidget::TextInput {
                            placeholder: "Name of the group".into(),
                            value: LONG_NAME.into(),
                            max_len: 200,
                            enabled: true,
                        },
                    ),
                    node(
                        "keys",
                        PluginUiWidget::Row {
                            layout: PluginLayoutBox::default(),
                            children: ["Arrange", "Undo the last change", "Reset"]
                                .into_iter()
                                .map(|label| {
                                    node(
                                        label,
                                        PluginUiWidget::Button {
                                            label: label.into(),
                                            tone: PluginUiTone::Primary,
                                            enabled: true,
                                            active: false,
                                        },
                                    )
                                })
                                .collect(),
                        },
                    ),
                ],
            },
        ),
    }
}
