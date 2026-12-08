use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use wayland_client::Connection;

use super::{connect, peer_pid, platform_error, RawWindowId};
use crate::{Error, WindowId, WindowInfo};

const IPC_TIMEOUT: Duration = Duration::from_millis(500);
const MAX_REPLY_BYTES: u64 = 8 * 1024 * 1024;

#[derive(Serialize)]
enum Request {
    Windows,
    Workspaces,
    Outputs,
    FocusedWindow,
    Action(Action),
}

#[derive(Serialize)]
enum Action {
    FocusWindow { id: u64 },
}

#[derive(Deserialize)]
enum Response {
    Windows(Vec<Window>),
    Workspaces(Vec<Workspace>),
    Outputs(HashMap<String, Output>),
    FocusedWindow(Option<Window>),
    Handled,
}

#[derive(Deserialize)]
struct Window {
    id: u64,
    title: Option<String>,
    app_id: Option<String>,
    pid: Option<i32>,
    workspace_id: Option<u64>,
    is_focused: bool,
    layout: Option<WindowLayout>,
    focus_timestamp: Option<FocusTimestamp>,
}

#[derive(Deserialize)]
struct WindowLayout {
    window_size: (i32, i32),
}

#[derive(Deserialize, PartialEq, Eq, PartialOrd, Ord)]
struct FocusTimestamp {
    secs: u64,
    nanos: u32,
}

#[derive(Deserialize)]
struct Workspace {
    id: u64,
    output: Option<String>,
}

#[derive(Deserialize)]
struct Output {
    logical: Option<LogicalOutput>,
}

#[derive(Deserialize)]
struct LogicalOutput {
    scale: f64,
}

/// The IPC and Wayland sockets must belong to the same compositor. A
/// nested Wayland session can inherit NIRI_SOCKET from its parent.
pub(super) struct Niri {
    path: PathBuf,
    pub(super) pid: u32,
}

impl Niri {
    pub(super) fn for_connection(connection: &Connection) -> Result<Option<Self>, Error> {
        let Some(path) = std::env::var_os("NIRI_SOCKET").filter(|path| !path.is_empty()) else {
            return Ok(None);
        };
        let path = PathBuf::from(path);
        let socket = match UnixStream::connect(&path) {
            Ok(socket) => socket,
            Err(error) => {
                log::debug!("niri IPC is unavailable: {error}");
                return Ok(None);
            }
        };
        let pid = peer_pid(&socket)?;
        if peer_pid(connection.backend().poll_fd())? != pid {
            return Ok(None);
        }
        Ok(Some(Self { path, pid }))
    }

    pub(super) fn current() -> Result<Self, Error> {
        Self::for_connection(&connect()?)?.ok_or(Error::UnsupportedPlatform)
    }

    pub(super) fn for_window(window: RawWindowId) -> Result<(Self, u64), Error> {
        let RawWindowId::Niri { compositor, id } = window else {
            return Err(match window {
                RawWindowId::ForeignToplevel(_) => {
                    Error::UnsupportedFeature("per-window capture and focus require niri")
                }
                _ => Error::WindowClosed,
            });
        };
        let niri = Self::current()?;
        if niri.pid != compositor {
            return Err(Error::WindowClosed);
        }
        Ok((niri, id))
    }

    pub(super) fn list_windows(&self) -> Result<Vec<WindowInfo>, Error> {
        let mut windows = self.windows()?;
        // IPC supplies focus recency. It does not expose a global stacking
        // order across niri's scrolling and floating layouts.
        windows.sort_by(|a, b| {
            b.is_focused
                .cmp(&a.is_focused)
                .then_with(|| b.focus_timestamp.cmp(&a.focus_timestamp))
                .then_with(|| a.id.cmp(&b.id))
        });
        let scales = self.scales()?;
        Ok(windows
            .into_iter()
            .filter_map(|window| {
                let scale = window
                    .workspace_id
                    .and_then(|id| scales.get(&id).copied())
                    .unwrap_or(1.0);
                window.info(self.pid, scale)
            })
            .collect())
    }

    pub(super) fn contains(&self, id: u64) -> Result<bool, Error> {
        self.window_focus(id).map(|focus| focus.is_some())
    }

    pub(super) fn window_focus(&self, id: u64) -> Result<Option<bool>, Error> {
        Ok(self
            .windows()?
            .into_iter()
            .find(|window| window.id == id)
            .map(|window| window.is_focused))
    }

    pub(super) fn focused(&self) -> Result<Option<WindowId>, Error> {
        let Response::FocusedWindow(window) = self.request(Request::FocusedWindow)? else {
            return Err(unexpected_reply());
        };
        Ok(window.map(|window| window_id(self.pid, window.id)))
    }

    pub(super) fn focus(&self, id: u64) -> Result<(), Error> {
        if !self.contains(id)? {
            return Err(Error::WindowClosed);
        }
        match self.request(Request::Action(Action::FocusWindow { id }))? {
            Response::Handled => Ok(()),
            _ => Err(unexpected_reply()),
        }
    }

    fn windows(&self) -> Result<Vec<Window>, Error> {
        match self.request(Request::Windows)? {
            Response::Windows(windows) => Ok(windows),
            _ => Err(unexpected_reply()),
        }
    }

