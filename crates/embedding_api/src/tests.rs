use std::collections::{BTreeMap, HashMap};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use serde_json::{json, Value};
use spatial_api::{CatalogSnapshot, ControlValue, ControlWidget, ProjectionPage};
use spatial_pca::{quantile_type7, LayoutSpaceId, PcaFrame};
use tiny_http::Server;

use crate::backend::UnixSocketBackend;
use crate::service::Service;

const ROOT: &str = "/media";
const SPACE: &str = "fixture:single:v1:mean";
const FILES: [(&str, [f64; 3]); 7] = [
    ("/media/z.png", [1.0, 0.0, 0.0]),
    ("/media/a.MP4", [-1.0, 0.0, 0.0]),
    ("/media/b.png", [0.0, 1.0, 0.0]),
    ("/media/c.png", [0.0, -1.0, 0.0]),
    ("/media/d.png", [0.0, 0.0, 1.0]),
    ("/media/e.png", [0.0, 0.0, -1.0]),
    ("/media/f.png", [1.0, 0.0, 0.0]),
];

struct IndexState {
    indexed: AtomicUsize,
    vector_variant: AtomicBool,
    vectors_fail: AtomicBool,
    failed_tail: AtomicBool,
    protocol_version: AtomicUsize,
    score_error: Option<&'static str>,
    requests: Mutex<Vec<Value>>,
}

impl IndexState {
    fn command(&self, request: Value) -> Value {
        self.requests.lock().unwrap().push(request.clone());
        let mut count = self.indexed.load(Ordering::Relaxed);
        let reply = match request["cmd"].as_str().unwrap() {
            "status" => json!({"indexing": {"state": "idle", "indexed_files": count,
                "total_estimated": FILES.len(), "roots": [ROOT]}}),
            "estimate" => json!({"counts": {"image": FILES.len()}, "total_files": FILES.len(),
                "estimated_seconds": 1.0}),
            "index_folders" => {
                assert_eq!(request["batch_size"], 32);
                let has_failure = self.failed_tail.load(Ordering::Relaxed);
                let healthy = FILES.len() - usize::from(has_failure);
                let steps = request["steps"].as_u64().unwrap() as usize;
                let added = (healthy - count).min(steps);
                count = self.indexed.fetch_add(added, Ordering::Relaxed) + added;
                let errors = if has_failure && count == healthy {
                    json!({FILES[healthy].0: "unreadable file"})
                } else {
                    json!({})
                };
                json!({"state": "idle", "indexed": added, "skipped": count - added,
                    "pruned": 0, "remaining": FILES.len() - count, "errors": errors})
            }
            "vectors" if self.vectors_fail.load(Ordering::Relaxed) => {
                return self.failure("unavailable", "fixture backend is offline");
            }
            "vectors" => {
                let mut vectors: BTreeMap<_, _> = FILES[..count].iter().copied().collect();
                if self.vector_variant.load(Ordering::Relaxed) {
                    vectors.insert("/media/f.png", [0.0, 1.0, 0.0]);
                }
                json!({"vectors": vectors})
            }
            "embed_text" => {
                let vectors: Vec<_> = prompts(&request).collect();
                json!({"vectors": vectors})
            }
            "score_texts" => {
                if let Some(code) = self.score_error {
                    return self.failure(code, "fixture cannot score text");
                }
                let prompts: Vec<_> = prompts(&request).collect();
                let scores: BTreeMap<_, Vec<_>> = FILES[..count]
                    .iter()
                    .map(|(path, vector)| {
                        let scores = prompts
                            .iter()
                            .map(|text| {
                                let dot: f64 = vector
                                    .iter()
                                    .zip(text)
                                    .map(|(left, right)| left * right)
                                    .sum();
                                0.5 + dot * 0.25
                            })
                            .collect();
                        (*path, scores)
                    })
                    .collect();
                json!({"scores": scores, "scoring_mode": "maxsim", "device_used": "cpu"})
            }
            "search" => {
                let mut hits = vec![
                    json!({"path": "/media/z.png", "kind": "image", "score": 1.2,
                        "page": 2, "box": [0.1, 0.23456789, 0.5, 0.9],
                        "time_range": [1.125, 2.5], "snippet": null}),
                    json!({"path": "/media/b.png", "kind": "image", "score": 0.65,
                        "page": null, "box": null, "time_range": null}),
                    json!({"path": "/media/a.MP4", "kind": "video", "score": -0.25}),
                ];
                hits.truncate(request["limit"].as_u64().unwrap() as usize);
                json!({"hits": hits})
            }
            other => panic!("unexpected command {other}"),
        };
        let mut envelope = json!({"ok": true, "protocol_version": self.protocol_version.load(Ordering::Relaxed),
            "layout_space_id": SPACE, "model_id": "fixture", "dim": 3});
        envelope
            .as_object_mut()
            .unwrap()
            .extend(reply.as_object().unwrap().clone());
        envelope
    }

    fn failure(&self, code: &str, message: &str) -> Value {
        json!({"ok": false, "protocol_version": 1, "error": {"code": code, "message": message}})
    }
}

