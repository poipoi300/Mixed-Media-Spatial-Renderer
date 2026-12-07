#![cfg(unix)]

use std::fs;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use spatial_host::server::Host;
use spatial_sdk::api::{
    ControlValue, ControlValues, PluginStatus, ProjectionRequest, SpatialApiClient,
    CAPABILITY_PANEL_V2,
};
use tiny_http::Server;

#[test]
fn host_projects_with_the_bundled_worker_and_falls_back_when_disabled() {
    const TOKEN: &str = "layout-fixture-token";
    let scratch = tempfile::tempdir().unwrap();
    let plugins = scratch.path().join("plugins");
    let plugin = plugins.join("dimensions");
    let media = scratch.path().join("media");
    fs::create_dir_all(&plugin).unwrap();
    fs::create_dir(&media).unwrap();
    fs::write(
        plugin.join("spatial-plugin.toml"),
        include_str!("../spatial-plugin.toml"),
    )
    .unwrap();
    fs::copy(
        env!("CARGO_BIN_EXE_spatial-plugin-dimensions"),
        plugin.join("spatial-plugin-dimensions"),
    )
    .unwrap();
    for name in ["a.png", "b.png", "c.png"] {
        fs::write(media.join(name), []).unwrap();
    }
    let listener = Server::http("127.0.0.1:0").unwrap();
    let address = listener.server_addr().to_ip().unwrap();
    let host = Host::new(
        TOKEN.into(),
        &scratch.path().join("state"),
        Some(&plugins),
        &[],
    )
    .unwrap();
    let stopped = Arc::new(AtomicBool::new(false));

    // Join the listener and its host even if an assertion in the client fails.
    std::thread::scope(|scope| {
        let _stop = StopListener(Arc::clone(&stopped));
        scope.spawn(move || {
            while !stopped.load(Ordering::Acquire) {
                if let Some(request) = listener.recv_timeout(Duration::from_millis(50)).unwrap() {
                    host.handle(request, address).unwrap();
                }
            }
        });

        let client = SpatialApiClient::new(format!("http://{address}")).with_token(TOKEN);
        let controls: ControlValues = [
            (
                "__layout".into(),
                ControlValue::Text("dimensions::dimensions".into()),
            ),
            (
                "dimensions::x_axis".into(),
                ControlValue::Text("std.path".into()),
            ),
        ]
        .into();
        let request = ProjectionRequest::new(50)
            .with_client_capabilities(vec![CAPABILITY_PANEL_V2.into()])
            .with_roots(vec![media.to_string_lossy().into_owned()])
            .with_controls(controls, None);
        let projected = client.projection(&request).unwrap();
        let axis = projected.panel.find("dimensions::x_axis").unwrap();
        assert_eq!(axis.value().unwrap().as_text(), "std.path");
        assert_eq!(projected.projection.points.len(), 3);
        for point in &projected.projection.points {
            assert!(point.group.is_some());
            assert_eq!(
                point.coordinate_labels[0].as_deref(),
                Some(point.path.as_str())
            );
        }
        let list = client.list_plugins().unwrap();
        assert!(list.plugins.iter().any(|plugin| {
            plugin.id == "builtin:dimensions"
                && plugin.builtin
                && plugin.status == PluginStatus::Running
        }));

        let list = client.disable_plugin("builtin:dimensions", false).unwrap();
        assert!(list
            .plugins
            .iter()
            .any(|plugin| plugin.id == "builtin:dimensions" && !plugin.enabled));
        let fallback = client.projection(&request).unwrap();
        assert_eq!(
            fallback
                .panel
                .find("__layout")
                .unwrap()
                .value()
                .unwrap()
                .as_text(),
            "core.grid"
        );
        assert_eq!(fallback.projection.points.len(), 3);
        assert!(fallback
            .projection
            .points
            .iter()
            .all(|point| point.group.is_none()));
    });
}

struct StopListener(Arc<AtomicBool>);

impl Drop for StopListener {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Release);
    }
}
