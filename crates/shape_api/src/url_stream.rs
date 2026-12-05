//! A catalog load that fetches URL catalogs, streamed as it goes.
//!
//! Fetching takes minutes where scanning folders takes moments, so this load
//! streams: a snapshot whenever new files have arrived, a heartbeat while
//! nothing has (the viewer drops a stream silent for 30 seconds), and a
//! complete snapshot at the end. The viewer hanging up cancels the fetch.

use std::io::Write;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{sync_channel, RecvTimeoutError, SyncSender};
use std::sync::Mutex;
use std::thread;
use std::time::{Duration, Instant};

use tiny_http::Request;
use url_catalog::{fetch_catalog, FetchError, FetchEvent, FetchOptions};

use crate::media::{collect_media, MediaFile};
use crate::panel::{build_snapshot_for_capabilities, Controls, ServerState};
use crate::{error_event, snapshot_line, ProjectionRequest};

const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(5);
/// The least time between two partial snapshots, so a page of a hundred
/// images costs a few snapshots rather than a hundred.
const PARTIAL_SNAPSHOT_INTERVAL: Duration = Duration::from_secs(2);
const HEARTBEAT_LINE: &str = "{\"kind\":\"heartbeat\"}\n";

/// Answers `request` with the stream. Blocks until the load ends or the
/// viewer hangs up.
pub fn respond(
    request: Request,
    state: &Mutex<ServerState>,
    body: &ProjectionRequest,
    options: &FetchOptions,
) -> std::io::Result<()> {
    // tiny_http buffers a response body it encodes, which would hold
    // heartbeats back; the head is written by hand and every line flushed.
    let mut writer = request.into_writer();
    writer.write_all(
        b"HTTP/1.1 200 OK\r\nContent-Type: application/x-ndjson\r\n\
          Cache-Control: no-store\r\nConnection: close\r\n\r\n",
    )?;
    writer.flush()?;

    let (lines, received) = sync_channel::<String>(2);
    let cancel = &AtomicBool::new(false);
    thread::scope(|scope| {
        // The loader owns the sender, so the stream ends when it returns.
        scope.spawn(move || load(state, body, options, cancel, lines));
        let result = loop {
            let line = match received.recv_timeout(HEARTBEAT_INTERVAL) {
                Ok(line) => line,
                Err(RecvTimeoutError::Timeout) => HEARTBEAT_LINE.to_owned(),
                Err(RecvTimeoutError::Disconnected) => break Ok(()),
            };
            if let Err(error) = writer
                .write_all(line.as_bytes())
                .and_then(|()| writer.flush())
            {
                break Err(error);
            }
        };
        // Finished, or the viewer is gone: either way the fetch is over.
        cancel.store(true, Ordering::Relaxed);
        // The loader may be blocked handing over a line nobody will read.
        drop(received);
        result
    })
}

/// Scans the roots, fetches every URL catalog, and sends the snapshots.
fn load(
    state: &Mutex<ServerState>,
    body: &ProjectionRequest,
    options: &FetchOptions,
    cancel: &AtomicBool,
    lines: SyncSender<String>,
) {
    let controls = Controls::from_values(&body.control_values, body.activated.as_deref(), true);
    let (this_load, shuffle_round) = {
        let mut state = state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        state.latest_url_load += 1;
        // Partial snapshots shuffle as the final one will.
        (state.latest_url_load, state.shuffle_round)
    };
    let mut partial = ServerState {
        roots: body.roots.clone(),
        local_media: collect_media(&body.roots),
        shuffle_round,
        ..ServerState::default()
    };
    let mut last_snapshot = Instant::now();
    for catalog in &body.url_catalogs {
        let catalog_start = partial.url_media.len();
        let directory = url_catalog::catalog_directory(&options.cache_dir, catalog);
        let result = fetch_catalog(catalog, options, cancel, &mut |event| match event {
            FetchEvent::Item(item) => {
                partial
                    .url_media
                    .push(MediaFile::fetched(&item, &directory));
                if last_snapshot.elapsed() >= PARTIAL_SNAPSHOT_INTERVAL {
                    last_snapshot = Instant::now();
                    let snapshot = build_snapshot_for_capabilities(
                        &partial,
                        &controls,
                        body.limit(),
                        body.panel_v2(),
                    );
                    if lines.send(snapshot_line(&snapshot, body, false)).is_err() {
                        cancel.store(true, Ordering::Relaxed);
                    }
                }
            }
            FetchEvent::Warning(message) => {
                eprintln!("warning: {message}");
                partial.url_warnings.push(message);
            }
            FetchEvent::Progress(message) => eprintln!("{message}"),
        });
        match result {
            // The fetch's own list replaces the live items: it is the same
            // files when every page was read, and the last fetch's when the
            // site could not be reached.
            Ok(fetched) => {
                partial.url_media.truncate(catalog_start);
                partial.url_media.extend(
                    fetched
                        .items
                        .iter()
                        .map(|item| MediaFile::fetched(item, &fetched.directory)),
                );
            }
            Err(FetchError::Cancelled) => return,
            Err(error) => {
                let _ = lines.send(format!("{}\n", error_event(&error.to_string())));
                return;
            }
        }
    }
    partial.url_catalogs = body.url_catalogs.clone();
    let mut state = state
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    partial.shuffle_round = state.shuffle_round;
    partial.latest_url_load = state.latest_url_load;
    let snapshot =
        build_snapshot_for_capabilities(&partial, &controls, body.limit(), body.panel_v2());
    // A newer load started meanwhile: its files are the ones to keep.
    if this_load == state.latest_url_load {
        *state = partial;
    }
    drop(state);
    let _ = lines.send(snapshot_line(&snapshot, body, true));
}
