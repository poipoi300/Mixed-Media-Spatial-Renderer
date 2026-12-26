use std::fs;
use std::io;
use std::net::{Shutdown, TcpListener, TcpStream};
use std::path::Path;
use std::thread;
use std::time::Duration;

use anyhow::Result;
use serde_json::{json, Value};
use spatial_luau_worker::{parse_args, run_lua_worker_over_streams, LuaWorkerConfig};
use spatial_sdk::protocol::content::methods::*;
use spatial_sdk::protocol::*;

struct Session {
    _fixture: tempfile::TempDir,
    stream: TcpStream,
    worker: thread::JoinHandle<Result<()>>,
    hello: PluginHelloResult,
}

impl Session {
    fn spawn(script: &str, settings: impl FnOnce(&mut LuaWorkerConfig)) -> Self {
        let (fixture, config) = fixture(script, settings);
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let peer = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (mut stream, _) = listener.accept().unwrap();
        stream.set_nodelay(true).unwrap();
        peer.set_nodelay(true).unwrap();
        stream
            .set_read_timeout(Some(spatial_test_support::HANG_LIMIT))
            .unwrap();
        let reader = peer.try_clone().unwrap();
        let worker = thread::spawn(move || run_lua_worker_over_streams(config, reader, peer));
        send(
            &mut stream,
            RpcMessage::Request(RpcRequest::new(
                1,
                PLUGIN_HELLO,
                json!({
                    "protocol_version": PROTOCOL_VERSION, "host_version": "test", "plugin_id": "builtin:demo", "alias": "demo", "data_dir": "data"
                }),
            )),
        );
        let RpcMessage::Response(hello) = receive(&mut stream) else {
            panic!("expected hello response")
        };
        let hello = serde_json::from_value(hello.result.expect("accepted handshake")).unwrap();
        Self {
            _fixture: fixture,
            stream,
            worker,
            hello,
        }
    }

    fn request(&mut self, id: u64, method: &str, params: Value) {
        send(
            &mut self.stream,
            RpcMessage::Request(RpcRequest::new(id, method, params)),
        );
    }

    fn notify(&mut self, method: &str, params: Value) {
        send(
            &mut self.stream,
            RpcMessage::Notification(RpcNotification::new(method, params)),
        );
    }

    fn next(&mut self) -> RpcMessage {
        receive(&mut self.stream)
    }

    fn response(&mut self, id: u64) -> RpcResponse {
        let message = self.next();
        let RpcMessage::Response(response) = message else {
            panic!("expected response, got {message:?}")
        };
        assert_eq!(response.id, RpcId::Number(id));
        response
    }

    fn ok(&mut self, id: u64) -> Value {
        let response = self.response(id);
        assert!(response.error.is_none(), "{response:?}");
        response.result.unwrap_or(Value::Null)
    }

    fn expect_error(&mut self, id: u64, message: &str) -> RpcError {
        let error = self.response(id).error.expect("worker rejected the call");
        assert!(error.message.contains(message), "{error:?}");
        error
    }

    fn finish(mut self) {
        self.request(999, PLUGIN_SHUTDOWN, Value::Null);
        self.ok(999);
        self.stream.shutdown(Shutdown::Both).unwrap();
        self.worker.join().unwrap().unwrap();
    }
}

fn send(stream: &mut TcpStream, message: RpcMessage) {
    write_json_rpc(stream, &message).unwrap();
}

fn receive(stream: &mut TcpStream) -> RpcMessage {
    read_frame(stream, None)
        .unwrap()
        .expect("worker frame")
        .decode_json_rpc()
        .unwrap()
}

fn fixture(
    script: &str,
    settings: impl FnOnce(&mut LuaWorkerConfig),
) -> (tempfile::TempDir, LuaWorkerConfig) {
    let fixture = tempfile::tempdir().unwrap();
    fs::write(fixture.path().join("main.lua"), script).unwrap();
    let mut config = LuaWorkerConfig {
        plugin_dir: fixture.path().to_owned(),
        ..LuaWorkerConfig::default()
    };
    settings(&mut config);
    (fixture, config)
}

fn startup_error(config: LuaWorkerConfig) -> String {
    format!(
        "{:#}",
        run_lua_worker_over_streams(config, io::empty(), io::sink()).unwrap_err()
    )
}

fn batch(items: Vec<Value>) -> Value {
    json!({"request_id": 802, "enricher_id": "warm", "items": items})
}