fn prompts(request: &Value) -> impl Iterator<Item = [f64; 3]> + '_ {
    request["texts"]
        .as_array()
        .unwrap()
        .iter()
        .map(|text| match text.as_str().unwrap() {
            "bright" => [1.0, 0.0, 0.0],
            "dark" => [0.0, 1.0, 0.0],
            "vertical" => [0.0, 0.0, 1.0],
            "test query" => [1.0, 0.0, 0.0],
            unexpected => panic!("unexpected text {unexpected}"),
        })
}

struct Fixture {
    path: PathBuf,
    state: Arc<IndexState>,
    service: Arc<Service>,
    index_done: Arc<AtomicBool>,
    index_thread: Option<JoinHandle<()>>,
    server: Arc<Server>,
    http_thread: Option<JoinHandle<()>>,
    address: SocketAddr,
}

impl Fixture {
    fn new(indexed: usize, score_error: Option<&'static str>) -> Self {
        Self::with_bootstrap_target(indexed, score_error, None)
    }

    fn with_bootstrap_target(
        indexed: usize,
        score_error: Option<&'static str>,
        bootstrap_target: Option<usize>,
    ) -> Self {
        static SEQUENCE: AtomicUsize = AtomicUsize::new(0);
        let sequence = SEQUENCE.fetch_add(1, Ordering::Relaxed);
        let path =
            std::env::temp_dir().join(format!("embedding-{}-{sequence}.sock", std::process::id()));
        let listener = UnixListener::bind(&path).unwrap();
        let state = Arc::new(IndexState {
            indexed: AtomicUsize::new(indexed),
            vector_variant: AtomicBool::new(false),
            vectors_fail: AtomicBool::new(false),
            failed_tail: AtomicBool::new(false),
            protocol_version: AtomicUsize::new(1),
            score_error,
            requests: Mutex::new(Vec::new()),
        });
        let index_done = Arc::new(AtomicBool::new(false));
        let index_thread = {
            let state = state.clone();
            let done = index_done.clone();
            thread::spawn(move || {
                for socket in listener.incoming() {
                    if done.load(Ordering::Relaxed) {
                        break;
                    }
                    let mut socket = socket.unwrap();
                    let mut line = String::new();
                    BufReader::new(&socket).read_line(&mut line).unwrap();
                    let response = state.command(serde_json::from_str(&line).unwrap());
                    let response = response
                        .to_string()
                        .replace("0.23456789", "0.234567890123456789012345");
                    writeln!(socket, "{response}").unwrap();
                }
            })
        };
        let service = Service::new(UnixSocketBackend::new(Some(path.clone())).unwrap());
        let service = Arc::new(match bootstrap_target {
            Some(target) => service.with_bootstrap_target(target),
            None => service,
        });
        let server = Arc::new(Server::http("127.0.0.1:0").unwrap());
        let address = server.server_addr().to_ip().unwrap();
        let http_thread = {
            let (server, service) = (server.clone(), service.clone());
            thread::spawn(move || {
                for request in server.incoming_requests() {
                    if let Err(error) = crate::http::handle(request, &service, address.port()) {
                        assert!(
                            matches!(
                                error.kind(),
                                std::io::ErrorKind::BrokenPipe
                                    | std::io::ErrorKind::ConnectionReset
                            ),
                            "{error}"
                        );
                    }
                }
            })
        };
        Self {
            path,
            state,
            service,
            index_done,
            index_thread: Some(index_thread),
            server,
            http_thread: Some(http_thread),
            address,
        }
    }

    fn request(&self, method: &str, path: &str, headers: &str, body: &str) -> (u16, String) {
        let mut socket = TcpStream::connect(self.address).unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        let headers = headers.replace("{address}", &self.address.to_string());
        write!(socket, "{method} {path} HTTP/1.1\r\nConnection: close\r\n{headers}Content-Length: {}\r\n\r\n{body}", body.len()).unwrap();
        let mut response = String::new();
        socket.read_to_string(&mut response).unwrap();
        let (head, body) = response.split_once("\r\n\r\n").unwrap();
        let status = head.split_whitespace().nth(1).unwrap().parse().unwrap();
        let body = if head
            .lines()
            .any(|line| line.eq_ignore_ascii_case("Transfer-Encoding: chunked"))
        {
            decode_chunks(&mut body.as_bytes())
        } else {
            body.to_owned()
        };
        (status, body)
    }

    fn post(&self, path: &str, body: Value) -> (u16, String) {
        self.request(
            "POST",
            path,
            "Host: {address}\r\nContent-Type: application/json; charset=utf-8\r\n",
            &body.to_string(),
        )
    }

    fn project_request(&self, body: Value) -> CatalogSnapshot {
        let (status, body) = self.post("/projection", body);
        assert_eq!(status, 200, "{body}");
        serde_json::from_str(&body).unwrap()
    }

    fn project(&self, controls: Value) -> CatalogSnapshot {
        let snapshot = self.project_request(json!({"roots": [ROOT], "control_values": controls}));
        assert_eq!(snapshot.panel.error, None);
        snapshot
    }

