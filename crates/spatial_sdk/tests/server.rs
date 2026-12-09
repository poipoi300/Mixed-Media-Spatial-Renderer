use std::net::TcpListener;

use serde_json::json;
use spatial_sdk::protocol::*;
use spatial_sdk::{cleanup_old_cache_versions, connect_tcp};

#[test]
fn tcp_authentication_is_the_first_frame() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let client = connect_tcp(listener.local_addr().unwrap(), "one-time-token").unwrap();
    let (mut host, _) = listener.accept().unwrap();
    host.set_read_timeout(Some(std::time::Duration::from_secs(2)))
        .unwrap();
    let received = read_frame(&mut host, None)
        .unwrap()
        .unwrap()
        .decode_json_rpc()
        .unwrap();
    assert_eq!(
        received,
        RpcMessage::Notification(RpcNotification::new(
            "plugin.auth",
            json!({ "token": "one-time-token" })
        )),
    );
    drop(client);
}

#[test]
fn cleans_superseded_cache_entries_and_keeps_current_version() {
    let cache = tempfile::tempdir().unwrap();
    let elsewhere = tempfile::tempdir().unwrap();
    let root = cache.path();
    std::fs::create_dir(root.join("2")).unwrap();
    std::fs::create_dir(root.join("1")).unwrap();
    std::fs::write(root.join("1/file"), b"old").unwrap();
    std::fs::write(root.join("legacy"), b"old").unwrap();
    std::fs::write(elsewhere.path().join("keep"), b"current").unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink(elsewhere.path(), root.join("old-link")).unwrap();

    assert!(cleanup_old_cache_versions(root, "../other").is_err());
    let expected = if cfg!(unix) { 3 } else { 2 };
    assert_eq!(cleanup_old_cache_versions(root, "2").unwrap(), expected);
    assert_eq!(cleanup_old_cache_versions(root, "2").unwrap(), 0);
    assert!(root.join("2").is_dir());
    assert!(elsewhere.path().join("keep").is_file());
}

#[cfg(unix)]
mod unix {
    use std::net::Shutdown;
    use std::os::unix::net::UnixStream;
    use std::sync::mpsc;
    use std::thread;
    use std::time::Duration;

    use serde_json::{json, Value};
    use spatial_sdk::protocol::content::methods::*;
    use spatial_sdk::protocol::*;
    use spatial_sdk::*;

    const WAIT: Duration = Duration::from_secs(3);

    struct Session {
        stream: UnixStream,
        server: thread::JoinHandle<Result<()>>,
    }

    impl Session {
        fn spawn(server: PluginServer) -> Self {
            let (stream, peer) = UnixStream::pair().unwrap();
            stream.set_read_timeout(Some(WAIT)).unwrap();
            let reader = peer.try_clone().unwrap();
            let server = thread::spawn(move || server.run_over_streams(reader, peer));
            Self { stream, server }
        }

        fn send(&mut self, message: RpcMessage) {
            write_json_rpc(&mut self.stream, &message).unwrap();
        }

        fn request(&mut self, id: u64, method: &str, params: Value) {
            self.send(RpcMessage::Request(RpcRequest::new(id, method, params)));
        }

        fn notify(&mut self, method: &str, params: Value) {
            self.send(RpcMessage::Notification(RpcNotification::new(
                method, params,
            )));
        }

        fn next(&mut self) -> RpcMessage {
            read_frame(&mut self.stream, None)
                .unwrap()
                .unwrap()
                .decode_json_rpc()
                .unwrap()
        }

        fn response(&mut self, id: u64) -> RpcResponse {
            let RpcMessage::Response(response) = self.next() else {
                panic!("expected response")
            };
            assert_eq!(response.id, RpcId::Number(id));
            response
        }

        fn ok(&mut self, id: u64) -> Value {
            let response = self.response(id);
            assert_eq!(response.error, None);
            response.result.unwrap_or(Value::Null)
        }

        fn finish(mut self) {
            self.request(900, PLUGIN_SHUTDOWN, Value::Null);
            self.ok(900);
            self.stream.shutdown(Shutdown::Both).unwrap();
            self.server.join().unwrap().unwrap();
        }
    }

    struct Lifecycle;

    impl PluginLifecycle for Lifecycle {
        fn plugin_version(&self) -> &str {
            "1.2.3"
        }

        fn capabilities(&self) -> Vec<String> {
            vec!["enricher".into(), "layout".into()]
        }

        fn cache_version(&self) -> Option<&str> {
            Some("4")
        }

        fn configure(&self, ctx: &PluginContext, params: PluginConfigureParams) -> Result<()> {
            assert_eq!(ctx.plugin_id(), "builtin:test");
            assert_eq!(ctx.alias(), "test");
            assert_eq!(ctx.plugin_dir(), std::path::Path::new("/plugin"));
            assert_eq!(ctx.data_dir(), std::path::Path::new("/data"));
            assert_eq!(params.config_rev, 18);
            Ok(())
        }