    fn scales(&self) -> Result<HashMap<u64, f64>, Error> {
        let Response::Workspaces(workspaces) = self.request(Request::Workspaces)? else {
            return Err(unexpected_reply());
        };
        let Response::Outputs(outputs) = self.request(Request::Outputs)? else {
            return Err(unexpected_reply());
        };
        Ok(workspaces
            .into_iter()
            .filter_map(|workspace| {
                let output = outputs.get(workspace.output.as_ref()?)?;
                Some((workspace.id, output.logical.as_ref()?.scale))
            })
            .collect())
    }

    fn request(&self, request: Request) -> Result<Response, Error> {
        let mut socket = UnixStream::connect(&self.path)
            .map_err(|error| platform_error("connecting to niri IPC", error))?;
        if peer_pid(&socket)? != self.pid {
            return Err(Error::WindowClosed);
        }
        let mut command = serde_json::to_vec(&request)
            .map_err(|error| platform_error("encoding a niri IPC request", error))?;
        command.push(b'\n');
        let mut reply = String::new();
        socket
            .set_write_timeout(Some(IPC_TIMEOUT))
            .and_then(|()| socket.set_read_timeout(Some(IPC_TIMEOUT)))
            .and_then(|()| socket.write_all(&command))
            .and_then(|()| {
                BufReader::new(socket)
                    .take(MAX_REPLY_BYTES)
                    .read_line(&mut reply)
            })
            .map_err(|error| platform_error("communicating with niri IPC", error))?;
        parse_reply(&reply)
    }
}

fn parse_reply(reply: &str) -> Result<Response, Error> {
    serde_json::from_str::<Result<Response, String>>(reply)
        .map_err(|error| platform_error("decoding a niri IPC reply", error))?
        .map_err(|error| platform_error("niri IPC declined a request", error))
}

fn unexpected_reply() -> Error {
    Error::Platform("niri IPC returned an unexpected reply".into())
}

fn window_id(compositor: u32, id: u64) -> WindowId {
    WindowId(RawWindowId::Niri { compositor, id })
}

impl Window {
    fn info(self, compositor: u32, scale: f64) -> Option<WindowInfo> {
        let title = self
            .title
            .filter(|title| !title.is_empty())
            .or_else(|| self.app_id.filter(|id| !id.is_empty()))?;
        let process_id = self
            .pid
            .and_then(|pid| u32::try_from(pid).ok())
            .unwrap_or(0);
        let executable_name = (process_id != 0)
            .then(|| executable_name(process_id))
            .flatten();
        let (width, height) = self.layout.map_or((0, 0), |layout| layout.window_size);
        Some(WindowInfo {
            id: window_id(compositor, self.id),
            title,
            executable_name,
            process_id,
            width: (f64::from(width) * scale).round() as u32,
            height: (f64::from(height) * scale).round() as u32,
        })
    }
}

fn executable_name(pid: u32) -> Option<String> {
    let path = PathBuf::from("/proc").join(pid.to_string());
    if let Ok(executable) = std::fs::read_link(path.join("exe")) {
        return executable
            .file_name()
            .map(|name| name.to_string_lossy().into_owned());
    }
    std::fs::read_to_string(path.join("comm"))
        .ok()
        .map(|name| name.trim_end().to_owned())
        .filter(|name| !name.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_niri_metadata_to_window_info() {
        let pid = std::process::id();
        let reply = format!(
            r#"{{"Ok":{{"Windows":[{{"id":35,"title":"Editor","app_id":"editor","pid":{pid},"workspace_id":4,"is_focused":true,"layout":{{"window_size":[640,480]}},"focus_timestamp":{{"secs":12,"nanos":8}}}},{{"id":37,"title":"","app_id":"org.example.App","pid":null,"is_focused":false}}]}}}}"#
        );
        let Response::Windows(windows) = parse_reply(&reply).unwrap() else {
            panic!("expected windows");
        };
        let mut windows = windows.into_iter();
        let editor = windows.next().unwrap().info(9, 1.5).unwrap();
        assert_eq!(editor.id, window_id(9, 35));
        assert_eq!(editor.process_id, pid);
        assert!(editor.executable_name.is_some());
        assert_eq!(editor.title, "Editor");
        assert_eq!((editor.width, editor.height), (960, 720));

        let app = windows.next().unwrap().info(9, 1.0).unwrap();
        assert_eq!(app.title, "org.example.App");
        assert_eq!(app.process_id, 0);
        assert_eq!(app.executable_name, None);
        assert_eq!((app.width, app.height), (0, 0));
    }

    #[test]
    fn maps_rejected_and_malformed_ipc_replies() {
        assert!(
            matches!(parse_reply(r#"{"Err":"declined"}"#), Err(Error::Platform(message)) if message.contains("declined"))
        );
        assert!(
            matches!(parse_reply(r#"{"Ok":"bogus"}"#), Err(Error::Platform(message)) if message.contains("decoding"))
        );
        assert!(matches!(
            parse_reply(r#"{"Ok":{"FocusedWindow":null}}"#),
            Ok(Response::FocusedWindow(None))
        ));
        assert_eq!(
            serde_json::to_string(&Request::Action(Action::FocusWindow { id: 42 })).unwrap(),
            r#"{"Action":{"FocusWindow":{"id":42}}}"#
        );
    }
}
