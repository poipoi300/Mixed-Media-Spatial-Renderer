//! Shared test support: race-free test scripts, host harnesses, plugin RPC
//! sessions, and hang-bounded waits.
//!
//! A child process writes executable scripts, so this process never holds a
//! writable descriptor to one. If it did, a `fork` in another test thread could
//! keep a copy open, and running the program would fail with "Text file busy".

pub mod host;
#[cfg(unix)]
pub mod plugin;

use std::path::Path;
use std::process::Command;
use std::sync::mpsc::{self, RecvTimeoutError};
use std::time::{Duration, Instant};

/// Generous hang ceiling shared across test suites so heavily loaded machines
/// never fail waiting for real events, while true deadlocks still fail fast.
pub const HANG_LIMIT: Duration = Duration::from_secs(120);

/// Polls `sample` until it returns `Some(value)`, sleeping briefly between
/// attempts so worker threads are not starved, or panics after [`HANG_LIMIT`].
#[track_caller]
pub fn wait_for<T>(what: &str, mut sample: impl FnMut() -> Option<T>) -> T {
    let deadline = Instant::now() + HANG_LIMIT;
    loop {
        if let Some(value) = sample() {
            return value;
        }
        assert!(
            Instant::now() < deadline,
            "timed out after {}s waiting for {what}",
            HANG_LIMIT.as_secs()
        );
        std::thread::sleep(Duration::from_millis(2));
    }
}

/// Polls `ready` until it returns `true`, or panics after [`HANG_LIMIT`].
#[track_caller]
pub fn wait_until(what: &str, mut ready: impl FnMut() -> bool) {
    wait_for(what, || ready().then_some(()));
}

/// Polls `check` until it returns `Ok(value)` or [`HANG_LIMIT`] elapses,
/// reporting the last `Err(detail)` on timeout.
#[track_caller]
pub fn wait_until_or_report<T>(
    description: &str,
    poll_interval: Duration,
    mut check: impl FnMut() -> Result<T, String>,
) -> T {
    let deadline = Instant::now() + HANG_LIMIT;
    loop {
        match check() {
            Ok(value) => return value,
            Err(detail) => {
                assert!(
                    Instant::now() < deadline,
                    "timed out after {}s waiting for {description}: {detail}",
                    HANG_LIMIT.as_secs()
                );
                std::thread::sleep(poll_interval);
            }
        }
    }
}

/// Waits for one value on `rx` within [`HANG_LIMIT`].
#[track_caller]
pub fn recv_within<T>(rx: &mpsc::Receiver<T>, description: &str) -> T {
    match rx.recv_timeout(HANG_LIMIT) {
        Ok(value) => value,
        Err(RecvTimeoutError::Timeout) => {
            panic!(
                "timed out after {}s waiting for {description}",
                HANG_LIMIT.as_secs()
            )
        }
        Err(RecvTimeoutError::Disconnected) => {
            panic!("channel closed while waiting for {description}")
        }
    }
}