fn item(id: u64, facets: Value, path: Option<&Path>) -> Value {
    let access = path.map_or_else(
        || json!({"kind": "inline_text", "text": "sample"}),
        |path| json!({"kind": "file_path", "path": path}),
    );
    json!({
        "item_id": id, "item_key": format!("demo:{id}"), "item_rev": 1, "gen": format!("gen-{id}"),
        "repr": {"role": "primary", "mime": "text/plain", "access": access}, "facets": facets
    })
}

#[test]
fn warm_score_fixture_preserves_identity_and_not_applicable() {
    let mut session = Session::spawn(include_str!("fixtures/warm-score.luau"), |_| {});
    assert_eq!(session.hello.capabilities, ["enricher"]);
    session.request(
        2,
        ENRICH_BATCH,
        batch(vec![
            item(4, json!({"std.width": 3, "std.height": 2}), None),
            item(u64::MAX, json!({}), None),
        ]),
    );
    let result: EnrichBatchResult = serde_json::from_value(session.ok(2)).unwrap();
    assert_eq!(result.results.len(), 2);
    let scored = &result.results[0];
    assert_eq!(
        (scored.item_id, scored.request_id, scored.gen.as_str()),
        (4, 802, "gen-4")
    );
    assert_eq!(scored.scores["warm"], 0.75);
    let missing = &result.results[1];
    assert_eq!(missing.item_id, u64::MAX);
    assert_eq!(missing.request_id, 802);
    assert_eq!(missing.gen, format!("gen-{}", u64::MAX));
    assert_eq!(
        missing.state,
        Some(EnricherItemState::NotApplicable {
            reason: "no size".into()
        })
    );
    session.finish();
}

const LOOP: &str = r#"
local spatial = require("spatial")
return spatial.enricher {
    enrich = function()
        host.log("info", "started")
        while true do end
    end,
}
"#;

#[test]
fn cancellation_interrupts_luau_while_heartbeat_stays_responsive() {
    let mut session = Session::spawn(LOOP, |_| {});
    session.request(2, ENRICH_BATCH, batch(Vec::new()));
    let RpcMessage::Notification(started) = session.next() else {
        panic!("loop did not start")
    };
    assert_eq!(started.method, "plugin.log");

    session.request(3, PLUGIN_HEARTBEAT, Value::Null);
    session.ok(3);
    session.notify(CANCEL_REQUEST, json!({"request_id": 2}));
    assert_eq!(
        session.expect_error(2, "cancelled").code,
        RpcError::CANCELLED
    );
    session.request(4, PLUGIN_HEALTH, Value::Null);
    assert_eq!(session.ok(4), json!({"ok": true}));
    session.finish();
}

#[test]
fn infinite_loop_hits_wall_clock_timeout() {
    let mut session = Session::spawn(LOOP, |config| config.timeout_ms = 100);
    session.request(2, ENRICH_BATCH, batch(Vec::new()));
    assert!(matches!(session.next(), RpcMessage::Notification(_)));
    session.expect_error(2, "timed out");
    session.finish();
}

#[test]
fn vm_rejects_memory_exhaustion() {
    let mut session = Session::spawn(
        r#"
local spatial = require("spatial")
return spatial.enricher {
    enrich = function()
        local large = string.rep("x", 8 * 1024 * 1024)
        return { large }
    end,
}
"#,
        |config| config.memory_limit_bytes = 2 * 1024 * 1024,
    );
    session.request(2, ENRICH_BATCH, batch(Vec::new()));
    session.expect_error(2, "memory");
    session.finish();
}

#[test]
fn sandbox_has_only_allowed_globals_and_loads_local_modules() {
    let mut session = Session::spawn(
        r#"
local spatial = require("spatial")
assert(loadstring == nil and getfenv == nil and setfenv == nil and newproxy == nil)
assert(os == nil and io == nil and debug == nil and dofile == nil and loadfile == nil)
assert(collectgarbage == nil and coroutine == nil and pcall == nil and xpcall == nil)
assert(math.min(4, 5) == 4 and bit32.band(3, 6) == 2 and utf8.len("ok") == 2)
local helper = require("./lib/helper")
assert(helper == require("lib/helper.luau"))
return spatial.plugin { version = helper.version }
"#,
        |config| {
            fs::create_dir(config.plugin_dir.join("lib")).unwrap();
            fs::write(
                config.plugin_dir.join("lib/helper.luau"),
                r#"return {version = "4.5.6"}"#,
            )
            .unwrap();
        },
    );
    assert_eq!(session.hello.plugin_version, "4.5.6");
    session.request(2, PLUGIN_HEALTH, Value::Null);
    assert_eq!(session.ok(2), json!({"ok": true}));
    session.finish();
}

