//! Runs the plugins screen's requests against the host.
//!
//! Every call goes out on a thread of its own and its answer is read on a
//! later frame, so a slow or stuck host never stalls the window. One request
//! runs at a time, in the order the screen queued them; a log refresh runs
//! alongside nothing else but never makes the screen wait on it.

use std::collections::VecDeque;

use bevy::{
    prelude::*,
    winit::{EventLoopProxyWrapper, WinitUserEvent},
};
use crossbeam_channel::{bounded, Receiver, TryRecvError};
use spatial_api::{
    PluginPreviewOp, PluginPreviewRequest, PluginPreviewResponse, PluginsListResponse,
    SpatialApiClient,
};
use spatial_viewer_ui::{PluginsPanel, PluginsRequest};

use crate::{
    arrangement_store::ArrangementStore, session_stream::SessionStreamTask, ExplorerScene,
};

/// What a finished request brings back.
enum Outcome {
    List(Result<PluginsListResponse, String>),
    Preview {
        plugin_id: String,
        enable: bool,
        result: Result<PluginPreviewResponse, String>,
    },
    Changed {
        message: String,
        result: Result<PluginsListResponse, String>,
    },
    Configured {
        plugin_id: String,
        result: Result<PluginsListResponse, String>,
    },
    Logs {
        plugin_id: String,
        result: Result<Vec<String>, String>,
    },
}

struct InFlight {
    outcome: Receiver<Outcome>,
    /// A log refresh, which the screen does not wait on.
    quiet: bool,
}

#[derive(Resource, Default)]
pub(crate) struct PluginsClientTask {
    queue: VecDeque<PluginsRequest>,
    in_flight: Option<InFlight>,
}

/// The union of the plugins a change reaches and the ones that block it.
fn reached_plugins(preview: &PluginPreviewResponse) -> Vec<String> {
    let mut reached = preview.affected_dependents.clone();
    for blocker in &preview.blocked_by_dependents {
        if !reached.contains(blocker) {
            reached.push(blocker.clone());
        }
    }
    reached
}

fn run(client: SpatialApiClient, request: PluginsRequest) -> Outcome {
    match request {
        PluginsRequest::List => Outcome::List(client.list_plugins()),
        PluginsRequest::Preview { plugin_id, op } => {
            let result = client.preview_plugins(&PluginPreviewRequest {
                op,
                plugin_ids: vec![plugin_id.clone()],
                plan_id: None,
            });
            Outcome::Preview {
                plugin_id,
                enable: op == PluginPreviewOp::Enable,
                result,
            }
        }
        PluginsRequest::Enable { plugin_id } => Outcome::Changed {
            message: format!("Enabled {plugin_id}."),
            result: client.enable_plugin(&plugin_id),
        },
        PluginsRequest::Disable { plugin_id, cascade } => Outcome::Changed {
            message: format!("Disabled {plugin_id}."),
            result: client.disable_plugin(&plugin_id, cascade),
        },
        PluginsRequest::Restart { plugin_id } => Outcome::Changed {
            message: format!("Restarted {plugin_id}."),
            result: client.restart_plugin(&plugin_id),
        },
        PluginsRequest::Configure { plugin_id, values } => Outcome::Configured {
            result: client.configure_plugin(&plugin_id, values),
            plugin_id,
        },
        PluginsRequest::Logs { plugin_id } => Outcome::Logs {
            result: client.plugin_logs(&plugin_id).map(|logs| logs.lines),
            plugin_id,
        },
    }
}

fn is_quiet(request: &PluginsRequest) -> bool {
    matches!(request, PluginsRequest::Logs { .. })
}