fn run(command: &mut Command) {
    let output = command.output().expect("start the writing process");
    assert!(
        output.status.success(),
        "{command:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

/// Writes `script`, which starts with its `#!` line, to `path` and makes it
/// executable.
#[cfg(unix)]
pub fn write_script(path: impl AsRef<Path>, script: &str) {
    run(Command::new("/bin/sh")
        .args([
            "-c",
            r#"printf %s "$2" > "$1" && chmod 755 -- "$1""#,
            "write_script",
        ])
        .arg(path.as_ref())
        .arg(script));
}

/// Writes a launcher script that re-executes the current test binary on the
/// exact test function `test_name`, prefixed with optional shell environment
/// assignments (e.g. `"FOO=bar"` or `""`).
#[cfg(unix)]
pub fn write_self_exec_launcher(path: impl AsRef<Path>, test_name: &str, env_prefix: &str) {
    let exe = std::env::current_exe().expect("current test executable path");
    let escaped = exe
        .to_str()
        .expect("UTF-8 test executable path")
        .replace('\'', "'\"'\"'");
    let prefix = if env_prefix.is_empty() {
        String::new()
    } else {
        format!("{env_prefix} ")
    };
    let script = format!("#!/bin/sh\n{prefix}exec '{escaped}' --exact {test_name} --nocapture\n");
    write_script(path, &script);
}

/// Copies the executable `from` to `to`.
pub fn copy_program(from: impl AsRef<Path>, to: impl AsRef<Path>) {
    if cfg!(unix) {
        run(Command::new("cp")
            .arg("--")
            .arg(from.as_ref())
            .arg(to.as_ref()));
    } else {
        // Windows has no `fork` to leak the descriptor through.
        std::fs::copy(from, to).expect("copy the program");
    }
}

#[cfg(test)]
mod wait_tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn wait_helpers_return_once_condition_becomes_ready() {
        let polls = AtomicUsize::new(0);
        let value = wait_for("poll counter", || {
            let n = polls.fetch_add(1, Ordering::Relaxed) + 1;
            (n >= 3).then_some(n)
        });
        assert_eq!(value, 3);

        let mut ready = 0usize;
        wait_until("ready flag", || {
            ready += 1;
            ready >= 2
        });
        assert_eq!(ready, 2);
    }
}

#[cfg(test)]
mod host_tests {
    use std::io::Write;
    use std::net::TcpListener;
    use std::sync::mpsc;
    use std::thread;

    use spatial_api::{CatalogStreamEvent, ProjectionRequest};

    use crate::host::{HostHarness, StreamSession, DEFAULT_TOKEN};

    #[test]
    fn in_process_harness_serves_and_stops_cleanly() {
        let harness = HostHarness::in_process(
            DEFAULT_TOKEN,
            || {},
            |req, _| {
                let body = r#"{"status":"ok","version":"0.1.0","capabilities":[]}"#;
                let _ = req.respond(tiny_http::Response::from_string(body));
            },
        );
        let health = harness.wait_health();
        assert_eq!(health.status, "ok");
    }

    #[test]
    fn in_process_harness_drop_joins_in_flight_request_handlers() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::{Arc, Mutex};

        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let release_rx = Mutex::new(release_rx);
        let handler_finished = Arc::new(AtomicBool::new(false));
        let finished_flag = Arc::clone(&handler_finished);
        let harness = HostHarness::in_process(
            DEFAULT_TOKEN,
            move || {
                let _ = release_tx.send(());
            },
            move |req, _| {
                let _ = entered_tx.send(());
                let _ = release_rx.lock().unwrap().recv_timeout(crate::HANG_LIMIT);
                thread::sleep(std::time::Duration::from_millis(30));
                let _ = req.respond(tiny_http::Response::from_string("ok"));
                finished_flag.store(true, Ordering::Release);
            },
        );
        let client = harness.client.clone();
        let url = format!("{}/hold", harness.url);
        let caller = thread::spawn(move || client.get(&url).send().unwrap().text().unwrap());
        crate::recv_within(&entered_rx, "request handler entered");
        assert!(!handler_finished.load(Ordering::Acquire));
        drop(harness);
        assert!(
            handler_finished.load(Ordering::Acquire),
            "HostHarness::drop returned before in-flight request handler exited"
        );
        assert_eq!(caller.join().unwrap(), "ok");
    }

    #[test]
    fn stream_session_decodes_chunked_ndjson_and_drops_before_server_closes() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let (done_tx, done_rx) = mpsc::channel();
        let server = thread::spawn(move || {
            let (mut sock, _) = listener.accept().unwrap();
            let mut req_buf = [0u8; 2048];
            let _ = std::io::Read::read(&mut sock, &mut req_buf);
            let event = serde_json::to_string(&CatalogStreamEvent::Heartbeat).unwrap() + "\n";
            // Split the single JSON line across two chunks to test reassembly.
            let mid = event.len() / 2;
            let (a, b) = event.split_at(mid);
            let response = format!(
                "HTTP/1.1 200 OK\r\n\
                 Content-Type: application/x-ndjson\r\n\
                 Transfer-Encoding: chunked\r\n\
                 Connection: close\r\n\r\n\
                 {:x}\r\n{a}\r\n{:x}\r\n{b}\r\n",
                a.len(),
                b.len()
            );
            sock.write_all(response.as_bytes()).unwrap();
            sock.flush().unwrap();
            // Hold the connection open without sending any more bytes until
            // after StreamSession::drop completes on the main thread.
            let _ = done_rx.recv();
        });

        let session = StreamSession::open(
            &format!("http://{addr}"),
            DEFAULT_TOKEN,
            &ProjectionRequest::new(10),
        );
        let ev = session.next_event();
        assert!(matches!(ev, CatalogStreamEvent::Heartbeat));
        // Because the server never writes again until `done_tx.send(())`,
        // returning from `drop(session)` proves the client closed its socket
        // directly instead of waiting on the server.
        drop(session);
        let _ = done_tx.send(());
        server.join().unwrap();
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::path::PathBuf;

    /// Creates and runs programs on several threads at once, so each thread
    /// forks while the others have just written theirs.
    fn stress(create: impl Fn(&Path) + Sync) {
        let scratch = tempfile::tempdir().unwrap();
        std::thread::scope(|scope| {
            for thread in 0..8 {
                let (create, scratch) = (&create, scratch.path());
                scope.spawn(move || {
                    for round in 0..100 {
                        let program = scratch.join(format!("{thread}-{round}"));
                        create(&program);
                        let status = Command::new(&program).status().unwrap();
                        assert!(status.success());
                    }
                });
            }
        });
    }

    #[test]
    fn written_scripts_run_while_other_threads_fork() {
        stress(|path| write_script(path, "#!/bin/sh\nexit 0\n"));
    }

    #[test]
    fn copied_programs_run_while_other_threads_fork() {
        stress(|path| copy_program("/bin/true", path));
    }

    #[test]
    fn scripts_keep_their_exact_text() {
        let scratch = tempfile::tempdir().unwrap();
        let path = scratch.path().join("it's a script");
        let script = "#!/bin/sh\nprintf '%s\\n' \"$0\" \\\\ $1";
        write_script(&path, script);
        assert_eq!(std::fs::read_to_string(path).unwrap(), script);
    }

    fn rust_sources(dir: &Path, found: &mut Vec<PathBuf>) {
        for entry in std::fs::read_dir(dir).unwrap() {
            let entry = entry.unwrap();
            let path = entry.path();
            if entry.file_type().unwrap().is_dir() {
                if entry.file_name() != "target" && entry.file_name() != "spatial_test_support" {
                    rust_sources(&path, found);
                }
            } else if path.extension().is_some_and(|extension| extension == "rs") {
                found.push(path);
            }
        }
    }

    /// Looks for a file that holds a script and sets an executable mode. It does
    /// not notice programs that are copied; those belong in [`copy_program`].
    #[test]
    fn no_other_source_makes_its_own_scripts_executable() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let mut sources = Vec::new();
        for dir in ["crates", "plugins"] {
            rust_sources(&root.join(dir), &mut sources);
        }
        assert!(sources.len() > 100, "found only {}", sources.len());
        let offenders: Vec<_> = sources
            .into_iter()
            .filter(|path| {
                let source = std::fs::read_to_string(path).unwrap();
                source.contains("#!/")
                    && ["from_mode(0o7", "set_mode(0o7", ".mode(0o7"]
                        .iter()
                        .any(|mode| source.contains(mode))
            })
            .collect();
        assert!(
            offenders.is_empty(),
            "if a test here runs a script it wrote, write it with \
             spatial_test_support::write_script; otherwise narrow this check: {offenders:#?}"
        );
    }
}