#[test]
fn require_rejects_traversal_absolute_paths_and_nul() {
    for expression in [
        r#"return require("../escape")"#,
        r#"return require("/absolute")"#,
        r#"return require("bad\000name")"#,
        r#"return require("C:\\outside")"#,
    ] {
        let (_fixture, config) = fixture(expression, |_| {});
        let message = startup_error(config);
        assert!(message.contains("module name"), "{message}");
    }
}

#[cfg(unix)]
#[test]
fn require_rejects_symlinks_outside_plugin_root() {
    let outside = tempfile::tempdir().unwrap();
    let escape = outside.path().join("escape.luau");
    fs::write(&escape, "return {}").unwrap();
    let (_fixture, config) = fixture(r#"return require("escape")"#, |config| {
        std::os::unix::fs::symlink(&escape, config.plugin_dir.join("escape.luau")).unwrap();
    });
    assert!(startup_error(config).contains("outside the plugin directory"));
}

#[test]
fn read_item_is_available_only_for_the_granted_item_and_index() {
    let mut session = Session::spawn(
        r#"
local spatial = require("spatial")
local saved
return spatial.plugin {
    health = function() return host.read_item(saved, 0) end,
    enricher = spatial.enricher {
        enrich = function(batch)
            local item = batch.items[1]
            saved = item.item_id
            local bytes, mime = spatial.host.read_item(item.item_id, item.repr_index, 5)
            return { item:result { attributes = { text = bytes, mime = mime } } }
        end,
    },
}
"#,
        |_| {},
    );
    session.request(2, ENRICH_BATCH, batch(vec![item(78, json!({}), None)]));
    let RpcMessage::Request(read) = session.next() else {
        panic!("expected host.read_item")
    };
    assert_eq!(read.method, "host.read_item");
    assert_eq!(
        read.params,
        json!({"item_id": 78, "repr_index": 0, "max_bytes": 5})
    );
    let id = read.id.as_u64().unwrap();
    write_binary_attachment(&mut session.stream, id, 0, b"hello").unwrap();
    session.request(3, PLUGIN_HEARTBEAT, Value::Null);
    session.ok(3);
    send(
        &mut session.stream,
        RpcMessage::Response(RpcResponse::ok(
            read.id,
            json!({
                "attachment_id": 0, "mime": "text/plain", "size": 5
            }),
        )),
    );
    assert_eq!(
        session.ok(2)["results"][0]["attributes"],
        json!({"text": "hello", "mime": "text/plain"})
    );
    session.request(4, PLUGIN_HEALTH, Value::Null);
    session.expect_error(4, "not granted");
    session.finish();

    for (item_id, index) in [(79, 0), (78, 1)] {
        let script = format!(
            r#"
return require("spatial").enricher {{
    enrich = function() return host.read_item({item_id}, {index}) end,
}}
"#
        );
        let mut session = Session::spawn(&script, |_| {});
        session.request(2, ENRICH_BATCH, batch(vec![item(78, json!({}), None)]));
        session.expect_error(2, "not granted");
        session.finish();
    }
}

#[cfg(unix)]
#[test]
fn read_item_rejects_paths_that_canonicalize_outside_approved_roots() {
    let allowed = tempfile::tempdir().unwrap();
    let outside = tempfile::NamedTempFile::new().unwrap();
    let escape = allowed.path().join("escape");
    std::os::unix::fs::symlink(outside.path(), &escape).unwrap();
    let mut session = Session::spawn(
        r#"
return require("spatial").enricher {
    enrich = function(batch) return host.read_item(batch.items[1].item_id, 0) end,
}
"#,
        |config| config.approved_roots.push(allowed.path().to_owned()),
    );
    session.request(
        2,
        ENRICH_BATCH,
        batch(vec![item(78, json!({}), Some(&escape))]),
    );
    session.expect_error(2, "outside configured roots");
    session.finish();
}

