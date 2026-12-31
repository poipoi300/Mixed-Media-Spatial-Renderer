//! The Plugins page as it is laid out and used: how many plugins fit, what a
//! long text does to a row, and where the keyboard is after each action and
//! each answer of the host.

use bevy::ecs::system::RunSystemOnce;
use spatial_api::{
    PluginRole, PluginRuntimeKind, PluginStatus, PluginSummary, PluginsListResponse,
};

use super::*;
use crate::plugins_panel::{PluginDetail, PluginsPanel, PluginsPanelPlugin, PluginsRequest};
use crate::LayoutAudit;

/// As long as real ones get, with nowhere to break.
const LONG_NAME: &str =
    "2026-10-04_long-exposure-harbor-at-dusk_final-selection_v12_color-graded_4096x5120";
const LONG_ERROR: &str = "The host answered 502 Bad Gateway while reading \
    https://gallery.example/api/v2/collections/harbor-at-dusk/items?page=14&sort=newest: \
    upstream connection was closed before the response headers were received";

fn plugin(index: usize) -> PluginSummary {
    PluginSummary {
        id: format!("github.com/example/plugin-{index}"),
        alias: format!("plugin-{index}"),
        name: format!("Plugin {index}"),
        version: "1.0.0".to_owned(),
        description: "Arranges pictures".to_owned(),
        runtime: PluginRuntimeKind::Rust,
        roles: vec![PluginRole::Layout],
        enabled: true,
        builtin: false,
        status: PluginStatus::Running,
        status_message: None,
        not_responding: false,
        dependencies: Vec::new(),
        dependents: Vec::new(),
        permissions: Vec::new(),
        os_trusted: true,
        config_panel: None,
        can_rollback: false,
        updatable: true,
        bundled_override: false,
        viewer_modules: Vec::new(),
    }
}

fn long_plugin(index: usize) -> PluginSummary {
    let settings = serde_json::json!({
        "revision": 1,
        "widgets": [
            {"kind": "text", "id": "folder", "label": "Folder for downloaded weights",
             "value": format!("/data/models/{LONG_NAME}")},
            {"kind": "toggle", "id": "cache",
             "label": "Keep results on disk between sessions", "value": true}
        ]
    });
    PluginSummary {
        id: format!("github.com/an-organization/{LONG_NAME}-{index}"),
        name: format!("Semantic arranger and duplicate finder {LONG_NAME} {index}"),
        version: "12.4.0-beta.3+build.2026".to_owned(),
        description: LONG_ERROR.to_owned(),
        status: [
            PluginStatus::Running,
            PluginStatus::Building,
            PluginStatus::Crashed,
            PluginStatus::Error,
        ][index % 4],
        status_message: Some(LONG_ERROR.to_owned()),
        not_responding: index == 0,
        config_panel: Some(serde_json::from_value(settings).unwrap()),
        ..plugin(index)
    }
}

fn show_list(app: &mut App, plugins: Vec<PluginSummary>) {
    let list = PluginsListResponse {
        plugins,
        rollback_available: false,
    };
    app.world_mut()
        .resource_mut::<PluginsPanel>()
        .show_list(list);
    settle(app);
}

/// Layout, then text fitted to it, then layout again with the text.
fn settle(app: &mut App) {
    for _ in 0..5 {
        app.update();
    }
}

/// The page over a window of `size` physical pixels, showing `plugins`.
fn page(size: UVec2, scale: f32, plugins: Vec<PluginSummary>) -> App {
    let mut app = layout_app(size);
    let world = app.world_mut();
    let mut camera = world.query::<&mut Camera>().single_mut(world).unwrap();
    camera.computed.target_info.as_mut().unwrap().scale_factor = scale;
    app.add_plugins(PluginsPanelPlugin)
        .add_systems(Update, update_pause_panels);
    with_keyboard(&mut app);
    app.world_mut()
        .resource_mut::<PauseMenuState>()
        .open_page(PauseScreen::Plugins);
    let mut panel = app.world_mut().resource_mut::<PluginsPanel>();
    panel.set_supported(true);
    panel.set_connected(true);
    show_list(&mut app, plugins);
    app
}

