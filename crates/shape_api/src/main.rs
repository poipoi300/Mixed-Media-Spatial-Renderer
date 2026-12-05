//! A minimal server for the viewer, arranging local media into 3D shapes.
//!
//! This exists to show that the viewer's API is not shaped around the
//! server it was first written against. It has no concept of dimensions or
//! axes; it publishes a shape dropdown, a radius slider, a jitter toggle, a
//! seed field and a randomize button, and the viewer renders exactly those
//! because a server describes its own controls.
//!
//! The whole contract is three endpoints:
//!
//! * `GET  /health`         — readiness
//! * `POST /catalog/stream` — NDJSON snapshots; this server sends one
//! * `POST /projection`     — one snapshot for a set of control values
//!
//! ```text
//! cargo run -p shape_api -- --port 8766
//! cargo run -p spatial_viewer -- --api http://127.0.0.1:8766
//! ```
//!
//! Alongside folders, the viewer can send URL catalogs: web pages whose
//! images and videos this server downloads (see the `url_catalog` crate)
//! and lays out as folders nested by catalog, page and linked page.

mod hierarchy;
mod media;
mod panel;
mod shapes;
mod url_stream;

use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};

use media::WebItem;
use serde::{Deserialize, Serialize};
use spatial_api::{
    ControlValues, MediaDownload, MediaDownloadRequest, MediaStreamRequest, UrlCatalog,
};
use tiny_http::{Header, Request, Response, Server};
use url_catalog::FetchOptions;

use panel::{
    build_snapshot_for_capabilities, CatalogSnapshot, Controls, ServerState, RANDOMIZE_CONTROL,
};

/// One line of the NDJSON catalog stream. Flattening the snapshot keeps the
/// event and the `/projection` body the same shape without splicing JSON
/// text, which cannot survive nested objects.
#[derive(Debug, Serialize)]
struct SnapshotEvent<'a> {
    kind: &'static str,
    complete: bool,
    roots: Vec<String>,
    #[serde(flatten)]
    snapshot: &'a CatalogSnapshot,
}

/// The viewer's request body. Every control value arrives on every request,
/// so this server keeps no per-client state.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub(crate) struct ProjectionRequest {
    roots: Vec<String>,
    url_catalogs: Vec<UrlCatalog>,
    control_values: ControlValues,
    activated: Option<String>,
    limit: usize,
    client_capabilities: Vec<String>,
}

impl ProjectionRequest {
    pub(crate) fn limit(&self) -> usize {
        if self.limit == 0 {
            10_000
        } else {
            self.limit
        }
    }

    pub(crate) fn panel_v2(&self) -> bool {
        self.client_capabilities
            .iter()
            .any(|cap| cap == spatial_api::CAPABILITY_PANEL_V2)
    }
}

fn main() {
    let ServerOptions { port, fetch } = parse_arguments();
    let address = format!("127.0.0.1:{port}");
    let server = match Server::http(&address) {
        Ok(server) => server,
        Err(error) => {
            eprintln!("Failed to listen on {address}: {error}");
            std::process::exit(1);
        }
    };
    println!("Shape API listening on http://{address}");
    println!("Point the viewer at it:");
    println!("    cargo run --release -p spatial_viewer -- --api http://{address}");

    // Each request runs on a thread of its own, so a URL catalog load,
    // which can take minutes, never holds up a reprojection or a newer load.
    // The threads only share `state`, behind its mutex.
    let state = Mutex::new(ServerState::default());
    std::thread::scope(|scope| {
        for request in server.incoming_requests() {
            let (state, fetch) = (&state, &fetch);
            scope.spawn(move || {
                if let Err(error) = handle(request, state, fetch, port) {
                    eprintln!("Request failed: {error}");
                }
            });
        }
    });
}

struct ServerOptions {
    port: u16,
    fetch: FetchOptions,
}

/// Where URL catalogs download to when `--url-cache` is not given.
fn default_url_cache() -> PathBuf {
    dirs::cache_dir()
        .unwrap_or_else(std::env::temp_dir)
        .join("shape_api")
        .join("url_catalogs")
}

