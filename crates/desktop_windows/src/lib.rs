//! Live capture of, and input into, other applications' top-level windows.
//!
//! One API over each operating system's own facilities:
//!
//! | Platform | Capture | Input |
//! |---|---|---|
//! | Windows 10 1903+ | Windows.Graphics.Capture | passthrough: low-level hooks, the window lined up under the pointer |
//! | macOS | not yet implemented | not yet implemented |
//! | Linux (Wayland) | niri window capture via PipeWire, foreign toplevel listing on other compositors | passthrough unavailable (niri focus API only) |
//! | Linux (X11) | not yet implemented | not yet implemented |
//!
//! Unimplemented platforms compile and return [`Error::UnsupportedPlatform`]
//! from every entry point, so callers can be written once.
//!
//! On Windows, input is the user's own: while the pointer is over a captured window the
//! caller shows, [`Passthrough`] lets it through to the real window, kept
//! lined up behind the caller's. The caller describes how it draws the frame
//! ([`FrameProjection`]), so it may show it on any surface, at any scale.

// The shared plumbing backends feed (frame mailbox, delivery failures) has no
// producer until a platform has a backend.
#![cfg_attr(not(any(windows, target_os = "linux")), allow(dead_code))]

mod capture;
mod pacing;
mod passthrough;
mod platform;

pub use capture::{CaptureEnd, CaptureIndicator, CaptureOptions, CapturedFrame, WindowCapture};
pub use pacing::FramePacing;
pub use passthrough::{
    Foreground, FrameProjection, Passthrough, PassthroughAim, PassthroughEvent, PointerButton,
    ScanCode,
};

/// Identifies one top-level window for as long as it stays open. The
/// operating system may hand the same id to a window opened after this one
/// closes, so ids are not kept across sessions.
///
/// Ordered only so collections of ids can be kept in a stable order; the
/// order means nothing about the windows.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Debug)]
pub struct WindowId(platform::RawWindowId);

impl WindowId {
    /// An id that names no particular window, for tests of code that keeps
    /// ids.
    #[doc(hidden)]
    pub fn for_tests(value: u32) -> Self {
        #[cfg(target_os = "linux")]
        let id = platform::RawWindowId::Synthetic(value);
        #[cfg(not(target_os = "linux"))]
        let id = value as platform::RawWindowId;
        Self(id)
    }
}

/// A window that can be captured, as [`list_windows`] reports it.
#[derive(Clone, Debug)]
pub struct WindowInfo {
    pub id: WindowId,
    pub title: String,
    /// File name of the executable that owns the window (`notepad.exe`),
    /// when the OS lets this process see it.
    pub executable_name: Option<String>,
    /// The process that owns the window, or 0 if the compositor doesn't report it.
    pub process_id: u32,
    /// Estimated frame size in physical pixels. Either dimension is 0 if
    /// unknown. The dimensions of a delivered frame are authoritative.
    pub width: u32,
    pub height: u32,
}

/// Lists top-level windows in the order the backend can determine. Windows
/// of the calling process are included. Filter on [`WindowInfo::process_id`]
/// to avoid capturing your own windows when the backend reports their PID.
pub fn list_windows() -> Result<Vec<WindowInfo>, Error> {
    platform::list_windows()
}

/// Queries the focused window in the current niri session.
#[cfg(target_os = "linux")]
pub fn focused_window() -> Result<Option<WindowId>, Error> {
    platform::focused_window()
}

/// Asks the current niri session to focus a listed window.
#[cfg(target_os = "linux")]
pub fn focus_window(window: WindowId) -> Result<(), Error> {
    platform::focus_window(window.0)
}

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("live windows are unavailable on this platform or compositor")]
    UnsupportedPlatform,
    /// The compositor or OS cannot satisfy the requested capability.
    #[error("unsupported live-window feature: {0}")]
    UnsupportedFeature(&'static str),
    #[error("the window no longer exists")]
    WindowClosed,
    /// The OS refused or failed a call; the message carries its reason.
    #[error("{0}")]
    Platform(String),
}
