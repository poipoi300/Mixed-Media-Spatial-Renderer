use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use super::embedded::{self, EmbeddedCapture};
use super::image_copy;
use super::niri::Niri;
use super::pipewire::VideoStream;
use super::screen_cast::ScreenCast;
use super::{platform_error, RawWindowId};
use crate::capture::{CaptureEnd, FrameMailbox};
use crate::{CaptureIndicator, CaptureOptions, Error};

pub(super) const FRAME_TIMEOUT: Duration = Duration::from_secs(3);
const WINDOW_CHECK_INTERVAL: Duration = Duration::from_millis(500);

#[derive(Default)]
pub(super) struct CaptureState {
    pub(super) stop: AtomicBool,
    pub(super) refresh: AtomicBool,
    focused: AtomicBool,
    resizable: AtomicBool,
    pending_size: Mutex<Option<[u32; 2]>>,
}

impl CaptureState {
    fn update_focus(&self, niri: &Niri, id: u64) -> Result<(), Error> {
        let window = niri
            .all_windows()?
            .into_iter()
            .find(|w| w.id == id)
            .ok_or(Error::WindowClosed)?;
        self.observe_window(&window);
        Ok(())
    }

    fn observe_window(&self, window: &super::niri::Window) {
        self.focused.store(window.is_focused, Ordering::Release);
        self.resizable.store(
            window.is_floating && window.workspace_id.is_some() && window.layout.is_some(),
            Ordering::Release,
        );
    }

    fn resize_failed(&self) {
        // The next successful poll re-evaluates the window's capabilities.
        self.resizable.store(false, Ordering::Release);
    }
}

pub(crate) struct CaptureSession(CaptureBackend);

enum CaptureBackend {
    Worker {
        state: Arc<CaptureState>,
        worker: Option<JoinHandle<()>>,
    },
    Embedded(EmbeddedCapture),
}

enum CaptureSource {
    Niri(Niri, u64),
    Foreign(super::ForeignWindow),
}

impl CaptureSession {
    #[cfg(feature = "test-support")]
    pub(crate) fn for_tests() -> Self {
        Self(CaptureBackend::Worker {
            state: Arc::new(CaptureState {
                resizable: AtomicBool::new(true),
                ..Default::default()
            }),
            worker: None,
        })
    }

    #[cfg(feature = "test-support")]
    pub(crate) fn fix_size_for_tests(&self) {
        if let CaptureBackend::Worker { state, .. } = &self.0 {
            state.resize_failed();
        }
    }

    pub(crate) fn start(
        window: RawWindowId,
        options: &CaptureOptions,
        mailbox: Arc<FrameMailbox>,
    ) -> Result<Self, Error> {
        if let RawWindowId::Embedded(id) = window {
            return embedded::attach_capture(id, mailbox)
                .map(CaptureBackend::Embedded)
                .map(Self);
        }
        let source = match window {
            RawWindowId::ForeignToplevel(target) => CaptureSource::Foreign(target),
            _ => {
                let (niri, id) = Niri::for_window(window)?;
                CaptureSource::Niri(niri, id)
            }
        };
        if options.indicator == CaptureIndicator::Hidden {
            return Err(Error::UnsupportedFeature(match source {
                CaptureSource::Niri(..) => "hiding niri's capture indication",
                CaptureSource::Foreign(_) => "hiding Wayland capture indication",
            }));
        }
        let (ready, startup) = mpsc::sync_channel(1);
        let state = Arc::new(CaptureState::default());
        let worker_state = Arc::clone(&state);
        let include_pointer = options.include_pointer;
        let worker = thread::Builder::new()
            .name("live window capture".into())
            .spawn(move || {
                let mut ready = Some(ready);
                let result = match source {
                    CaptureSource::Foreign(target) => image_copy::run(
                        target,
                        include_pointer,
                        &mailbox,
                        &worker_state,
                        &mut ready,
                    ),
                    CaptureSource::Niri(niri, id) => capture(
                        &niri,
                        id,
                        include_pointer,
                        &mailbox,
                        &worker_state,
                        &mut ready,
                    ),
                };
                if let Some(ready) = ready {
                    let _ = ready.send(result);
                } else if let Err(error) = result {
                    log::debug!("Wayland window capture ended: {error}");
                    mailbox.end(match error {
                        Error::WindowClosed => CaptureEnd::WindowClosed,
                        error => CaptureEnd::Failed(error.to_string()),
                    });
                }
            })
            .map_err(|error| platform_error("starting the Wayland capture thread", error))?;
        let session = Self(CaptureBackend::Worker {
            state,
            worker: Some(worker),
        });
        startup.recv().map_err(|error| {
            platform_error("Wayland capture thread exited during startup", error)
        })??;
        Ok(session)
    }

    pub(crate) fn request_fresh_frame(&self) {
        match &self.0 {
            CaptureBackend::Worker { state, .. } => state.refresh.store(true, Ordering::Release),
            CaptureBackend::Embedded(capture) => capture.request_fresh_frame(),
        }
    }

    pub(crate) fn resize_limits(&self) -> Option<crate::ResizeLimits> {
        match &self.0 {
            CaptureBackend::Embedded(capture) => capture.resize_limits(),
            CaptureBackend::Worker { state, .. } => state
                .resizable
                .load(Ordering::Acquire)
                .then(crate::ResizeLimits::default),
        }
    }