fn parse_arguments() -> ServerOptions {
    let mut port = 8766;
    let mut fetch = FetchOptions::new(default_url_cache());
    let mut args = std::env::args().skip(1);
    let value_of = |flag: &str, value: Option<String>| -> String {
        value.unwrap_or_else(|| {
            eprintln!("Missing value for {flag}");
            std::process::exit(2);
        })
    };
    while let Some(flag) = args.next() {
        match flag.as_str() {
            "--port" => match value_of(&flag, args.next()).parse() {
                Ok(parsed) => port = parsed,
                Err(error) => {
                    eprintln!("Invalid value for --port: {error}");
                    std::process::exit(2);
                }
            },
            "--url-cache" => fetch.cache_dir = PathBuf::from(value_of(&flag, args.next())),
            "--yt-dlp" => fetch.yt_dlp = PathBuf::from(value_of(&flag, args.next())),
            "--cookies-from-browser" => {
                let browser = value_of(&flag, args.next());
                fetch.cookies_from_browser = (browser != "none").then_some(browser);
            }
            "--help" | "-h" => {
                println!(
                    "\
Shape API — a minimal server for the spatial viewer

USAGE:
    shape_api [OPTIONS]

Arranges the images and videos under the folders the viewer's start menu
sends, and those of the web pages it sends as URL catalogs, into a
selectable 3D shape. Folders and URLs are chosen in the viewer, not here.

OPTIONS:
    --port <PORT>                Port to listen on [default: 8766]
    --url-cache <DIR>            Where URL catalogs download to
                                 [default: the user cache folder's shape_api/url_catalogs]
    --yt-dlp <PATH>              yt-dlp executable [default: yt-dlp]
    --cookies-from-browser <B>   Browser whose cookies URL catalogs use: `zen`,
                                 any value of yt-dlp's --cookies-from-browser
                                 (`firefox`, `chrome`, ...), or `none`
                                 [default: zen]
    -h, --help                   Print help
"
                );
                std::process::exit(0);
            }
            unknown => {
                eprintln!("Unknown argument: {unknown}");
                std::process::exit(2);
            }
        }
    }
    ServerOptions { port, fetch }
}

/// Why a request does not come from the viewer, if it does not.
///
/// A catalog load fetches pages with the user's browser cookies, so a web
/// page must not be able to start one. A page's cross-site POST either names
/// its `Origin` or, to avoid a CORS preflight, sends a body type other than
/// JSON; a DNS-rebinding page sends its own host name. The viewer does none
/// of these.
fn foreign_request_reason(request: &Request, port: u16) -> Option<&'static str> {
    let header = |name: &'static str| {
        request
            .headers()
            .iter()
            .find(|header| header.field.equiv(name))
            .map(|header| header.value.as_str().to_ascii_lowercase())
    };
    if header("Origin").is_some() {
        return Some("Requests from web pages are refused.");
    }
    let allowed_hosts = [format!("127.0.0.1:{port}"), format!("localhost:{port}")];
    if !header("Host").is_some_and(|host| allowed_hosts.contains(&host)) {
        return Some("Requests must address this server as 127.0.0.1 or localhost.");
    }
    let json_body = header("Content-Type")
        .is_some_and(|content_type| content_type.starts_with("application/json"));
    if request.method().as_str() == "POST" && !json_body {
        return Some("POST bodies must be sent as application/json.");
    }
    None
}

fn handle(
    mut request: Request,
    state: &Mutex<ServerState>,
    fetch: &FetchOptions,
    port: u16,
) -> std::io::Result<()> {
    if let Some(reason) = foreign_request_reason(&request, port) {
        return request.respond(Response::from_string(reason).with_status_code(403));
    }
    let url = request
        .url()
        .split('?')
        .next()
        .unwrap_or_default()
        .to_owned();
    match (request.method().as_str(), url.as_str()) {
        ("GET", "/health") => respond_json(request, health_body()),
        ("POST", "/projection") => {
            let parsed = read_request(&mut request);
            match parsed {
                Ok(body) => respond_json(request, encode(&project(state, &body))),
                Err(message) => respond_json(request, error_event(&message)),
            }
        }
        ("POST", "/catalog/stream") => {
            let parsed = read_request(&mut request);
            match parsed {
                Ok(body) if !body.url_catalogs.is_empty() => {
                    url_stream::respond(request, state, &body, fetch)
                }
                // One complete snapshot: folders alone have nothing to
                // stream progressively, which the NDJSON contract allows.
                Ok(body) => respond_ndjson(request, format!("{}\n", stream_event(state, &body))),
                Err(message) => respond_ndjson(request, format!("{}\n", error_event(&message))),
            }
        }
        ("POST", "/media/stream") => {
            let answer = read_body::<MediaStreamRequest>(&mut request)
                .and_then(|body| web_item(state, &body.path))
                .and_then(|web| {
                    url_catalog::resolve_stream(&web.item, &web.catalog_directory, fetch)
                        .map_err(|message| (500, message))
                });
            respond_answer(request, answer)
        }
        ("POST", "/media/download") => {
            let answer = read_body::<MediaDownloadRequest>(&mut request).and_then(|body| {
                let web = web_item(state, &body.path)?;
                let destination = body.directory.as_deref().map(Path::new);
                // A download runs to the end: the viewer waits for it, and
                // a copy cut short is worth nothing.
                let cancel = AtomicBool::new(false);
                url_catalog::save_media(
                    &web.item,
                    &web.catalog_directory,
                    destination,
                    fetch,
                    &cancel,
                )
                .map(|saved| MediaDownload {
                    saved_path: saved.display().to_string(),
                })
                .map_err(|message| (500, message))
            });
            respond_answer(request, answer)
        }
        _ => request.respond(Response::from_string("Not found").with_status_code(404)),
    }
}