#[test]
fn source_file_outputs_are_confined_to_the_emitting_entry() {
    let root = tempfile::tempdir().unwrap();
    let guarded_file = root.path().join("sample.txt");
    fs::write(&guarded_file, "sample").unwrap();
    let outside = tempfile::NamedTempFile::new().unwrap();
    let other_root = outside.path().parent().unwrap();
    let mut session = Session::spawn(
        r#"
return require("spatial").source {
    ingest = function(input)
        local path = input.entry.config.filename
        return {items = {{
            item_key = "demo:file", primary_kind = "file",
            representations = {{
                role = "primary", mime = "text/plain",
                access = {kind = "file_path", path = path},
            }},
        }}}
    end,
}
"#,
        |_| {},
    );
    session.request(2, SOURCE_INGEST, json!({
        "ingest_id": 90, "credit_window": 2, "entries": [
            {"plugin_id": "builtin:demo", "config": {"root": root.path(), "filename": outside.path()}},
            {"plugin_id": "builtin:demo", "config": {"root": other_root, "filename": outside.path()}}
        ]
    }));
    session.expect_error(2, "outside configured roots");

    session.request(3, SOURCE_INGEST, json!({
        "ingest_id": 91, "credit_window": 1, "entries": [
            {"plugin_id": "builtin:demo", "config": {"root": root.path(), "filename": "sample.txt"}}
        ]
    }));
    let RpcMessage::Notification(items) = session.next() else {
        panic!("expected source items")
    };
    assert_eq!(items.method, SOURCE_ITEMS);
    assert_eq!(items.params["complete"], true);
    assert_eq!(
        items.params["items"][0]["representations"][0]["access"]["path"],
        json!(guarded_file.canonicalize().unwrap())
    );
    session.ok(3);
    session.finish();
}

#[test]
fn http_capability_and_network_guards_are_applied_to_luau_requests() {
    let script = r#"
local http = require("spatial").http
return require("spatial").plugin {
    configure = function(config) http.get(config.settings.url) end,
    health = function() return http.request {url = "http://127.0.0.1:1", method = "GET"} end,
}
"#;
    let mut session = Session::spawn(script, |_| {});
    session.request(
        2,
        PLUGIN_CONFIGURE,
        json!({"settings": {"url": "https://example.com"}}),
    );
    session.expect_error(2, "network access is disabled");
    session.finish();

    let mut session = Session::spawn(script, |config| config.allow_network = true);
    for target in [
        "127.0.0.1",
        "localhost",
        "[::1]",
        "[::ffff:127.0.0.1]",
        "10.0.0.1",
        "169.254.169.254",
        "192.168.1.1",
        "100.64.0.1",
        "0.0.0.0",
        "[::127.0.0.1]",
        "127.1",
        "2130706433",
        "192.0.2.1",
        "198.18.0.1",
        "224.0.0.1",
        "240.0.0.1",
    ] {
        let url = format!("http://{target}");
        session.request(2, PLUGIN_CONFIGURE, json!({"settings": {"url": url}}));
        session.expect_error(2, "not globally routable");
    }
    session.request(
        3,
        PLUGIN_CONFIGURE,
        json!({"settings": {"url": "file:///tmp/local"}}),
    );
    session.expect_error(3, "only HTTP and HTTPS");
    session.request(4, PLUGIN_HEALTH, Value::Null);
    session.expect_error(4, "not globally routable");
    session.finish();

    let mut session = Session::spawn(script, |config| {
        config.allow_network = true;
        config.allowed_network_hosts = vec!["allowed.example".to_owned()];
    });
    session.request(
        2,
        PLUGIN_CONFIGURE,
        json!({"settings": {"url": "https://example.com"}}),
    );
    session.expect_error(2, "not in the allowlist");
    session.finish();
}

#[test]
fn composed_plugin_serves_layout_action_and_lifecycle_methods() {
    let mut session = Session::spawn(
        r#"
local spatial = require("spatial")
local enabled = false
return spatial.plugin {
    version = "1.1.0",
    configure = function(config) enabled = config.settings.enabled end,
    health = function() return { ok = enabled } end,
    layout = spatial.layout {
        project = function(input)
            return { frame_id = input.layout_id, points = {{
                item_id = input.item_ids[1], position = { input.facets.size[1], 0, 0 },
            }} }
        end,
    },
    action = spatial.action {
        execute = function(input)
            return { effects = {{ kind = "copy_text", text = input.action_id }} }
        end,
    },
}
"#,
        |_| {},
    );
    assert_eq!(session.hello.capabilities, ["layout", "action"]);
    session.request(
        2,
        PLUGIN_CONFIGURE,
        json!({"config_rev": 12, "settings": {"enabled": true}}),
    );
    session.ok(2);
    session.request(3, PLUGIN_HEALTH, Value::Null);
    assert_eq!(session.ok(3), json!({"ok": true}));
    write_binary_attachment(
        &mut session.stream,
        4,
        7,
        &spatial_sdk::encode_f32_le(&[2.5]),
    )
    .unwrap();
    session.request(4, LAYOUT_PROJECT, json!({
        "layout_id": "demo", "item_ids": [81], "limit": 1, "offset": 0,
        "facet_columns": [{"encoding": "numeric_f32", "key": "size", "display_name": "Size", "attachment_id": 7, "len": 1}]
    }));
    assert_eq!(
        session.ok(4)["points"][0]["position"],
        json!([2.5, 0.0, 0.0])
    );
    session.request(
        5,
        ACTION_EXECUTE,
        json!({"action_id": "copy", "job_id": "one"}),
    );
    assert_eq!(
        session.ok(5)["effects"],
        json!([{"kind": "copy_text", "text": "copy"}])
    );
    session.finish();
}