    pub(crate) fn request_resize(
        &self,
        size: [u32; 2],
        final_request: Option<u64>,
    ) -> Result<(), Error> {
        match &self.0 {
            CaptureBackend::Embedded(capture) => capture.request_resize(size, final_request),
            CaptureBackend::Worker { state, .. } => {
                *state.pending_size.lock().unwrap_or_else(|p| p.into_inner()) = Some(size);
                Ok(())
            }
        }
    }

    pub(crate) fn is_focused(&self) -> bool {
        match &self.0 {
            CaptureBackend::Worker { state, .. } => state.focused.load(Ordering::Acquire),
            CaptureBackend::Embedded(capture) => capture.is_focused(),
        }
    }
}

impl Drop for CaptureSession {
    fn drop(&mut self) {
        if let CaptureBackend::Worker { state, worker } = &mut self.0 {
            state.stop.store(true, Ordering::Release);
            if let Some(worker) = worker.take() {
                let _ = worker.join();
            }
        }
    }
}

fn capture(
    niri: &Niri,
    id: u64,
    include_pointer: bool,
    mailbox: &Arc<FrameMailbox>,
    state: &CaptureState,
    ready: &mut Option<mpsc::SyncSender<Result<(), Error>>>,
) -> Result<(), Error> {
    while !state.stop.load(Ordering::Acquire) {
        if ready.is_some() {
            state.update_focus(niri, id)?;
        } else {
            poll_focus(niri, id, state)?;
        }
        let (_cast, node) = ScreenCast::open(niri.pid, id, include_pointer)
            .map_err(|error| stream_error(niri, id, error))?;
        let stream = VideoStream::connect(node, Arc::clone(mailbox))?;
        let result = receive(niri, id, &stream, mailbox, state, ready);
        if let Err(error) = result {
            return Err(stream_error(niri, id, error));
        }
        // niri sends video only on damage. Starting a new cast guarantees
        // an initial frame after we skipped a changed frame.
    }
    Ok(())
}

fn poll_focus(niri: &Niri, id: u64, state: &CaptureState) -> Result<(), Error> {
    match state.update_focus(niri, id) {
        Ok(()) => Ok(()),
        Err(Error::WindowClosed) => Err(Error::WindowClosed),
        Err(error) => {
            log::debug!("niri focus poll failed for window {id}; keeping capture alive: {error}");
            Ok(())
        }
    }
}

fn receive(
    niri: &Niri,
    id: u64,
    stream: &VideoStream,
    mailbox: &FrameMailbox,
    state: &CaptureState,
    ready: &mut Option<mpsc::SyncSender<Result<(), Error>>>,
) -> Result<(), Error> {
    let mut next_window_check = Instant::now() + WINDOW_CHECK_INTERVAL;
    let deadline = Instant::now() + FRAME_TIMEOUT;
    let mut received_video = false;
    while !state.stop.load(Ordering::Acquire) && !state.refresh.swap(false, Ordering::AcqRel) {
        // Keep IPC off the viewer thread. Only the most recent size matters.
        let requested = state
            .pending_size
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .take();
        if let Some(size) = requested {
            if let Err(error) = niri.resize(id, size) {
                log::warn!("niri resize failed for window {id}: {error}");
                state.resize_failed();
            }
        }
        received_video |= stream.iterate()?;
        if received_video {
            if let Some(ready) = ready.take() {
                let _ = ready.send(Ok(()));
            }
            if mailbox.take_throttled_refresh_due() {
                break;
            }
        } else if Instant::now() >= deadline {
            return Err(Error::Platform(
                "timed out waiting for a PipeWire video frame".into(),
            ));
        }
        if Instant::now() >= next_window_check {
            poll_focus(niri, id, state)?;
            next_window_check = Instant::now() + WINDOW_CHECK_INTERVAL;
        }
    }
    Ok(())
}

fn stream_error(niri: &Niri, id: u64, error: Error) -> Error {
    if matches!(niri.contains(id), Ok(false)) {
        Error::WindowClosed
    } else {
        error
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn portable_toplevel_ids_cannot_be_used_as_niri_ids() {
        assert!(matches!(
            Niri::for_window(RawWindowId::ForeignToplevel(super::super::ForeignWindow {
                compositor: 11,
                identifier: [0; 32],
            })),
            Err(Error::UnsupportedFeature(_))
        ));
    }
}

#[cfg(test)]
mod resize_tests {
    use super::*;

    #[test]
    fn a_fresh_niri_poll_recovers_from_a_failed_resize() {
        let state = CaptureState::default();
        let window = serde_json::from_value(serde_json::json!({
            "id": 5, "is_focused": false, "is_floating": true, "workspace_id": 1,
            "layout": { "window_size": [640, 480] }
        }))
        .unwrap();
        state.observe_window(&window);
        assert!(state.resizable.load(Ordering::Acquire));
        state.resize_failed();
        assert!(!state.resizable.load(Ordering::Acquire));
        state.observe_window(&window);
        assert!(state.resizable.load(Ordering::Acquire));
    }
}