    fn commands(&self, command: &str) -> Vec<Value> {
        self.state
            .requests
            .lock()
            .unwrap()
            .iter()
            .filter(|value| value["cmd"] == command)
            .cloned()
            .collect()
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.server.unblock();
        self.http_thread.take().unwrap().join().unwrap();
        self.index_done.store(true, Ordering::Relaxed);
        let _ = UnixStream::connect(&self.path);
        self.index_thread.take().unwrap().join().unwrap();
        std::fs::remove_file(&self.path).unwrap();
    }
}

fn close(left: f64, right: f64) {
    assert!((left - right).abs() < 1e-5, "{left} != {right}");
}

fn axis_extent(projection: &ProjectionPage, axis: usize) -> f64 {
    projection
        .points
        .iter()
        .map(|point| f64::from(point.position[axis].abs()))
        .fold(0.0, f64::max)
}

#[test]
fn health_and_json_routes_only_accept_local_non_browser_requests() {
    let fixture = Fixture::new(0, None);
    let (status, body) = fixture.request("GET", "/health", "Host: {address}\r\n", "");
    assert_eq!(status, 200);
    assert_eq!(
        serde_json::from_str::<Value>(&body).unwrap(),
        json!({"status": "ok", "capabilities": ["panel_layout_v2", "axis_pole_labels"]})
    );
    let host = format!("Host: localhost:{}\r\n", fixture.address.port());
    assert_eq!(fixture.request("GET", "/health", &host, "").0, 200);
    for headers in [
        "Host: example.test\r\n",
        "Host: {address}\r\nOrigin: null\r\n",
        "",
    ] {
        assert_eq!(fixture.request("GET", "/health", headers, "").0, 403);
    }
    for headers in [
        "Host: {address}\r\n",
        "Host: {address}\r\nContent-Type: text/plain\r\n",
        "Host: {address}\r\nContent-Type: application/jsonx\r\n",
    ] {
        assert_eq!(fixture.request("POST", "/projection", headers, "{}").0, 403);
    }
}

#[test]
fn pca_3d_matches_the_isotropic_frame_and_only_refits_on_request() {
    let fixture = Fixture::new(FILES.len(), None);
    let snapshot = fixture.project(json!({}));
    let projection = snapshot.projection;
    let ordered = BTreeMap::from(FILES);
    let frame = PcaFrame::fit(
        LayoutSpaceId {
            model_id: SPACE.to_owned(),
            dim: 3,
        },
        &ordered.values().copied().collect::<Vec<_>>(),
    )
    .unwrap();
    let mut radii = Vec::new();
    for point in &projection.points {
        let expected = frame.transform_3d(&ordered[point.path.as_str()]).unwrap();
        for (actual, expected) in point.position.map(f64::from).into_iter().zip(expected) {
            close(actual, expected);
        }
        radii.push(
            point
                .position
                .map(|value| f64::from(value).powi(2))
                .iter()
                .sum::<f64>()
                .sqrt(),
        );
        assert!(point.coordinate_labels.iter().all(Option::is_some));
    }
    assert_eq!(
        projection.axis_labels,
        std::array::from_fn(|axis| Some(crate::panel::pc_label(
            axis,
            frame.explained_variance_ratio[axis]
        )))
    );
    close(quantile_type7(&radii, 0.95).unwrap(), 12.0);
    assert_eq!(projection.points[0].media_type, "video");
    assert_eq!(fixture.service.fit_count(), 1);
    let repeated = fixture.project(json!({}));
    assert_eq!(repeated.panel.revision, snapshot.panel.revision);
    for (current, previous) in repeated.projection.points.iter().zip(projection.points) {
        assert_eq!(current.position, previous.position);
        assert_eq!(current.image_id, previous.image_id);
    }
    assert_eq!(fixture.service.fit_count(), 1);
    fixture.state.vector_variant.store(true, Ordering::Relaxed);
    fixture.project(json!({}));
    assert_eq!(fixture.service.fit_count(), 1);
    fixture.project_request(json!({"roots": [ROOT], "activated": "refit_pca"}));
    assert_eq!(fixture.service.fit_count(), 2);
    assert!(fixture.commands("index_folders").is_empty());
}

#[test]
fn picked_components_publish_labels_and_scale_independently() {
    let fixture = Fixture::new(FILES.len(), None);
    let pca = fixture.project(json!({}));
    let picked = fixture
        .project(json!({"layout": "pick_components", "x_pc": "2", "y_pc": "0", "z_pc": "1"}));
    assert_ne!(pca.panel.revision, picked.panel.revision);
    let ControlWidget::Select { options, value, .. } = picked.panel.find("x_pc").unwrap() else {
        panic!("expected component dropdown");
    };
    assert_eq!(value, "2");
    assert_eq!(options.len(), 3);
    for (axis, option) in options.iter().enumerate() {
        assert_eq!(Some(option.label.clone()), pca.projection.axis_labels[axis]);
    }
    assert_eq!(
        picked.projection.axis_labels,
        [2, 0, 1].map(|axis| pca.projection.axis_labels[axis].clone())
    );
    for axis in 0..3 {
        close(axis_extent(&picked.projection, axis), 12.0);
    }
    let changed = fixture.project(json!({"layout": "pick_components", "x_pc": "1"}));
    assert_eq!(picked.panel.revision, changed.panel.revision);
    assert_eq!(fixture.service.fit_count(), 1);
}

