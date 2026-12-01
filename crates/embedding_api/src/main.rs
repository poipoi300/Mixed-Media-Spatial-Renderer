//! A blocking local HTTP server for media-index embeddings and search.

mod backend;
mod http;
mod layout;
mod panel;
mod service;

#[cfg(all(test, unix))]
mod tests;

use std::path::PathBuf;
use std::process::ExitCode;

use backend::UnixSocketBackend;
use service::Service;
use tiny_http::Server;

const DEFAULT_PORT: u16 = 8766;
const HELP: &str = "Embedding API for the spatial viewer

Usage: embedding_api [--port <PORT>] [--socket <PATH>]

  --port <PORT>    Loopback HTTP port (default 8766)
  --socket <PATH>  media-index socket (defaults to MEDIA_INDEX_SOCKET,
                   then XDG_RUNTIME_DIR/media-index.sock)
  -h, --help       Print help";

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("{error}");
            ExitCode::FAILURE
        }
    }
}

fn run() -> Result<(), String> {
    let mut port = DEFAULT_PORT;
    let mut socket = None;
    let mut args = std::env::args_os().skip(1);
    while let Some(flag) = args.next() {
        match flag.to_str() {
            Some("--port") => {
                let raw = args.next().ok_or("Missing port for --port.")?;
                port = raw
                    .to_str()
                    .and_then(|value| value.parse().ok())
                    .ok_or_else(|| format!("Invalid port: {}", raw.to_string_lossy()))?;
            }
            Some("--socket") => {
                socket = Some(PathBuf::from(
                    args.next().ok_or("Missing path for --socket.")?,
                ))
            }
            Some("-h" | "--help") => {
                println!("{HELP}");
                return Ok(());
            }
            _ => return Err(format!("Unknown argument: {}", flag.to_string_lossy())),
        }
    }

    let service = Service::new(UnixSocketBackend::new(socket)?);
    let server =
        Server::http(("127.0.0.1", port)).map_err(|error| format!("Could not listen: {error}"))?;
    let address = server
        .server_addr()
        .to_ip()
        .ok_or("Expected a TCP listener.")?;
    println!("Embedding API listening on http://{address}");
    std::thread::scope(|scope| {
        for request in server.incoming_requests() {
            let service = &service;
            scope.spawn(move || {
                if let Err(error) = http::handle(request, service, address.port()) {
                    eprintln!("Request failed: {error}");
                }
            });
        }
    });
    Ok(())
}