/// The key of the page that is exactly `wanted`: [`button`] takes any row's.
fn key(app: &mut App, wanted: ViewerUiButton) -> Entity {
    let wanted = format!("{:?}", row_of(&wanted));
    let world = app.world_mut();
    world
        .query_filtered::<(Entity, &ViewerUiButton), With<Button>>()
        .iter(world)
        .find_map(|(entity, button)| (format!("{:?}", row_of(button)) == wanted).then_some(entity))
        .expect("the key is spawned")
}

/// A key of a row by name, and its row.
fn row_of(button: &ViewerUiButton) -> Option<(&'static str, usize)> {
    Some(match *button {
        ViewerUiButton::PluginOpen(row) => ("open", row),
        ViewerUiButton::PluginSwitch(row) => ("switch", row),
        ViewerUiButton::PluginToggleConfig(row) => ("settings", row),
        ViewerUiButton::PluginToggleLogs(row) => ("logs", row),
        ViewerUiButton::PluginRestart(row) => ("restart", row),
        ViewerUiButton::PluginReloadViewerModule(row) => ("reload", row),
        ViewerUiButton::PluginUninstall(row) => ("uninstall", row),
        ViewerUiButton::PluginConfirm(row) => ("confirm", row),
        ViewerUiButton::PluginCancel(row) => ("cancel", row),
        _ => return None,
    })
}

fn ringed_key(app: &mut App) -> Option<(&'static str, usize)> {
    let control = ringed(app)?;
    row_of(app.world().get::<ViewerUiButton>(control)?)
}

fn requests(app: &mut App) -> Vec<PluginsRequest> {
    app.world_mut()
        .resource_mut::<PluginsPanel>()
        .take_requests()
}

/// The rows wholly in view while the page is not scrolled, and their number.
fn rows_in_view(app: &mut App) -> (usize, usize) {
    let world = app.world_mut();
    let body = world
        .query::<(Entity, &MenuScrollBody)>()
        .iter(world)
        .find_map(|(entity, body)| {
            matches!(body, MenuScrollBody::Page(PauseScreen::Plugins)).then_some(entity)
        })
        .unwrap();
    let rows: Vec<Entity> = world
        .query::<(Entity, &ViewerUiPanel, &Node)>()
        .iter(world)
        .filter(|(_, panel, node)| {
            matches!(panel, ViewerUiPanel::PluginRow(_)) && node.display != Display::None
        })
        .map(|(entity, ..)| entity)
        .collect();
    let view = rect(world, body);
    let whole = rows
        .iter()
        .filter(|row| rect(world, **row).max.y <= view.max.y + 0.5);
    (whole.count(), rows.len())
}

#[test]
fn eleven_plugins_fit_without_scrolling_in_a_large_window_and_scroll_in_a_small_one() {
    for size in [UVec2::new(5120, 1440), UVec2::new(1600, 1000)] {
        let mut app = page(size, 1.0, (0..11).map(plugin).collect());
        assert_eq!(rows_in_view(&mut app), (11, 11), "{size}");
    }
    let mut app = page(UVec2::new(960, 600), 1.0, (0..11).map(plugin).collect());
    let (whole, rows) = rows_in_view(&mut app);
    assert_eq!(rows, 11);
    assert_eq!(whole, 8);
}

#[test]
fn trouble_and_long_texts_leave_every_row_its_height() {
    let size = UVec2::new(960, 600);
    let height = |app: &mut App| {
        let row = key(app, ViewerUiButton::PluginOpen(0));
        let world = app.world();
        let line = world.get::<ChildOf>(row).unwrap().parent();
        let card = world.get::<ChildOf>(line).unwrap().parent();
        rect(world, card).height()
    };
    let mut app = page(size, 1.0, vec![plugin(0)]);
    let short = height(&mut app);
    let mut app = page(size, 1.0, vec![long_plugin(0)]);
    assert_eq!(height(&mut app), short);

    // Cut on its line, all of it is in the tip.
    let header = key(&mut app, ViewerUiButton::PluginOpen(0));
    let tip = &app.world().get::<crate::HoverTip>(header).unwrap().0;
    let whole = long_plugin(0);
    for text in [whole.name.as_str(), &whole.version, LONG_ERROR] {
        assert!(tip.lines().any(|line| line == text), "{tip}");
    }
    let world = app.world_mut();
    let shown: Vec<String> = world
        .query::<(&ViewerUiText, &Text)>()
        .iter(world)
        .filter(|(kind, _)| matches!(kind, ViewerUiText::PluginRowTitle(0)))
        .map(|(_, text)| text.0.clone())
        .collect();
    assert!(
        shown[0].ends_with('…') && shown[0].starts_with("Sem"),
        "{shown:?}"
    );
}