#[test]
fn text_axes_use_native_scores_with_labels_and_explicit_apply_controls() {
    let fixture = Fixture::new(FILES.len(), None);
    let snapshot = fixture.project(json!({
        "layout": "text_axes", "x_neg": "dark", "x_pos": "bright", "y_pos": "bright", "z_neg": "dark"
    }));
    let projection = snapshot.projection;
    assert_eq!(
        projection.axis_labels,
        ["dark ↔ bright", "bright", "not dark"].map(|label| Some(label.to_owned()))
    );
    assert!(snapshot.panel.find("apply_axes").unwrap().submits());
    assert!(!snapshot.panel.find("x_pos").unwrap().submits());
    for axis in 0..3 {
        close(axis_extent(&projection, axis), 12.0);
    }
    let point = projection
        .points
        .iter()
        .find(|point| point.path == "/media/z.png")
        .unwrap();
    assert_eq!(point.position, [12.0, 12.0, -8.0]);
    assert_eq!(
        fixture.commands("score_texts")[0]["texts"],
        json!(["dark", "bright"])
    );
    assert!(fixture.commands("embed_text").is_empty());
}

#[test]
fn mixed_text_and_pc_axes_handle_unsupported_scoring_with_cosine() {
    for code in ["unknown_command", "unsupported", "not_supported"] {
        let fixture = Fixture::new(FILES.len(), Some(code));
        let pca = fixture.project(json!({}));
        let mixed = fixture.project(json!({
            "layout": "text_axes", "x_neg": "dark", "x_pos": "bright", "y_source": "pc:0", "z_source": "pc:1"
        }));
        assert_eq!(
            mixed.projection.axis_labels,
            [
                Some("dark ↔ bright".to_owned()),
                pca.projection.axis_labels[0].clone(),
                pca.projection.axis_labels[1].clone()
            ]
        );
        assert!(mixed.panel.find("y_pos").is_none());
        assert!(mixed.panel.find("z_neg").is_none());
        assert_eq!(
            mixed.panel.find("y_source").unwrap().value(),
            Some(ControlValue::Text("pc:0".to_owned()))
        );
        for axis in 0..3 {
            close(axis_extent(&mixed.projection, axis), 12.0);
        }
        let point = mixed
            .projection
            .points
            .iter()
            .find(|point| point.path == "/media/a.MP4")
            .unwrap();
        close(f64::from(point.position[0]), -12.0);
        assert_eq!(
            fixture.commands("embed_text")[0]["texts"],
            json!(["dark", "bright"])
        );
        let all_text = fixture.project(json!({"layout": "text_axes", "x_pos": "bright"}));
        assert_ne!(mixed.panel.revision, all_text.panel.revision);
        assert_eq!(
            all_text.projection.axis_labels,
            [Some("bright".to_owned()), None, None]
        );
        assert_eq!(all_text.projection.points[0].coordinate_labels[1], None);
        close(f64::from(all_text.projection.points[0].position[0]), -12.0);
    }
}

#[test]
fn search_highlight_preserves_positions_and_filter_uses_ranked_matches() {
    let fixture = Fixture::new(FILES.len(), None);
    let baseline = fixture.project(json!({}));
    assert!(!baseline.panel.find("search_query").unwrap().submits());
    assert!(baseline.panel.find("search_apply").unwrap().submits());
    assert_eq!(
        baseline.panel.find("search_top_k").unwrap().value(),
        Some(ControlValue::Number(25.0))
    );
    let highlighted = fixture.project(json!({"search_query": "test query", "search_top_k": 2}));
    assert_eq!(
        highlighted.projection.score_label.as_deref(),
        Some("Matches «test query»")
    );
    assert_eq!(highlighted.panel.revision, baseline.panel.revision);
    for (point, previous) in highlighted
        .projection
        .points
        .iter()
        .zip(baseline.projection.points)
    {
        assert_eq!(point.position, previous.position);
        assert_eq!(point.image_id, previous.image_id);
        let score = match point.path.as_str() {
            "/media/z.png" => Some(1.0),
            "/media/b.png" => Some(0.65),
            _ => None,
        };
        assert_eq!(point.score, score);
    }
    let filtered = fixture
        .project(json!({"search_query": "test query", "search_top_k": 2, "search_mode": "filter"}));
    assert_eq!(filtered.projection.total, 2);
    assert_eq!(
        filtered
            .projection
            .points
            .iter()
            .map(|point| point.path.as_str())
            .collect::<Vec<_>>(),
        ["/media/z.png", "/media/b.png"]
    );
    for request in fixture.commands("search") {
        assert_eq!(request["limit"], 2);
        assert_eq!(request["roots"], json!([ROOT]));
    }
}