/// The fetched item shown at `path`, which the media requests act on. Only
/// files this server fetched qualify, so a request cannot reach any other.
fn web_item(state: &Mutex<ServerState>, path: &str) -> Result<Arc<WebItem>, (u16, String)> {
    let state = state
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    state
        .url_media
        .iter()
        .filter(|file| file.path == Path::new(path))
        .find_map(|file| file.web.clone())
        .ok_or_else(|| {
            (
                404,
                format!("{path} is not media fetched for a URL catalog."),
            )
        })
}

fn read_body<T: for<'de> Deserialize<'de>>(request: &mut Request) -> Result<T, (u16, String)> {
    let mut body = String::new();
    request
        .as_reader()
        .read_to_string(&mut body)
        .map_err(|error| (400, format!("Could not read request body: {error}")))?;
    serde_json::from_str(&body).map_err(|error| (400, format!("Invalid request body: {error}")))
}

/// The answer as JSON, or `{"error": ...}` with its status.
fn respond_answer(
    request: Request,
    answer: Result<impl Serialize, (u16, String)>,
) -> std::io::Result<()> {
    match answer {
        Ok(value) => respond_json(
            request,
            serde_json::to_string(&value).expect("answers serialize"),
        ),
        Err((status, message)) => request.respond(
            Response::from_string(serde_json::json!({ "error": message }).to_string())
                .with_status_code(status)
                .with_header(content_type("application/json")),
        ),
    }
}

/// One NDJSON stream line: a complete snapshot, since folders alone have
/// nothing to deliver progressively.
fn stream_event(state: &Mutex<ServerState>, body: &ProjectionRequest) -> String {
    let line = snapshot_line(&project(state, body), body, true);
    line.trim_end().to_owned()
}

/// `snapshot` as one NDJSON line, newline included.
pub(crate) fn snapshot_line(
    snapshot: &CatalogSnapshot,
    body: &ProjectionRequest,
    complete: bool,
) -> String {
    let event = SnapshotEvent {
        kind: "snapshot",
        complete,
        roots: body.roots.clone(),
        snapshot,
    };
    let line = serde_json::to_string(&event)
        .unwrap_or_else(|error| error_event(&format!("Failed to encode snapshot: {error}")));
    format!("{line}\n")
}

/// Runs one request against the shared state.
fn project(state: &Mutex<ServerState>, body: &ProjectionRequest) -> CatalogSnapshot {
    let mut state = state
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    state.ensure_media(&body.roots, !body.url_catalogs.is_empty());
    // Pressing Randomize is what makes the next arrangement differ; the seed
    // still determines which arrangement that is.
    if body.activated.as_deref() == Some(RANDOMIZE_CONTROL) {
        state.shuffle_round += 1;
    }
    let mut controls = Controls::from_values(
        &body.control_values,
        body.activated.as_deref(),
        !body.url_catalogs.is_empty(),
    );
    // Fetching outlasts a request, so only a catalog load fetches; files
    // fetched for other URL catalogs are not shown as these.
    if state.url_catalogs != body.url_catalogs {
        state.url_catalogs.clear();
        state.url_media.clear();
        state.url_warnings.clear();
        if !body.url_catalogs.is_empty() {
            controls
                .error
                .get_or_insert_with(|| "Load the catalog to fetch its URL catalogs.".to_owned());
        }
    }
    build_snapshot_for_capabilities(&state, &controls, body.limit(), body.panel_v2())
}

fn encode(snapshot: &CatalogSnapshot) -> String {
    serde_json::to_string(snapshot)
        .unwrap_or_else(|error| error_event(&format!("Failed to encode snapshot: {error}")))
}

