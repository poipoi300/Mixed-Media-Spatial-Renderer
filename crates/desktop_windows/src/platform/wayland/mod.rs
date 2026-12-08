//! Niri IPC for window identity and focus, PipeWire for niri frames, and
//! the foreign-toplevel protocol for enumeration on other compositors.

mod capture;
mod foreign_toplevel;
mod niri;
mod pipewire;
mod screen_cast;

use std::os::unix::net::UnixStream;

use rustix::net::sockopt::socket_peercred;
use wayland_client::Connection;

use crate::{Error, WindowId, WindowInfo};

pub(crate) use capture::CaptureSession;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub(crate) enum RawWindowId {
    Niri { compositor: u32, id: u64 },
    ForeignToplevel(u64),
    Synthetic(u32),
}

pub(crate) fn list_windows() -> Result<Vec<WindowInfo>, Error> {
    let session = connect()?;
    if let Some(niri) = niri::Niri::for_connection(&session)? {
        return niri.list_windows();
    }
    foreign_toplevel::list_windows(session)
}

pub(crate) fn focused_window() -> Result<Option<WindowId>, Error> {
    niri::Niri::current()?.focused()
}

pub(crate) fn focus_window(window: RawWindowId) -> Result<(), Error> {
    let (niri, id) = niri::Niri::for_window(window)?;
    niri.focus(id)
}

fn connect() -> Result<Connection, Error> {
    // Open our own connection. WAYLAND_SOCKET is a one-shot inherited fd
    // that the application's window toolkit may need.
    let display = std::env::var_os("WAYLAND_DISPLAY").ok_or(Error::UnsupportedPlatform)?;
    let path = std::path::PathBuf::from(display);
    let path = if path.is_absolute() {
        path
    } else {
        std::env::var_os("XDG_RUNTIME_DIR")
            .map(std::path::PathBuf::from)
            .ok_or(Error::UnsupportedPlatform)?
            .join(path)
    };
    let socket = UnixStream::connect(path)
        .map_err(|error| platform_error("connecting to the Wayland compositor", error))?;
    Connection::from_socket(socket)
        .map_err(|error| platform_error("opening a Wayland connection", error))
}

fn platform_error(context: &str, error: impl std::fmt::Display) -> Error {
    Error::Platform(format!("{context}: {error}"))
}

fn peer_pid(socket: impl std::os::fd::AsFd) -> Result<u32, Error> {
    let credentials = socket_peercred(socket)
        .map_err(|error| platform_error("reading compositor socket credentials", error))?;
    Ok(credentials.pid.as_raw_nonzero().get() as u32)
}