/// Hands the screen's requests to the host and its answers back.
pub(crate) fn drive_plugins(
    mut panel: ResMut<PluginsPanel>,
    mut task: ResMut<PluginsClientTask>,
    scene: Res<ExplorerScene>,
    arrangements: Res<ArrangementStore>,
    mut session: Option<ResMut<SessionStreamTask>>,
    proxy: Option<Res<EventLoopProxyWrapper>>,
) {
    let connected = session.as_deref().is_some_and(SessionStreamTask::connected);
    if panel.connected() != connected {
        panel.set_connected(connected);
    }
    let requests = panel.take_requests();
    if !connected {
        // Nothing can answer; the screen says it is not connected.
        task.queue.clear();
    } else {
        for request in requests {
            if !task.queue.contains(&request) {
                task.queue.push_back(request);
            }
        }
    }

    if let Some(flight) = &task.in_flight {
        match flight.outcome.try_recv() {
            Ok(outcome) => {
                task.in_flight = None;
                apply_outcome(&mut panel, &arrangements, session.as_deref_mut(), outcome);
            }
            Err(TryRecvError::Empty) => {}
            Err(TryRecvError::Disconnected) => {
                task.in_flight = None;
                panel.fail("The plugin request ended unexpectedly.");
            }
        }
    }

    if task.in_flight.is_none() {
        if let Some(request) = task.queue.pop_front() {
            let quiet = is_quiet(&request);
            let client = scene.client.clone();
            let wake = proxy.map(|proxy| (**proxy).clone());
            let (send, outcome) = bounded(1);
            std::thread::spawn(move || {
                let _ = send.send(run(client, request));
                if let Some(wake) = wake {
                    let _ = wake.send_event(WinitUserEvent::WakeUp);
                }
            });
            task.in_flight = Some(InFlight { outcome, quiet });
        }
    }
    let busy = task.in_flight.as_ref().is_some_and(|flight| !flight.quiet);
    panel.set_busy(busy);
}