#[test]
fn place_projects_the_query_and_scores_file_cosines() {
    let fixture = Fixture::new(FILES.len(), None);
    for layout in [
        json!({"layout": "pca_3d"}),
        json!({"layout": "text_axes", "x_source": "pc:1", "z_source": "pc:2"}),
    ] {
        let baseline = fixture.project(layout.clone());
        let mut controls = layout;
        controls["search_mode"] = json!("place");
        controls["search_query"] = json!("test query");
        let placed = fixture.project(controls);
        let projection = placed.projection;
        assert_eq!(
            projection.axis_labels[2].as_deref(),
            Some("Similarity to «test query»")
        );
        assert_eq!(projection.score_label, projection.axis_labels[2]);
        assert_eq!(projection.total, FILES.len() + 1);
        let query = projection
            .points
            .iter()
            .find(|point| point.media_type == "query")
            .unwrap();
        let match_point = projection
            .points
            .iter()
            .find(|point| point.path == "/media/z.png")
            .unwrap();
        assert_eq!(query.path, "");
        assert_eq!(query.score, Some(1.0));
        assert_eq!(query.position, match_point.position);
        let previous_positions: HashMap<_, _> = baseline
            .projection
            .points
            .iter()
            .map(|point| (&point.path, point.position))
            .collect();
        for point in projection
            .points
            .iter()
            .filter(|point| point.media_type != "query")
        {
            assert_eq!(point.position[..2], previous_positions[&point.path][..2]);
            let cosine = FILES
                .iter()
                .find(|(path, _)| path == &point.path)
                .unwrap()
                .1[0];
            close(f64::from(point.position[2]), cosine * 12.0);
            assert_eq!(point.score, Some(((cosine + 1.0) / 2.0) as f32));
        }
    }
    let embeds = fixture.commands("embed_text");
    assert_eq!(
        embeds
            .iter()
            .filter(|request| request["texts"] == json!(["test query"]))
            .count(),
        2
    );
    assert!(fixture.commands("search").is_empty());
}

#[test]
fn place_uses_the_same_cosine_scale_for_files_and_query_on_maxsim_axes() {
    let fixture = Fixture::new(FILES.len(), None);
    let snapshot = fixture.project(json!({
        "layout": "text_axes", "x_pos": "bright", "y_pos": "dark",
        "search_mode": "place", "search_query": "test query"
    }));
    let points = snapshot.projection.points;
    let query = points
        .iter()
        .find(|point| point.media_type == "query")
        .unwrap();
    let identical = points
        .iter()
        .find(|point| point.path == "/media/z.png")
        .unwrap();
    let opposite = points
        .iter()
        .find(|point| point.path == "/media/a.MP4")
        .unwrap();
    assert_eq!(query.position, identical.position);
    assert_eq!(identical.position, [12.0, 0.0, 12.0]);
    assert_eq!(opposite.position, [-12.0, 0.0, -12.0]);
    assert_eq!(fixture.commands("score_texts").len(), 1);
    assert_eq!(
        fixture.commands("embed_text")[1]["texts"],
        json!(["bright", "dark"])
    );
}

#[test]
fn search_endpoint_preserves_hit_metadata_and_applies_default_limit() {
    let fixture = Fixture::new(FILES.len(), None);
    let exact_bound: Value = serde_json::from_str("0.234567890123456789012345").unwrap();
    for limit in [None, Some(0), Some(3)] {
        let mut request = json!({"roots": [ROOT], "query": "test query"});
        if let Some(limit) = limit {
            request["limit"] = json!(limit);
        }
        let (status, body) = fixture.post("/search", request);
        assert_eq!(status, 200);
        assert!(body.contains("0.234567890123456789012345"));
        assert_eq!(
            serde_json::from_str::<Value>(&body).unwrap(),
            json!([
                {"path": "/media/z.png", "score": 1.0, "page": 2,
                    "box": [0.1, exact_bound, 0.5, 0.9], "time_range": [1.125, 2.5]},
                {"path": "/media/b.png", "score": 0.65},
                {"path": "/media/a.MP4", "score": 0.0}
            ])
        );
    }
    let limits: Vec<_> = fixture
        .commands("search")
        .into_iter()
        .map(|request| request["limit"].clone())
        .collect();
    assert_eq!(limits, [50, 50, 3].map(|limit| json!(limit)));
}