fn read_request(request: &mut Request) -> Result<ProjectionRequest, String> {
    let mut body = String::new();
    request
        .as_reader()
        .read_to_string(&mut body)
        .map_err(|error| format!("Could not read request body: {error}"))?;
    if body.trim().is_empty() {
        return Ok(ProjectionRequest::default());
    }
    serde_json::from_str(&body).map_err(|error| format!("Invalid request body: {error}"))
}

pub(crate) fn error_event(message: &str) -> String {
    serde_json::json!({"kind": "error", "message": message}).to_string()
}

fn respond_json(request: Request, body: String) -> std::io::Result<()> {
    request.respond(Response::from_string(body).with_header(content_type("application/json")))
}

fn respond_ndjson(request: Request, body: String) -> std::io::Result<()> {
    request.respond(Response::from_string(body).with_header(content_type("application/x-ndjson")))
}

fn content_type(value: &str) -> Header {
    Header::from_bytes(&b"Content-Type"[..], value.as_bytes())
        .expect("static content type header is valid")
}

/// `/health`: readiness plus the extensions this server implements.
fn health_body() -> String {
    serde_json::to_string(&spatial_api::HealthResponse {
        status: "ok".to_owned(),
        capabilities: vec![spatial_api::CAPABILITY_PANEL_V2.to_owned()],
    })
    .expect("health response serializes")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn health_advertises_the_panel_extensions_it_implements() {
        let health: spatial_api::HealthResponse = serde_json::from_str(&health_body()).unwrap();
        assert_eq!(health.status, "ok");
        assert_eq!(health.capabilities, [spatial_api::CAPABILITY_PANEL_V2]);
    }

    #[test]
    fn a_request_body_falls_back_to_workable_defaults() {
        let request = ProjectionRequest::default();
        assert_eq!(request.limit(), 10_000);
    }

    #[test]
    fn the_viewers_request_body_parses() {
        let body = r#"{
            "roots": ["E:/images"],
            "control_values": {"shape": "cube", "radius": 30.0, "jitter": true},
            "activated": "randomize",
            "offset": 0,
            "limit": 5000
        }"#;

        let request: ProjectionRequest = serde_json::from_str(body).unwrap();

        assert_eq!(request.roots, vec!["E:/images".to_owned()]);
        assert_eq!(request.activated.as_deref(), Some("randomize"));
        assert_eq!(request.limit(), 5000);
        assert_eq!(request.control_values.len(), 3);
    }

    /// The stream line must be a snapshot event carrying the same panel and
    /// projection the non-streaming endpoint returns, and must parse as the
    /// viewer's own `CatalogStreamEvent`.
    #[test]
    fn a_stream_snapshot_wraps_the_projection_payload() {
        let state = Mutex::new(ServerState::default());
        let body = ProjectionRequest {
            roots: vec!["fixture".to_owned()],
            ..Default::default()
        };

        let line = stream_event(&state, &body);
        let parsed: serde_json::Value = serde_json::from_str(&line).unwrap();

        assert_eq!(parsed["kind"], "snapshot");
        assert_eq!(parsed["complete"], true);
        assert_eq!(parsed["roots"][0], "fixture");
        assert!(parsed["panel"]["widgets"].is_array());
        assert!(parsed["projection"]["axis_labels"].is_array());

        // The viewer must be able to deserialize exactly this.
        let event: spatial_api::CatalogStreamEvent = serde_json::from_str(&line).unwrap();
        let spatial_api::CatalogStreamEvent::Snapshot {
            panel, complete, ..
        } = event
        else {
            panic!("expected a snapshot event");
        };
        assert!(complete);
        assert_eq!(panel.find("shape").map(|widget| widget.id()), Some("shape"));
    }

    #[test]
    fn each_randomize_press_advances_the_arrangement() {
        let state = Mutex::new(ServerState {
            roots: vec!["fixture".to_owned()],
            local_media: (0..20)
                .map(|index| crate::media::MediaFile {
                    path: std::path::PathBuf::from(format!("{index}.png")),
                    is_video: false,
                    levels: Default::default(),
                    web: None,
                })
                .collect(),
            ..ServerState::default()
        });
        let press = || {
            let body = ProjectionRequest {
                activated: Some(RANDOMIZE_CONTROL.to_owned()),
                ..Default::default()
            };
            project(&state, &body)
                .projection
                .points
                .iter()
                .map(|point| point.image_id)
                .collect::<Vec<_>>()
        };

        assert_ne!(
            press(),
            press(),
            "pressing again must keep producing new arrangements"
        );
    }
}