/// Checks the page at `size` physical pixels, at every display scale.
fn audit_page(size: UVec2) {
    for scale in [1.0, 1.25, 1.5, 2.0] {
        let mut app = page(size, scale, (0..14).map(long_plugin).collect());
        let audit = |app: &mut App, what: &str| {
            settle(app);
            let faults = app
                .world_mut()
                .run_system_once(|audit: LayoutAudit| audit.faults())
                .unwrap();
            assert!(faults.is_empty(), "{what} at {size}, {scale}: {faults:?}");
        };
        audit(&mut app, "at rest");
        let change = |app: &mut App, change: fn(&mut PluginsPanel)| {
            change(&mut app.world_mut().resource_mut::<PluginsPanel>());
        };
        change(&mut app, |panel| {
            panel.toggle_open(1);
            panel.toggle_detail(0, PluginDetail::Config);
        });
        audit(&mut app, "with settings open");
        change(&mut app, |panel| {
            panel.toggle_detail(1, PluginDetail::Logs);
            let id = panel.plugins()[1].id.clone();
            panel.set_logs(&id, vec![LONG_ERROR.to_owned(); 20]);
        });
        audit(&mut app, "with a log open");
        change(&mut app, |panel| {
            let id = panel.plugins()[0].id.clone();
            panel.begin_uninstall(0);
            panel.resolve_uninstall(&id, vec![LONG_NAME.to_owned(); 3], None);
        });
        audit(&mut app, "with a question");
    }
}

#[test]
fn the_page_passes_the_layout_audit_in_a_small_window() {
    audit_page(UVec2::new(960, 600));
}

#[test]
fn the_page_passes_the_layout_audit_in_a_window() {
    audit_page(UVec2::new(1600, 1000));
}

#[test]
fn the_page_passes_the_layout_audit_on_an_ultrawide_screen() {
    audit_page(UVec2::new(5120, 1440));
}

#[test]
fn tab_goes_through_a_row_and_its_keys_and_enter_opens_and_closes_it() {
    let mut app = page(SIZE, 1.0, (0..3).map(plugin).collect());
    let first = key(&mut app, ViewerUiButton::PluginOpen(0));
    tab_to(&mut app, first);
    let next = |app: &mut App| {
        tap(app, KeyCode::Tab);
        ringed_key(app)
    };
    assert_eq!(next(&mut app), Some(("switch", 0)));
    assert_eq!(next(&mut app), Some(("open", 1)));
    tap(&mut app, KeyCode::Enter);
    assert_eq!(ringed_key(&mut app), Some(("open", 1)));
    for name in ["switch", "logs", "restart", "uninstall"] {
        assert_eq!(next(&mut app), Some((name, 1)));
    }
    assert_eq!(next(&mut app), Some(("open", 2)));

    let second = key(&mut app, ViewerUiButton::PluginOpen(1));
    tab_to(&mut app, second);
    tap(&mut app, KeyCode::Enter);
    assert!(!app.world().resource::<PluginsPanel>().is_open(1));
    assert_eq!(next(&mut app), Some(("switch", 1)));
    assert_eq!(next(&mut app), Some(("open", 2)));
}

