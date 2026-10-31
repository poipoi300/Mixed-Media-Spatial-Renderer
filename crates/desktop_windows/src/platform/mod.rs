//! One backend per operating system. Each exposes the same items:
//! `RawWindowId`, `list_windows`, `CaptureSession` and `PassthroughSession`.

#[cfg(windows)]
mod win32;
#[cfg(windows)]
pub(crate) use win32::*;

#[cfg(not(windows))]
mod unsupported;
#[cfg(not(windows))]
pub(crate) use unsupported::*;
