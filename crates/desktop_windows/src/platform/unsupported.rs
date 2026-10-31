//! Stand-in for platforms without a backend yet: every entry point reports
//! [`Error::UnsupportedPlatform`], so callers compile and degrade everywhere.

use std::sync::Arc;

use crate::capture::FrameMailbox;
use crate::{CaptureOptions, Error, WindowInfo};

pub(crate) type RawWindowId = u64;

pub(crate) fn list_windows() -> Result<Vec<WindowInfo>, Error> {
    Err(Error::UnsupportedPlatform)
}

pub(crate) struct CaptureSession;

impl CaptureSession {
    pub(crate) fn start(
        _window: RawWindowId,
        _options: &CaptureOptions,
        _mailbox: Arc<FrameMailbox>,
    ) -> Result<Self, Error> {
        Err(Error::UnsupportedPlatform)
    }

    pub(crate) fn request_fresh_frame(&self) {}
}

pub(crate) struct PassthroughSession;

impl PassthroughSession {
    pub(crate) fn start(_host: raw_window_handle::RawWindowHandle) -> Result<Self, Error> {
        Err(Error::UnsupportedPlatform)
    }

    pub(crate) fn set_guest_windows(&self, _guests: std::collections::HashSet<RawWindowId>) {}

    pub(crate) fn set_reserved_buttons(&self, _buttons: Vec<crate::PointerButton>) {}

    pub(crate) fn set_host_holds_input(&self, _holds: bool) {}

    pub(crate) fn aim(&self, _aim: Option<crate::PassthroughAim>) {}

    pub(crate) fn pointer_on_host(&self) -> Option<[f64; 2]> {
        None
    }

    pub(crate) fn window_holds_pointer(&self) -> bool {
        false
    }

    pub(crate) fn holding_back(&self) -> bool {
        false
    }

    pub(crate) fn in_front(&self) -> bool {
        false
    }

    pub(crate) fn foreground(&self) -> crate::Foreground {
        crate::Foreground::None
    }

    pub(crate) fn set_release_keys(&self, _keys: Vec<crate::ScanCode>) {}

    pub(crate) fn take_events(&self) -> Vec<crate::PassthroughEvent> {
        Vec::new()
    }

    pub(crate) fn take_foreground(&self) {}

    pub(crate) fn click(&self, _button: crate::PointerButton) {}
}