#[test]
fn a_new_list_keeps_the_focus_the_open_row_and_every_row_in_its_place() {
    let mut app = page(SIZE, 1.0, (0..6).map(plugin).collect());
    app.world_mut()
        .resource_mut::<PluginsPanel>()
        .toggle_detail(3, PluginDetail::Logs);
    settle(&mut app);
    let restart = key(&mut app, ViewerUiButton::PluginRestart(3));
    tab_to(&mut app, restart);
    let places = |app: &mut App| {
        let headers: Vec<Entity> = (0..6)
            .map(|row| key(app, ViewerUiButton::PluginOpen(row)))
            .collect();
        headers.map_rects(app)
    };
    let before = places(&mut app);

    // One failed, one is gone, one is new, and the log has lines.
    let mut plugins: Vec<PluginSummary> = (1..7).rev().map(plugin).collect();
    plugins[0].status = PluginStatus::Error;
    plugins[2].status = PluginStatus::Crashed;
    plugins[2].status_message = Some(LONG_ERROR.to_owned());
    show_list(&mut app, plugins);
    let id = plugin(3).id;
    app.world_mut()
        .resource_mut::<PluginsPanel>()
        .set_logs(&id, vec![LONG_ERROR.to_owned(); 5]);
    settle(&mut app);

    assert_eq!(places(&mut app), before);
    assert_eq!(ringed(&mut app), Some(restart));
    let panel = app.world().resource::<PluginsPanel>();
    assert!(panel.is_open(3));
    assert_eq!(panel.detail(), Some(&(id, PluginDetail::Logs)));
}

trait MapRects {
    fn map_rects(self, app: &App) -> Vec<Rect>;
}

impl MapRects for Vec<Entity> {
    fn map_rects(self, app: &App) -> Vec<Rect> {
        self.into_iter()
            .map(|entity| rect(app.world(), entity))
            .collect()
    }
}

#[test]
fn the_focus_stays_on_its_row_through_every_action() {
    let mut app = page(SIZE, 1.0, (0..4).map(plugin).collect());
    app.world_mut()
        .resource_mut::<PluginsPanel>()
        .toggle_open(1);
    settle(&mut app);
    requests(&mut app);
    let id = plugin(1).id;

    let restart = key(&mut app, ViewerUiButton::PluginRestart(1));
    tab_to(&mut app, restart);
    tap(&mut app, KeyCode::Enter);
    assert_eq!(ringed_key(&mut app), Some(("restart", 1)), "while it runs");
    // It takes no second press meanwhile.
    tap(&mut app, KeyCode::Enter);
    let restart = PluginsRequest::Restart {
        plugin_id: id.clone(),
    };
    assert_eq!(requests(&mut app), std::slice::from_ref(&restart));
    let answer = |app: &mut App, request: PluginsRequest, plugins: Vec<PluginSummary>| {
        let list = PluginsListResponse {
            plugins,
            rollback_available: false,
        };
        app.world_mut()
            .resource_mut::<PluginsPanel>()
            .changed(&request, list);
        settle(app);
    };
    answer(&mut app, restart, (0..4).map(plugin).collect());
    assert_eq!(
        ringed_key(&mut app),
        Some(("restart", 1)),
        "when it is done"
    );

    // Off: the keys for a plugin that runs go, the switch stays.
    let switch = key(&mut app, ViewerUiButton::PluginSwitch(1));
    tab_to(&mut app, switch);
    tap(&mut app, KeyCode::Space);
    assert_eq!(ringed(&mut app), Some(switch));
    app.world_mut()
        .resource_mut::<PluginsPanel>()
        .resolve_preview(&id, false, vec![], None);
    let mut plugins: Vec<PluginSummary> = (0..4).map(plugin).collect();
    plugins[1].enabled = false;
    plugins[1].status = PluginStatus::Disabled;
    let disable = PluginsRequest::Disable {
        plugin_id: id.clone(),
        cascade: false,
    };
    answer(&mut app, disable, plugins);
    assert_eq!(ringed(&mut app), Some(switch));

    // Uninstall asks, starting at Cancel, and leaves its row behind.
    let uninstall = key(&mut app, ViewerUiButton::PluginUninstall(1));
    tab_to(&mut app, uninstall);
    tap(&mut app, KeyCode::Enter);
    app.world_mut()
        .resource_mut::<PluginsPanel>()
        .resolve_uninstall(&id, vec![], None);
    settle(&mut app);
    assert_eq!(ringed_key(&mut app), Some(("cancel", 1)));
    let confirm = key(&mut app, ViewerUiButton::PluginConfirm(1));
    tab_to(&mut app, confirm);
    requests(&mut app);
    tap(&mut app, KeyCode::Enter);
    let uninstall = PluginsRequest::Uninstall { plugin_id: id };
    assert_eq!(requests(&mut app), std::slice::from_ref(&uninstall));
    assert_eq!(ringed_key(&mut app), Some(("uninstall", 1)));
    answer(&mut app, uninstall, [0, 2, 3].map(plugin).to_vec());
    assert_eq!(ringed_key(&mut app), Some(("uninstall", 1)));
}

