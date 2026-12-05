//! Loopback HTTP endpoints for the spatial viewer and search clients.

use std::io::{self, Read, Write};
use std::sync::mpsc::{sync_channel, RecvTimeoutError};
use std::time::Duration;

use serde::{de::DeserializeOwned, Deserialize, Serialize};
use serde_json::json;
use spatial_api::ProjectionRequest;
use tiny_http::{Header, Method, Request, Response};

use crate::service::{CatalogEvent, Service};

const JSON: &str = "application/json";
const HEARTBEAT: &[u8] = b"{\"kind\":\"heartbeat\"}\n";
const MAX_BODY: usize = 16 * 1024 * 1024;

#[derive(Deserialize)]
struct SearchRequest {
    #[serde(default)]
    roots: Vec<String>,
    query: String,
    #[serde(default)]
    limit: usize,
}

pub fn handle(mut request: Request, service: &Service, port: u16) -> io::Result<()> {
    if let Some(reason) = foreign_request_reason(&request, port) {
        return json_response(request, 403, &json!({ "error": reason }));
    }

    let path = request.url().split('?').next().unwrap_or_default();
    match (request.method(), path) {
        (Method::Get, "/health") => json_response(
            request,
            200,
            &json!({
                "status": "ok",
                "capabilities": [
                    spatial_api::CAPABILITY_PANEL_V2,
                    spatial_api::CAPABILITY_AXIS_POLE_LABELS,
                ],
            }),
        ),
        (Method::Post, "/projection") => match read_body(&mut request) {
            Ok(body) => match service.projection(&body) {
                Ok(snapshot) => json_response(request, 200, &snapshot),
                Err(error) => json_response(request, 503, &json!({"error": error})),
            },
            Err(error) => json_response(request, 400, &json!({"error": error})),
        },
        (Method::Post, "/catalog/stream") => {
            let body = read_body(&mut request);
            respond_catalog(request, service, body)
        }
        (Method::Post, "/search") => {
            let body: SearchRequest = match read_body(&mut request) {
                Ok(body) => body,
                Err(error) => return json_response(request, 400, &json!({"error": error})),
            };
            let limit = if body.limit == 0 { 50 } else { body.limit };
            match service.search(&body.roots, &body.query, limit) {
                Ok(hits) => json_response(request, 200, &hits),
                Err(error) => json_response(request, 502, &json!({"error": error})),
            }
        }
        _ => json_response(request, 404, &json!({"error": "Not found"})),
    }
}

fn foreign_request_reason(request: &Request, port: u16) -> Option<&'static str> {
    let headers = |field: &'static str| {
        request
            .headers()
            .iter()
            .filter(move |header| header.field.equiv(field))
            .map(|header| header.value.as_str())
    };
    if headers("Origin").next().is_some() {
        return Some("Requests from web pages are refused.");
    }

    let mut host = headers("Host");
    let allowed_hosts = [format!("127.0.0.1:{port}"), format!("localhost:{port}")];
    if !host.next().is_some_and(|host| {
        allowed_hosts
            .iter()
            .any(|allowed| host.eq_ignore_ascii_case(allowed))
    }) || host.next().is_some()
    {
        return Some("Requests must address this server as 127.0.0.1 or localhost.");
    }

    let mut content_type = headers("Content-Type");
    if *request.method() == Method::Post
        && (!content_type.next().is_some_and(|value| {
            value
                .split(';')
                .next()
                .is_some_and(|mime| mime.trim().eq_ignore_ascii_case(JSON))
        }) || content_type.next().is_some())
    {
        return Some("POST bodies must be sent as application/json.");
    }
    None
}

fn read_body<T: DeserializeOwned>(request: &mut Request) -> Result<T, String> {
    let mut bytes = Vec::new();
    request
        .as_reader()
        .take((MAX_BODY + 1) as u64)
        .read_to_end(&mut bytes)
        .map_err(|error| format!("Could not read request body: {error}"))?;
    if bytes.len() > MAX_BODY {
        return Err("Request body exceeds 16 MiB.".to_owned());
    }
    serde_json::from_slice(&bytes).map_err(|error| format!("Invalid request body: {error}"))
}

fn json_response(request: Request, status: u16, body: &impl Serialize) -> io::Result<()> {
    let bytes = serde_json::to_vec(body)?;
    request.respond(
        Response::from_data(bytes)
            .with_status_code(status)
            .with_header(Header::from_bytes("Content-Type", JSON).expect("valid JSON header")),
    )
}

fn respond_catalog(
    request: Request,
    service: &Service,
    body: Result<ProjectionRequest, String>,
) -> io::Result<()> {
    // Flush each event and heartbeat independently of tiny_http's body buffer.
    // Frame the end explicitly because clients may keep their TCP connection open.
    let mut writer = request.into_writer();
    writer.write_all(
        b"HTTP/1.1 200 OK\r\nContent-Type: application/x-ndjson\r\n\
          Cache-Control: no-store\r\nTransfer-Encoding: chunked\r\n\r\n",
    )?;
    writer.flush()?;

    let (send, receive) = sync_channel(1);
    std::thread::scope(|scope| {
        let receive = receive;
        scope.spawn(move || {
            let emit = |event: CatalogEvent<'_>| {
                let encoded = serde_json::to_vec(&event);
                send.send(encoded).is_ok()
            };
            let result = body.and_then(|body| service.catalog(&body, emit));
            if let Err(message) = result {
                let _ = send.send(serde_json::to_vec(&CatalogEvent::Error {
                    message: &message,
                }));
            }
        });
        loop {
            match receive.recv_timeout(Duration::from_secs(5)) {
                Ok(encoded) => {
                    let encoded = encoded?;
                    write!(writer, "{:x}\r\n", encoded.len() + 1)?;
                    writer.write_all(&encoded)?;
                    writer.write_all(b"\n\r\n")?;
                }
                Err(RecvTimeoutError::Timeout) => {
                    write!(writer, "{:x}\r\n", HEARTBEAT.len())?;
                    writer.write_all(HEARTBEAT)?;
                    writer.write_all(b"\r\n")?;
                }
                Err(RecvTimeoutError::Disconnected) => {
                    writer.write_all(b"0\r\n\r\n")?;
                    return writer.flush();
                }
            }
            writer.flush()?;
        }
    })
}
