//! Live capture of, and input into, other applications' top-level windows.
//!
//! One API over each operating system's own facilities:
//!
//! | Platform | Capture | Input |
//! |---|---|---|
//! | Windows 10 1903+ | Windows.Graphics.Capture | passthrough: low-level hooks, the window lined up under the pointer |
//! | macOS | not yet implemented | not yet implemented |
//! | Linux (X11, Wayland) | not yet implemented | not yet implemented |
//!
//! Unimplemented platforms compile and return [`Error::UnsupportedPlatform`]
//! from every entry point, so callers can be written once.
//!
//! Input is the user's own: while the pointer is over a captured window the
//! caller shows, [`Passthrough`] lets it through to the real window, kept
//! lined up behind the caller's. The caller describes how it draws the frame
//! ([`FrameProjection`]), so it may show it on any surface, at any scale.

// The shared plumbing backends feed (frame mailbox, delivery failures) has no
// producer until a platform has a backend.
#![cfg_attr(not(windows), allow(dead_code))]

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
        Self(value as platform::RawWindowId)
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
    pub process_id: u32,
    /// Size of the window's frames, in physical pixels, as listed; the
    /// window may be resized at any time.
    pub width: u32,
    pub height: u32,
}

/// Every visible top-level window that can be captured, in front-to-back
/// order. Windows of the calling process are included; callers that show
/// captures inside one of their own windows should filter on
/// [`WindowInfo::process_id`] to avoid capturing themselves.
pub fn list_windows() -> Result<Vec<WindowInfo>, Error> {
    platform::list_windows()
}

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("window capture and input are not implemented on this platform yet")]
    UnsupportedPlatform,
    /// The platform supports capture, but not this request on this OS
    /// version (e.g. hiding the capture border before Windows 11).
    #[error("not supported on this OS version: {0}")]
    UnsupportedFeature(&'static str),
    #[error("the window no longer exists")]
    WindowClosed,
    /// The OS refused or failed a call; the message carries its reason.
    #[error("{0}")]
    Platform(String),
}