/// Tabs to `control`, a frame each: a page has many keys.
fn tab_to(app: &mut App, control: Entity) {
    for _ in 0..200 {
        send(app, KeyCode::Tab, ButtonState::Pressed, false);
        app.update();
        send(app, KeyCode::Tab, ButtonState::Released, false);
        if ringed(app) == Some(control) {
            app.update();
            return;
        }
    }
    panic!("Tab never reaches {control}");
}

/// Uninstall is never where another key of a row is or was.
#[test]
fn uninstall_stands_apart_from_every_other_key() {
    let mut app = page(UVec2::new(960, 600), 1.0, vec![long_plugin(0), plugin(1)]);
    for row in 0..2 {
        app.world_mut()
            .resource_mut::<PluginsPanel>()
            .toggle_open(row);
    }
    settle(&mut app);
    let settings = key(&mut app, ViewerUiButton::PluginToggleConfig(0));
    let logs = key(&mut app, ViewerUiButton::PluginToggleLogs(0));
    let gap = rect(app.world(), logs).min.x - rect(app.world(), settings).max.x;
    assert_eq!(gap, 6.0);
    for row in 0..2 {
        let uninstall = key(&mut app, ViewerUiButton::PluginUninstall(row));
        let uninstall = rect(app.world(), uninstall);
        for other in [
            ViewerUiButton::PluginToggleConfig(0),
            ViewerUiButton::PluginToggleLogs(0),
            ViewerUiButton::PluginRestart(0),
            ViewerUiButton::PluginToggleLogs(1),
            ViewerUiButton::PluginRestart(1),
        ] {
            let other = key(&mut app, other);
            let other = rect(app.world(), other);
            assert!(
                other.max.x + 24.0 <= uninstall.min.x,
                "{other:?} {uninstall:?}"
            );
        }
    }
}

/// More than one page of plugins; the first has settings.
fn two_pages() -> Vec<PluginSummary> {
    let mut plugins: Vec<PluginSummary> = (0..17).map(plugin).collect();
    plugins[0].config_panel = long_plugin(0).config_panel;
    plugins
}

fn page_step(app: &mut App, step: crate::Step) -> Entity {
    let wanted = format!("{:?}", ViewerUiButton::PluginsPage(step));
    let world = app.world_mut();
    world
        .query_filtered::<(Entity, &ViewerUiButton), With<Button>>()
        .iter(world)
        .find_map(|(entity, button)| (format!("{button:?}") == wanted).then_some(entity))
        .unwrap()
}

/// Whether `panel` and everything it is in shows.
fn is_shown(app: &mut App, wanted: fn(&ViewerUiPanel) -> bool) -> bool {
    let world = app.world_mut();
    let mut next = world
        .query::<(Entity, &ViewerUiPanel)>()
        .iter(world)
        .find_map(|(entity, panel)| wanted(panel).then_some(entity));
    while let Some(entity) = next {
        let node = world.get::<Node>(entity);
        if node.is_some_and(|node| node.display == Display::None) {
            return false;
        }
        next = world.get::<ChildOf>(entity).map(ChildOf::parent);
    }
    true
}