#[test]
fn worker_args_preserve_repeatable_flags_and_validate_limits() {
    let args = [
        "--plugin-dir",
        "plugin",
        "--entry",
        "main.luau",
        "--data-dir",
        "data",
        "--plugin-id",
        "builtin:demo",
        "--alias",
        "demo",
        "--memory-limit-mb",
        "8",
        "--timeout-ms",
        "100",
        "--allow-network",
        "--allow-host",
        "first.example",
        "--allow-host",
        "second.example",
        "--approved-root",
        "first-dir",
        "--approved-root",
        "second-dir",
    ]
    .map(str::to_owned);
    let config = parse_args(&args).unwrap();
    assert_eq!(config.memory_limit_bytes, 8 * 1024 * 1024);
    assert_eq!(config.timeout_ms, 100);
    assert!(config.allow_network);
    assert_eq!(
        config.allowed_network_hosts,
        ["first.example", "second.example"]
    );
    assert_eq!(
        config.approved_roots,
        [Path::new("first-dir"), Path::new("second-dir")]
    );
    assert!(parse_args(&["--timeout-ms".to_owned(), "0".to_owned()]).is_err());
    assert!(parse_args(&["--entry".to_owned()]).is_err());
}

#[test]
fn standalone_authenticates_before_waiting_for_hello() {
    use std::process::{Command, Stdio};

    let (_fixture, config) = fixture(
        r#"return require("spatial").plugin {version = "3.2.1"}"#,
        |_| {},
    );
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let mut process = Command::new(env!("CARGO_BIN_EXE_spatial_luau_worker"))
        .args(["--plugin-dir", config.plugin_dir.to_str().unwrap()])
        .env_remove("SPATIAL_HOST_FD")
        .env_remove("SPATIAL_PLUGIN_ID")
        .env_remove("SPATIAL_PLUGIN_ALIAS")
        .env(
            "SPATIAL_HOST_ADDR",
            listener.local_addr().unwrap().to_string(),
        )
        .env("SPATIAL_HOST_TOKEN", "standalone-token")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .spawn()
        .unwrap();

    let deadline = std::time::Instant::now() + spatial_test_support::HANG_LIMIT;
    let mut stream = loop {
        match listener.accept() {
            Ok((stream, _)) => break stream,
            Err(error)
                if error.kind() == io::ErrorKind::WouldBlock
                    && std::time::Instant::now() < deadline =>
            {
                if let Some(status) = process.try_wait().unwrap() {
                    panic!("standalone worker exited before connecting: {status}");
                }
                thread::sleep(Duration::from_millis(5));
            }
            Err(error) => {
                process.kill().unwrap();
                process.wait().unwrap();
                panic!("standalone worker did not connect: {error}");
            }
        }
    };
    stream.set_nonblocking(false).unwrap();
    stream
        .set_read_timeout(Some(spatial_test_support::HANG_LIMIT))
        .unwrap();
    let auth = receive(&mut stream);
    assert_eq!(
        auth,
        RpcMessage::Notification(RpcNotification::new(
            "plugin.auth",
            json!({"token": "standalone-token"}),
        ))
    );
    send(
        &mut stream,
        RpcMessage::Request(RpcRequest::new(
            1,
            PLUGIN_HELLO,
            json!({
                "protocol_version": PROTOCOL_VERSION, "host_version": "host", "plugin_id": "builtin:demo",
                "alias": "demo", "data_dir": "data",
            }),
        )),
    );
    let RpcMessage::Response(hello) = receive(&mut stream) else {
        panic!("expected hello reply")
    };
    assert_eq!(hello.result.unwrap()["plugin_version"], "3.2.1");
    send(
        &mut stream,
        RpcMessage::Request(RpcRequest::new(2, PLUGIN_SHUTDOWN, Value::Null)),
    );
    assert!(
        matches!(receive(&mut stream), RpcMessage::Response(response) if response.error.is_none())
    );
    assert!(process.wait().unwrap().success());
}