        fn health(&self, ctx: &PluginContext) -> Result<PluginHealthResult> {
            Ok(PluginHealthResult {
                ok: ctx.config_rev() == 18 && ctx.last_yield_ack() == 6,
                message: None,
            })
        }
    }

    struct Echo;
    impl EnricherHandler for Echo {
        fn enrich(
            &self,
            _: &PluginContext,
            _: &CancelToken,
            batch: EnrichBatchParams,
        ) -> Result<EnrichBatchResult> {
            let results = batch
                .items
                .iter()
                .map(|item| item_result(item).with_score("warm", 0.25))
                .collect();
            Ok(EnrichBatchResult {
                results,
                ..EnrichBatchResult::default()
            })
        }
    }

    struct Project;
    impl LayoutHandler for Project {
        fn project(
            &self,
            _: &PluginContext,
            _: &CancelToken,
            params: LayoutProjectParams,
            attachments: AttachmentMap,
        ) -> Result<LayoutProjectResult> {
            let numeric = attachments.numeric(&params.facet_columns[0])?;
            assert_eq!(numeric[1], None);
            assert_eq!(
                attachments.categorical(&params.facet_columns[1])?,
                [Some("a"), None]
            );
            assert_eq!(
                attachments.categorical(&params.facet_columns[2])?,
                [None, Some("b")]
            );
            Ok(LayoutProjectResult {
                frame_id: params.layout_id,
                points: vec![LayoutPointOutput {
                    item_id: params.item_ids[0],
                    position: [numeric[0].unwrap(), 0., 0.],
                    group: None,
                    coordinate_labels: [None, None, None],
                    mutable_position: false,
                }],
                ..LayoutProjectResult::default()
            })
        }
    }

    fn batch() -> Value {
        json!({
            "enricher_id": "test", "request_id": 500, "items": [{
                "item_id": 91, "item_key": "plugin:builtin:test:91", "item_rev": 2, "gen": "gen-2",
                "repr": {"role": "primary", "mime": "text/plain", "access": {"kind": "inline_text", "text": "hi"}}
            }]
        })
    }

    fn projection(id: u64) -> Value {
        json!({
            "layout_id": format!("layout-{id}"),
            "item_ids": [id, id + 1], "offset": 0, "limit": 2,
            "facet_columns": [
                {"encoding": "numeric_f32", "key": "size", "display_name": "Size", "attachment_id": 0, "len": 2},
                {"encoding": "categorical", "key": "name", "display_name": "Name", "dict": ["a"], "codes_attachment_id": 1, "null_code": 99, "len": 2},
                {"encoding": "categorical_inline", "key": "label", "display_name": "Label", "dict": ["b"], "codes": [99, 0], "null_code": 99}
            ]
        })
    }

    #[test]
    fn lifecycle_enrich_and_interleaved_layout_attachments_round_trip() {
        let server = PluginServer::new(Lifecycle)
            .with_identity(PluginIdentity {
                plugin_dir: "/plugin".into(),
                ..PluginIdentity::default()
            })
            .with_enricher(Echo)
            .with_layout(Project);
        let mut session = Session::spawn(server);
        session.request(1, PLUGIN_HELLO, json!({
            "protocol_version": PROTOCOL_VERSION, "host_version": "test", "plugin_id": "builtin:test", "alias": "test", "data_dir": "/data"
        }));
        let hello: PluginHelloResult = serde_json::from_value(session.ok(1)).unwrap();
        assert_eq!(hello.plugin_version, "1.2.3");
        assert_eq!(hello.capabilities, ["enricher", "layout"]);
        assert_eq!(hello.cache_version.as_deref(), Some("4"));
        session.request(2, PLUGIN_CONFIGURE, json!({"config_rev": 18}));
        session.ok(2);
        session.notify("host.yield_ack", json!({"seq": 6}));
        session.request(3, PLUGIN_HEALTH, Value::Null);
        assert_eq!(session.ok(3), json!({"ok": true}));
        session.request(4, ENRICH_BATCH, batch());
        let enriched: EnrichBatchResult = serde_json::from_value(session.ok(4)).unwrap();
        let item = &enriched.results[0];
        assert_eq!(
            (item.item_id, item.request_id, item.gen.as_str()),
            (91, 500, "gen-2")
        );
        assert_eq!(item.scores["warm"], 0.25);

        for id in [42, 43] {
            write_binary_attachment(
                &mut session.stream,
                id,
                0,
                &encode_f32_le(&[id as f32, f32::NAN]),
            )
            .unwrap();
        }
        session.request(7, PLUGIN_HEARTBEAT, Value::Null);
        session.ok(7);
        for id in [43, 42] {
            write_binary_attachment(&mut session.stream, id, 1, &encode_u32_le(&[0, 99])).unwrap();
            session.request(id, LAYOUT_PROJECT, projection(id));
        }
        let mut seen = Vec::new();
        for _ in 0..2 {
            let RpcMessage::Response(response) = session.next() else {
                panic!("expected layout response")
            };
            let id = response.id.as_u64().unwrap();
            let projected: LayoutProjectResult =
                serde_json::from_value(response.result.unwrap()).unwrap();
            assert_eq!(projected.points[0].item_id, id);
            assert_eq!(projected.points[0].position, [id as f32, 0.0, 0.0]);
            seen.push(id);
        }
        seen.sort_unstable();
        assert_eq!(seen, [42, 43]);
        session.finish();
    }