#[test]
fn catalog_stream_freezes_the_bootstrap_frame_and_projection_reuses_it() {
    let fixture = Fixture::with_bootstrap_target(0, None, Some(3));
    let request = json!({"roots": [ROOT]});
    let (status, stream) = fixture.post("/catalog/stream", request.clone());
    assert_eq!(status, 200);
    let events: Vec<Value> = stream
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(events.len(), 4);
    assert_eq!(events[0]["kind"], "progress");
    assert_eq!(events[1]["kind"], "progress");
    assert_eq!(events[1]["message"], "Indexing 1 / 7");
    let first = &events[2];
    let final_event = &events[3];
    for (event, count) in [(first, 3), (final_event, FILES.len())] {
        assert_eq!(event["kind"], "snapshot");
        assert_eq!(event["roots"], json!([ROOT]));
        assert_eq!(event["complete"], count == FILES.len());
        let snapshot: CatalogSnapshot = serde_json::from_value(event.clone()).unwrap();
        let progress = format!("{count} / {}", FILES.len());
        assert!(snapshot.panel.summary.contains(&progress));
        assert!(snapshot
            .panel
            .stats
            .iter()
            .any(|stat| { stat.label == "indexed" && stat.value == progress }));
        assert_eq!(snapshot.projection.points.len(), count);
    }

    assert_eq!(
        first["projection"]["axis_labels"],
        final_event["projection"]["axis_labels"]
    );
    let final_points = final_event["projection"]["points"].as_array().unwrap();
    for point in first["projection"]["points"].as_array().unwrap() {
        assert_eq!(
            final_points
                .iter()
                .find(|other| other["path"] == point["path"]),
            Some(point)
        );
    }
    assert_eq!(fixture.service.fit_count(), 1);
    let steps: Vec<_> = fixture
        .commands("index_folders")
        .into_iter()
        .map(|request| request["steps"].as_u64().unwrap())
        .collect();
    assert_eq!(steps, [1, 2, 4]);
    let (status, projection_body) = fixture.post("/projection", request);
    assert_eq!(status, 200);
    let projected: Value = serde_json::from_str(&projection_body).unwrap();
    assert_eq!(projected["projection"], final_event["projection"]);
    let projected: CatalogSnapshot = serde_json::from_value(projected).unwrap();
    assert!(projected
        .panel
        .stats
        .iter()
        .any(|stat| stat.value == "refit recommended"));
    let button = projected.panel.find("refit_pca").unwrap();
    assert!(matches!(
        button,
        ControlWidget::Button { submits: true, .. }
    ));
    assert_eq!(fixture.service.fit_count(), 1);

    let refit = fixture.project_request(json!({"roots": [ROOT], "activated": "refit_pca"}));
    assert_eq!(fixture.service.fit_count(), 2);
    assert_ne!(
        refit.projection.axis_labels,
        projected.projection.axis_labels
    );
    assert!(refit
        .panel
        .stats
        .iter()
        .all(|stat| stat.value != "refit recommended"));
    assert_eq!(
        serde_json::to_value(&fixture.project(json!({})).projection).unwrap(),
        serde_json::to_value(&refit.projection).unwrap()
    );
}

#[test]
fn new_outliers_do_not_rescale_streamed_component_or_text_axes() {
    for controls in [
        json!({"layout": "pick_components", "x_pc": "1"}),
        json!({"layout": "text_axes", "x_pos": "vertical"}),
    ] {
        let fixture = Fixture::with_bootstrap_target(0, None, Some(3));
        let request = json!({"roots": [ROOT], "control_values": controls});
        let (status, stream) = fixture.post("/catalog/stream", request.clone());
        assert_eq!(status, 200);
        let snapshots: Vec<Value> = stream
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .filter(|event: &Value| event["kind"] == "snapshot")
            .collect();
        assert_eq!(snapshots.len(), 2);
        assert_eq!(snapshots[1]["complete"], true);
        assert_eq!(
            snapshots[0]["projection"]["axis_labels"],
            snapshots[1]["projection"]["axis_labels"]
        );
        let final_points = snapshots[1]["projection"]["points"].as_array().unwrap();
        for point in snapshots[0]["projection"]["points"].as_array().unwrap() {
            assert_eq!(
                final_points
                    .iter()
                    .find(|other| other["path"] == point["path"]),
                Some(point)
            );
        }
        let final_scene: CatalogSnapshot = serde_json::from_value(snapshots[1].clone()).unwrap();
        assert!(axis_extent(&final_scene.projection, 0) > 12.0);
        let (status, projected) = fixture.post("/projection", request);
        assert_eq!(status, 200);
        let projected: Value = serde_json::from_str(&projected).unwrap();
        assert_eq!(projected["projection"], snapshots[1]["projection"]);
    }
}

#[test]
fn image_ids_are_scoped_to_sorted_roots_and_evict_the_least_recent_catalog() {
    let fixture = Fixture::new(FILES.len(), None);
    let page = |roots: &[&str], offset| {
        fixture
            .project_request(json!({"roots": roots, "offset": offset, "limit": 1}))
            .projection
            .points
            .into_iter()
            .next()
            .unwrap()
    };
    let offset = FILES.len() - 1;
    let roots = ["/media/left", "/media/right"];
    let first = page(&roots, 0);
    let last = page(&roots, offset);
    assert_ne!(first.image_id, last.image_id);
    assert_eq!(
        page(&[roots[1], roots[0], roots[0]], offset).image_id,
        last.image_id
    );

    let cold = ["/cold"];
    let _ = page(&cold, 0);
    assert_eq!(page(&cold, offset).image_id, last.image_id);
    for index in 0..7 {
        page(&[&format!("/other/{index}")], offset);
        assert_eq!(page(&roots, offset).image_id, last.image_id);
    }
    let returned = page(&cold, offset);
    assert_eq!(returned.path, last.path);
    assert_eq!(returned.image_id, first.image_id);
}

