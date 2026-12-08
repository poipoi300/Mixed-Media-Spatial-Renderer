//! One backend per operating system. Each exposes the same items:
//! `RawWindowId`, `list_windows`, `CaptureSession` and `PassthroughSession`.

#[cfg(windows)]
mod win32;
#[cfg(windows)]
pub(crate) use win32::*;

#[cfg(target_os = "linux")]
mod wayland;
#[cfg(target_os = "linux")]
pub(crate) use wayland::*;

#[cfg(not(windows))]
mod unsupported;
#[cfg(target_os = "linux")]
pub(crate) use unsupported::PassthroughSession;
#[cfg(not(any(windows, target_os = "linux")))]
pub(crate) use unsupported::*;