    struct Slow(mpsc::Sender<()>);
    impl EnricherHandler for Slow {
        fn enrich(
            &self,
            _: &PluginContext,
            cancel: &CancelToken,
            _: EnrichBatchParams,
        ) -> Result<EnrichBatchResult> {
            self.0.send(())?;
            for _ in 0..500 {
                cancel.check()?;
                thread::sleep(Duration::from_millis(10));
            }
            panic!("request was never cancelled")
        }
    }

    #[test]
    fn heartbeat_and_cancellation_pass_an_active_handler() {
        let (started, wait) = mpsc::channel();
        let mut session = Session::spawn(PluginServer::new(Lifecycle).with_enricher(Slow(started)));
        session.request(1, ENRICH_BATCH, batch());
        wait.recv_timeout(WAIT).unwrap();
        session.request(2, PLUGIN_HEARTBEAT, Value::Null);
        session.ok(2);
        session.notify(CANCEL_REQUEST, json!({"request_id": 1}));
        assert_eq!(session.response(1).error.unwrap().code, RpcError::CANCELLED);
        session.finish();
    }

    struct Source;
    impl SourceHandler for Source {
        fn ingest(
            &self,
            ctx: &PluginContext,
            _: &CancelToken,
            params: SourceIngestParams,
        ) -> Result<()> {
            for seq in [0, 1] {
                ctx.send_source_items(SourceItemsBatchParams {
                    ingest_id: params.ingest_id,
                    seq,
                    items: Vec::new(),
                    removals: Vec::new(),
                    progress_message: None,
                    warnings: Vec::new(),
                    complete: seq == 1,
                })?;
            }
            Ok(())
        }
    }

    fn expect_items(session: &mut Session, seq: u64) {
        let RpcMessage::Notification(notification) = session.next() else {
            panic!("expected source items")
        };
        assert_eq!(notification.method, SOURCE_ITEMS);
        assert_eq!(notification.params["seq"], seq);
    }

    #[test]
    fn source_ingest_waits_for_its_own_credit_and_can_be_cancelled() {
        let mut session = Session::spawn(PluginServer::new(Lifecycle).with_source(Source));
        session.request(
            1,
            SOURCE_INGEST,
            json!({"ingest_id": 9, "entries": [], "credit_window": 1}),
        );
        expect_items(&mut session, 0);

        session.notify("source.credit", json!({"ingest_id": 8, "credits": 1}));
        session.request(2, PLUGIN_HEARTBEAT, Value::Null);
        session.ok(2);

        session.notify("source.credit", json!({"ingest_id": 9, "credits": 1}));
        expect_items(&mut session, 1);
        session.ok(1);

        session.request(
            3,
            SOURCE_INGEST,
            json!({"ingest_id": 10, "entries": [], "credit_window": 1}),
        );
        expect_items(&mut session, 0);
        session.notify(CANCEL_REQUEST, json!({"request_id": 3}));
        assert_eq!(session.response(3).error.unwrap().code, RpcError::CANCELLED);
        session.finish();
    }
    /// Returns a reply over the frame limit unless asked for one item.
    struct Bulky;
    impl LayoutHandler for Bulky {
        fn project(
            &self,
            _: &PluginContext,
            _: &CancelToken,
            params: LayoutProjectParams,
            _: AttachmentMap,
        ) -> Result<LayoutProjectResult> {
            let summary = if params.limit > 1 {
                "x".repeat(MAX_FRAME_BYTES)
            } else {
                String::new()
            };
            Ok(LayoutProjectResult {
                frame_id: params.layout_id,
                summary,
                ..LayoutProjectResult::default()
            })
        }
    }

    #[test]
    fn an_oversized_reply_reports_a_typed_frame_error() {
        let server = PluginServer::new(Lifecycle)
            .with_identity(PluginIdentity {
                plugin_dir: "/plugin".into(),
                ..PluginIdentity::default()
            })
            .with_layout(Bulky);
        let mut session = Session::spawn(server);
        session.request(1, PLUGIN_HELLO, json!({
            "protocol_version": PROTOCOL_VERSION, "host_version": "test", "plugin_id": "builtin:test", "alias": "test", "data_dir": "/data"
        }));
        session.ok(1);
        session.request(2, PLUGIN_CONFIGURE, json!({"config_rev": 18}));
        session.ok(2);
        let layout = |limit: usize| json!({"layout_id": "bulky", "item_ids": [1, 2], "offset": 0, "limit": limit});
        session.request(3, LAYOUT_PROJECT, layout(2));
        let error = session.response(3).error.unwrap();
        assert_eq!(error.code, RpcError::FRAME_TOO_LARGE);
        assert!(error.message.contains("exceeds maximum payload size"));
        session.request(4, LAYOUT_PROJECT, layout(1));
        assert_eq!(session.ok(4)["frame_id"], "bulky");
        session.finish();
    }
}