fn apply_outcome(
    panel: &mut PluginsPanel,
    arrangements: &ArrangementStore,
    session: Option<&mut SessionStreamTask>,
    outcome: Outcome,
) {
    match outcome {
        Outcome::List(Ok(list)) => panel.show_list(list),
        Outcome::List(Err(error)) => panel.fail(error),
        Outcome::Preview {
            plugin_id,
            enable,
            result: Ok(preview),
        } => {
            let loss = arrangements.arrangement_loss(&preview);
            panel.resolve_preview(
                &plugin_id,
                enable,
                reached_plugins(&preview),
                loss.message(),
            );
        }
        Outcome::Preview {
            plugin_id,
            result: Err(error),
            ..
        } => panel.fail(format!("Could not check {plugin_id}: {error}")),
        Outcome::Changed {
            message,
            result: Ok(list),
        } => panel.changed(list, message),
        Outcome::Changed {
            result: Err(error), ..
        } => panel.fail(error),
        Outcome::Configured {
            plugin_id,
            result: Ok(list),
        } => panel.config_saved(&plugin_id, list),
        Outcome::Configured {
            result: Err(error), ..
        } => panel.fail(error),
        Outcome::Logs {
            plugin_id,
            result: Ok(lines),
        } => panel.set_logs(&plugin_id, lines),
        Outcome::Logs {
            plugin_id,
            result: Err(error),
        } => panel.fail(format!("Could not read the log of {plugin_id}: {error}")),
    }
    if panel.take_projection_refresh() {
        if let Some(session) = session {
            session.request_refresh();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use spatial_api::{
        ControlValue, ControlValues, PluginRole, PluginRuntimeKind, PluginStatus, PluginSummary,
        SourceEntry, ViewKeyInput,
    };
    use std::{
        io::{BufRead, BufReader, Write},
        net::TcpListener,
        time::{Duration, Instant},
    };

    fn summary(id: &str, enabled: bool) -> PluginSummary {
        PluginSummary {
            id: id.to_owned(),
            alias: id.to_owned(),
            name: id.to_owned(),
            version: "1".to_owned(),
            description: String::new(),
            runtime: PluginRuntimeKind::Rust,
            roles: vec![PluginRole::Layout],
            enabled,
            builtin: true,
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

    fn ready_panel(plugins: Vec<PluginSummary>) -> PluginsPanel {
        let mut panel = PluginsPanel::default();
        panel.set_supported(true);
        panel.set_connected(true);
        panel.show_list(PluginsListResponse {
            plugins,
            rollback_available: false,
        });
        panel
    }

    #[test]
    fn a_preview_that_strands_saved_arrangements_waits_for_confirmation() {
        let mut arrangements = ArrangementStore::in_memory();
        let stranded = ViewKeyInput {
            sources: vec![SourceEntry {
                plugin_id: "core.local_fs".to_owned(),
                entry_id: String::new(),
                config: ControlValues::from([("p".to_owned(), ControlValue::Bool(true))]),
            }],
            layout_id: "embeddings".to_owned(),
            view_values: ControlValues::new(),
        }
        .canonical_json();
        arrangements.insert_test_view(stranded);
        let mut panel = ready_panel(vec![summary("embeddings", true)]);
        panel.begin_toggle(0, false);
        panel.take_requests();
        let preview = PluginPreviewResponse {
            proposed_layout_ids: vec!["shapes".to_owned()],
            affected_dependents: vec!["viewer-tools".to_owned()],
            blocked_by_dependents: vec!["viewer-tools".to_owned(), "extra".to_owned()],
            ..Default::default()
        };
        assert_eq!(reached_plugins(&preview), ["viewer-tools", "extra"]);
        apply_outcome(
            &mut panel,
            &arrangements,
            None,
            Outcome::Preview {
                plugin_id: "embeddings".to_owned(),
                enable: false,
                result: Ok(preview),
            },
        );
        let pending = panel.confirmation().expect("asks first");
        assert_eq!(pending.dependents, ["viewer-tools", "extra"]);
        assert_eq!(
            pending.arrangement_loss.as_deref(),
            Some("1 saved arrangements (0 cameras) won't carry over")
        );
        assert!(panel.take_requests().is_empty());
    }

    #[test]
    fn a_preview_with_nothing_lost_enables_straight_away_and_changes_ask_for_a_refresh() {
        let arrangements = ArrangementStore::in_memory();
        let mut panel = ready_panel(vec![summary("a", false)]);
        panel.begin_toggle(0, true);
        panel.take_requests();
        apply_outcome(
            &mut panel,
            &arrangements,
            None,
            Outcome::Preview {
                plugin_id: "a".to_owned(),
                enable: true,
                result: Ok(PluginPreviewResponse::default()),
            },
        );
        assert_eq!(
            panel.take_requests(),
            vec![PluginsRequest::Enable {
                plugin_id: "a".to_owned()
            }]
        );
        apply_outcome(
            &mut panel,
            &arrangements,
            None,
            Outcome::Changed {
                message: "Enabled a.".to_owned(),
                result: Ok(PluginsListResponse {
                    plugins: vec![summary("a", true)],
                    rollback_available: false,
                }),
            },
        );
        assert!(panel.plugins()[0].enabled);
        // The refresh request was spent on the (absent) session.
        assert!(!panel.take_projection_refresh());
    }

    #[test]
    fn requests_run_in_the_background_and_carry_the_token() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let client = SpatialApiClient::new(format!("http://{}", listener.local_addr().unwrap()))
            .with_token("launch-token");
        let server = std::thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            let mut head = String::new();
            let mut reader = BufReader::new(socket.try_clone().unwrap());
            loop {
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                if line == "\r\n" {
                    break;
                }
                head.push_str(&line);
            }
            assert!(head.starts_with("GET /plugins "), "{head}");
            assert!(
                head.to_ascii_lowercase()
                    .contains("x-spatial-token: launch-token"),
                "{head}"
            );
            let body = r#"{"plugins":[],"rollback_available":false}"#;
            write!(
                socket,
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            )
            .unwrap();
        });
        let (send, outcome) = bounded(1);
        std::thread::spawn(move || {
            let _ = send.send(run(client, PluginsRequest::List));
        });
        let deadline = Instant::now() + Duration::from_secs(5);
        let outcome = loop {
            match outcome.try_recv() {
                Ok(outcome) => break outcome,
                Err(_) => {
                    assert!(Instant::now() < deadline);
                    std::thread::sleep(Duration::from_millis(5));
                }
            }
        };
        assert!(matches!(outcome, Outcome::List(Ok(list)) if list.plugins.is_empty()));
        server.join().unwrap();
    }
}