#[test]
fn catalog_stream_finishes_with_healthy_files_when_one_file_keeps_failing() {
    let fixture = Fixture::new(0, None);
    fixture.state.failed_tail.store(true, Ordering::Relaxed);
    let (status, stream) = fixture.post("/catalog/stream", json!({"roots": [ROOT]}));
    assert_eq!(status, 200);
    let event: Value = serde_json::from_str(stream.lines().last().unwrap()).unwrap();
    assert_eq!(event["kind"], "snapshot");
    assert_eq!(event["complete"], true);
    let snapshot: CatalogSnapshot = serde_json::from_value(event).unwrap();
    assert_eq!(snapshot.projection.total, FILES.len() - 1);
    assert!(!snapshot
        .projection
        .points
        .iter()
        .any(|point| point.path == FILES[FILES.len() - 1].0));
    assert!(snapshot
        .panel
        .stats
        .iter()
        .any(|stat| stat.label == "failed" && stat.value == "1"));
    assert_eq!(fixture.commands("index_folders").len(), 4);
}

#[test]
fn backend_failures_report_errors_and_only_unsupported_scoring_falls_back() {
    let fixture = Fixture::new(FILES.len(), Some("unavailable"));
    let (status, body) = fixture.post(
        "/projection",
        json!({
            "roots": [ROOT], "control_values": {"layout": "text_axes", "x_pos": "bright"}
        }),
    );
    assert_eq!(status, 503);
    assert_eq!(
        serde_json::from_str::<Value>(&body).unwrap(),
        json!({"error": "media-index unavailable: fixture cannot score text"})
    );
    assert!(fixture.commands("embed_text").is_empty());

    fixture.state.vectors_fail.store(true, Ordering::Relaxed);
    let request = json!({"roots": [ROOT]});
    let (status, body) = fixture.post("/projection", request.clone());
    assert_eq!(status, 503);
    assert_eq!(
        serde_json::from_str::<Value>(&body).unwrap(),
        json!({"error": "media-index unavailable: fixture backend is offline"})
    );
    let (_, stream) = fixture.post("/catalog/stream", request);
    let error: Value = serde_json::from_str(stream.lines().last().unwrap()).unwrap();
    assert_eq!(error["kind"], "error");
    assert!(error["message"]
        .as_str()
        .unwrap()
        .contains("fixture backend is offline"));
}

#[test]
fn invalid_controls_return_the_fallback_points_and_full_panel() {
    let fixture = Fixture::new(FILES.len(), None);
    let baseline = fixture.project(json!({}));
    for (field, value, error) in [
        ("layout", "invalid", "Unknown layout 'invalid'."),
        ("search_mode", "invalid", "Unknown search mode 'invalid'."),
    ] {
        let invalid = fixture.project_request(json!({
            "roots": [ROOT], "control_values": {field: value}
        }));
        assert_eq!(invalid.panel.error.as_deref(), Some(error));
        assert_eq!(
            serde_json::to_value(&invalid.panel.widgets).unwrap(),
            serde_json::to_value(&baseline.panel.widgets).unwrap()
        );
        assert_eq!(
            serde_json::to_value(&invalid.projection).unwrap(),
            serde_json::to_value(&baseline.projection).unwrap()
        );
    }
}

#[test]
fn invalid_axis_and_slider_values_keep_their_layout_controls() {
    let fixture = Fixture::new(FILES.len(), None);
    for (baseline, invalid, error) in [
        (
            json!({"layout": "pick_components"}),
            json!({"layout": "pick_components", "x_pc": "99"}),
            "Unavailable X component '99'.",
        ),
        (
            json!({"layout": "text_axes", "x_pos": "bright"}),
            json!({"layout": "text_axes", "x_pos": "bright", "x_source": "pc:99"}),
            "Unavailable X source 'pc:99'.",
        ),
        (
            json!({}),
            json!({"search_top_k": "invalid"}),
            "Top matches must be a number.",
        ),
    ] {
        let baseline = fixture.project(baseline);
        let invalid = fixture.project_request(json!({"roots": [ROOT], "control_values": invalid}));
        assert_eq!(invalid.panel.error.as_deref(), Some(error));
        assert_eq!(
            serde_json::to_value(&invalid.panel.widgets).unwrap(),
            serde_json::to_value(&baseline.panel.widgets).unwrap()
        );
        assert_eq!(
            serde_json::to_value(&invalid.projection).unwrap(),
            serde_json::to_value(&baseline.projection).unwrap()
        );
    }
}

#[test]
fn incompatible_socket_versions_are_rejected() {
    let fixture = Fixture::new(FILES.len(), None);
    fixture.state.protocol_version.store(2, Ordering::Relaxed);
    let (status, body) = fixture.post("/projection", json!({"roots": [ROOT]}));
    assert_eq!(status, 503);
    let error: Value = serde_json::from_str(&body).unwrap();
    assert!(error["error"]
        .as_str()
        .unwrap()
        .contains("unsupported protocol version 2"));
}