#[test]
fn a_form_or_log_stays_on_the_page_of_its_plugin() {
    let is_detail = |panel: &ViewerUiPanel| matches!(panel, ViewerUiPanel::PluginDetail);
    let mut app = page(SIZE, 1.0, two_pages());
    let mut panel = app.world_mut().resource_mut::<PluginsPanel>();
    panel.toggle_detail(0, PluginDetail::Config);
    panel.press_field_choice(1, 0);
    assert!(panel.config_edited());
    settle(&mut app);
    assert!(is_shown(&mut app, is_detail));

    let turn = |app: &mut App, step| {
        let key = page_step(app, step);
        click(app, key);
        settle(app);
    };
    turn(&mut app, crate::Step::Higher);
    app.world_mut()
        .resource_mut::<PluginsPanel>()
        .toggle_open(0);
    settle(&mut app);
    requests(&mut app);
    assert!(!is_shown(&mut app, is_detail));
    let save = button(&mut app, ViewerUiButton::PluginSaveConfig);
    click(&mut app, save);
    assert_eq!(requests(&mut app), []);

    // Back on its page it is as it was.
    turn(&mut app, crate::Step::Lower);
    assert!(is_shown(&mut app, is_detail));
    let mut panel = app.world_mut().resource_mut::<PluginsPanel>();
    assert!(panel.config_edited());

    // A log on the other page asks for nothing.
    panel.toggle_detail(0, PluginDetail::Logs);
    turn(&mut app, crate::Step::Higher);
    requests(&mut app);
    app.world_mut()
        .resource_mut::<PluginsPanel>()
        .tick(1e9, true);
    assert_eq!(requests(&mut app), []);
}

#[test]
fn a_dimmed_key_takes_no_click() {
    let mut plugins: Vec<PluginSummary> = (0..3).map(plugin).collect();
    plugins[0].viewer_modules = vec![spatial_api::ViewerModuleSummary {
        id: "panel".to_owned(),
        label: "Panel".to_owned(),
        surfaces: Vec::new(),
        error: None,
    }];
    let mut app = page(SIZE, 1.0, plugins);
    let id = plugin(2).id;
    let mut panel = app.world_mut().resource_mut::<PluginsPanel>();
    panel.toggle_open(0);
    panel.begin_uninstall(2);
    panel.resolve_uninstall(&id, vec![], None);
    settle(&mut app);
    requests(&mut app);
    let is_untouched = |app: &mut App, pressed: ViewerUiButton| {
        let pressed_key = key(app, pressed);
        click(app, pressed_key);
        settle(app);
        assert_eq!(requests(app), [], "{pressed:?}");
        let mut panel = app.world_mut().resource_mut::<PluginsPanel>();
        assert_eq!(panel.take_commands(), [], "{pressed:?}");
        assert!(panel.pending_uninstall().is_some(), "{pressed:?}");
    };
    for pressed in [
        ViewerUiButton::PluginReloadViewerModule(0),
        ViewerUiButton::PluginRestart(0),
        ViewerUiButton::PluginSwitch(0),
        ViewerUiButton::PluginUninstall(0),
    ] {
        is_untouched(&mut app, pressed);
    }
    app.world_mut()
        .resource_mut::<PluginsPanel>()
        .set_connected(false);
    settle(&mut app);
    is_untouched(&mut app, ViewerUiButton::PluginConfirm(2));
}

#[test]
fn turning_the_page_keeps_the_focus_on_the_key_that_turns_it() {
    let mut app = page(SIZE, 1.0, two_pages());
    for step in [crate::Step::Higher, crate::Step::Lower] {
        let turn = page_step(&mut app, step);
        tab_to(&mut app, turn);
        tap(&mut app, KeyCode::Enter);
        settle(&mut app);
        assert_eq!(ringed(&mut app), Some(turn), "{step:?}");
    }
}

#[test]
fn a_built_in_that_goes_keeps_the_focus_and_shows_no_key_it_had_not() {
    let builtin = |index| PluginSummary {
        id: format!("builtin:p{index}"),
        builtin: true,
        ..plugin(index)
    };
    let mut app = page(SIZE, 1.0, (0..4).map(builtin).collect());
    app.world_mut()
        .resource_mut::<PluginsPanel>()
        .toggle_open(1);
    settle(&mut app);
    let restart = key(&mut app, ViewerUiButton::PluginRestart(1));
    tab_to(&mut app, restart);
    show_list(&mut app, [0, 2, 3].map(builtin).to_vec());
    assert_eq!(ringed_key(&mut app), Some(("restart", 1)));
    let uninstall = key(&mut app, ViewerUiButton::PluginUninstall(1));
    let node = app.world().get::<Node>(uninstall).unwrap();
    assert_eq!(node.display, Display::None);
}