#[test]
fn projection_respects_pagination_and_preserves_the_query_marker_on_the_first_page() {
    let fixture = Fixture::new(FILES.len(), None);
    let controls = json!({"search_mode": "place", "search_query": "test query"});
    let mut request = json!({"roots": [ROOT], "control_values": controls, "limit": 1});
    let first = fixture.project_request(request.clone());
    assert_eq!(first.projection.points.len(), 1);
    assert_eq!(first.projection.points[0].media_type, "query");
    assert_eq!(first.projection.total, FILES.len() + 1);

    request["offset"] = json!(1);
    let second = fixture.project_request(request);
    assert_eq!(second.projection.points.len(), 1);
    assert_eq!(second.projection.points[0].path, "/media/a.MP4");
    assert_eq!(second.projection.total, FILES.len() + 1);
}

#[test]
fn catalog_stream_has_a_finite_body_on_a_keep_alive_connection() {
    let fixture = Fixture::new(0, None);
    let mut socket = TcpStream::connect(fixture.address).unwrap();
    socket
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    write!(socket,
        "POST /catalog/stream HTTP/1.1\r\nHost: {}\r\nContent-Type: application/json\r\nContent-Length: 2\r\n\r\n{{}}",
        fixture.address,
    ).unwrap();
    let mut read = BufReader::new(socket);
    let mut chunked = false;
    loop {
        let mut line = String::new();
        assert!(read.read_line(&mut line).unwrap() > 0);
        if line == "\r\n" {
            break;
        }
        chunked |= line.eq_ignore_ascii_case("Transfer-Encoding: chunked\r\n");
    }
    assert!(
        chunked,
        "the body must finish without requiring the socket to close"
    );
    let body = decode_chunks(&mut read);
    let final_event: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(final_event["complete"], true);
}

#[test]
fn v2_capabilities_emit_sections_scoped_drafts_and_per_pole_labels() {
    let fixture = Fixture::new(FILES.len(), None);
    let snapshot = fixture.project_request(json!({
        "roots": [ROOT],
        "client_capabilities": [
            spatial_api::CAPABILITY_PANEL_V2,
            spatial_api::CAPABILITY_AXIS_POLE_LABELS,
        ],
        "control_values": {
            "layout": "text_axes",
            "x_neg": "dark",
            "x_pos": "bright",
            "y_source": "pc:0",
            "z_source": "pc:1",
            "search_query": "bright"
        }
    }));
    assert_eq!(
        snapshot.panel.layout_hint,
        spatial_api::PanelLayoutHint::Wide
    );
    assert!(snapshot.panel.duplicate_ids().is_empty());
    assert!(matches!(
        snapshot.panel.widgets.first(),
        Some(ControlWidget::Sections { sections, .. }) if sections.len() == 2
    ));
    assert_eq!(
        snapshot.panel.submit_action_for("x_neg"),
        Some("apply_axes")
    );
    assert_eq!(
        snapshot.panel.submit_action_for("x_pos"),
        Some("apply_axes")
    );
    assert_eq!(
        snapshot.panel.submit_action_for("search_query"),
        Some("search_apply")
    );
    assert!(matches!(
        snapshot.panel.find("x_swap"),
        Some(ControlWidget::LocalAction {
            action: spatial_api::LocalActionKind::SwapValues { first, second },
            ..
        }) if first == "x_neg" && second == "x_pos"
    ));
    assert!(matches!(
        snapshot.panel.find("pca_basis_variance"),
        Some(ControlWidget::Meter { segments, .. }) if !segments.is_empty()
    ));
    assert_eq!(
        snapshot.projection.axis_pole_labels,
        Some([Some(["dark".to_owned(), "bright".to_owned()]), None, None])
    );

    // Without capabilities, the server falls back strictly to v1 flat widgets and omits pole labels.
    let legacy = fixture.project_request(json!({
        "roots": [ROOT],
        "control_values": {
            "layout": "text_axes",
            "x_neg": "dark",
            "x_pos": "bright"
        }
    }));
    assert_eq!(
        legacy.panel.layout_hint,
        spatial_api::PanelLayoutHint::Standard
    );
    assert!(legacy.projection.axis_pole_labels.is_none());
    assert!(legacy.panel.widgets.iter().all(|w| !matches!(
        w,
        ControlWidget::Sections { .. } | ControlWidget::Segmented { .. }
    )));

    // PCA projections have no per-end pole semantics, so `axis_pole_labels` is omitted even when requested.
    let (status, body) = fixture.post(
        "/projection",
        json!({
            "roots": [ROOT],
            "client_capabilities": [spatial_api::CAPABILITY_AXIS_POLE_LABELS]
        }),
    );
    assert_eq!(status, 200, "{body}");
    let payload: Value = serde_json::from_str(&body).unwrap();
    assert!(payload["projection"].get("axis_pole_labels").is_none());
}

fn decode_chunks(read: &mut impl BufRead) -> String {
    let mut body = Vec::new();
    loop {
        let mut line = String::new();
        assert!(read.read_line(&mut line).unwrap() > 0);
        let size = usize::from_str_radix(line.trim_end(), 16).unwrap();
        body.resize(body.len() + size, 0);
        let start = body.len() - size;
        read.read_exact(&mut body[start..]).unwrap();
        let mut end = [0; 2];
        read.read_exact(&mut end).unwrap();
        assert_eq!(&end, b"\r\n");
        if size == 0 {
            return String::from_utf8(body).unwrap();
        }
    }
}
