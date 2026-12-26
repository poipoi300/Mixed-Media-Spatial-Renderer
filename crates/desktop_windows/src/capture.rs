use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::Instant;

use crate::pacing::FramePacer;
use crate::{platform, Error, FramePacing, WindowId};

#[derive(Clone, Debug)]
pub struct CaptureOptions {
    /// Draw the system pointer into frames when it is over the window. Off by
    /// default: the caller's own window shows the pointer, and with
    /// passthrough the real pointer is over the window anyway.
    pub include_pointer: bool,
    pub indicator: CaptureIndicator,
    /// The pacing the capture starts with; [`WindowCapture::set_pacing`]
    /// changes it while running.
    pub pacing: FramePacing,
}

impl Default for CaptureOptions {
    fn default() -> Self {
        Self {
            include_pointer: false,
            indicator: CaptureIndicator::SystemDefault,
            pacing: FramePacing::Native,
        }
    }
}

/// Whether the OS marks the captured window as being recorded (the yellow
/// border on Windows).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum CaptureIndicator {
    SystemDefault,
    /// Fails with [`Error::UnsupportedFeature`] where the OS cannot hide it.
    Hidden,
}

/// One frame of a captured window.
#[derive(Clone, Debug)]
pub struct CapturedFrame {
    pub width: u32,
    pub height: u32,
    /// RGBA8 in sRGB, top row first, rows tightly packed (`width * 4` bytes).
    /// Alpha is whatever the compositor reports; opaque windows give 255.
    pub pixels: Vec<u8>,
    /// Counts frames delivered by this capture, from 0. A gap means frames
    /// were replaced before they were taken.
    pub sequence: u64,
    /// The last final request of [`WindowCapture::request_resize`] that the
    /// client had taken up when it drew this, 0 before the first. It may have
    /// drawn another size. `None` where the system does not tell.
    pub answers: Option<u64>,
}

/// Inclusive bounds in visible frame pixels. Equal endpoints lock one axis.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ResizeLimits {
    pub min: [u32; 2],
    pub max: [u32; 2],
}

impl Default for ResizeLimits {
    fn default() -> Self {
        Self {
            min: [1; 2],
            max: [8192; 2],
        }
    }
}

impl ResizeLimits {
    pub fn clamp(self, size: [u32; 2]) -> [u32; 2] {
        std::array::from_fn(|i| size[i].clamp(self.min[i], self.max[i]))
    }
}

/// A running capture of one window. Frames arrive on a thread owned by the
/// capture; [`WindowCapture::take_frame`] hands over the newest one, so a
/// slow consumer skips frames instead of queueing them. Dropping the capture
/// stops it.
pub struct WindowCapture {
    mailbox: Arc<FrameMailbox>,
    session: platform::CaptureSession,
}

#[cfg(all(feature = "test-support", target_os = "linux"))]
impl WindowCapture {
    /// A resize-capable capture whose frames are delivered by the test.
    pub fn for_tests() -> Self {
        Self {
            mailbox: Arc::new(FrameMailbox::new(FramePacing::Native)),
            session: platform::CaptureSession::for_tests(),
        }
    }

    pub fn close_for_tests(&self) {
        self.mailbox.end(CaptureEnd::WindowClosed);
    }

    /// The window can no longer be resized, as one the system starts to tile.
    pub fn fix_size_for_tests(&self) {
        self.session.fix_size_for_tests();
    }

    pub fn deliver_for_tests(&self, width: u32, height: u32, answers: Option<u64>) {
        self.mailbox.deliver_answer(
            width,
            height,
            vec![0; width as usize * height as usize * 4],
            answers,
        );
    }
}

impl WindowCapture {
    pub fn start(window: WindowId, options: &CaptureOptions) -> Result<Self, Error> {
        let mailbox = Arc::new(FrameMailbox::new(options.pacing));
        let session = platform::CaptureSession::start(window.0, options, Arc::clone(&mailbox))?;
        Ok(Self { mailbox, session })
    }

    /// Current client constraints, absent for fixed-size or view-only windows.
    pub fn resize_limits(&self) -> Option<ResizeLimits> {
        self.session
            .resize_limits()
            .filter(|limits| limits.min != limits.max)
    }

    /// Ask the application to relayout. The final request of a resize has a
    /// number, higher than any before it, which [`CapturedFrame::answers`]
    /// gives back; one while the edge is still held has none. Returns the
    /// clamped request. Only a delivered frame establishes the size the
    /// application actually drew.
    pub fn request_resize(
        &self,
        size: [u32; 2],
        final_request: Option<u64>,
    ) -> Result<[u32; 2], Error> {
        // A client can become fixed during a drag. It must still get the
        // final configure that takes it out of the resizing state.
        let limits = self
            .session
            .resize_limits()
            .filter(|limits| final_request.is_some() || limits.min != limits.max)
            .ok_or(Error::UnsupportedFeature("resizing this window"))?;
        let requested = limits.clamp(size);
        self.session.request_resize(requested, final_request)?;
        Ok(requested)
    }

    /// Changes how many frames are kept, e.g. full rate while the user works
    /// in the window, less while it is merely visible, none while it is not.
    pub fn set_pacing(&self, pacing: FramePacing) {
        if self.mailbox.lock().pacer.set(pacing) {
            self.session.request_fresh_frame();
        }
    }

    /// Wake a sleeping consumer when the mailbox goes from empty to ready,
    /// or capture ends. Install once, before the first call to `take_frame`.
    pub fn on_frame(&self, wake: impl Fn() + Send + Sync + 'static) {
        let _ = self.mailbox.wake.set(Box::new(wake));
    }

    /// The newest frame delivered since the last call, if any.
    pub fn take_frame(&self) -> Option<CapturedFrame> {
        self.mailbox.lock().latest.take()
    }

    /// Whether niri reported this window focused at the last IPC update.
    #[cfg(target_os = "linux")]
    pub fn is_focused(&self) -> bool {
        self.session.is_focused()
    }

    /// Why the capture ended, once it has: the window closed, or the OS
    /// stopped delivering frames. `None` while it is still running.
    pub fn ended(&self) -> Option<CaptureEnd> {
        self.mailbox.lock().end.clone()
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CaptureEnd {
    WindowClosed,
    Failed(String),
}

/// Hand-off point between a platform capture thread and the consumer.
pub(crate) struct FrameMailbox {
    state: Mutex<MailboxState>,
    wake: OnceLock<Box<dyn Fn() + Send + Sync>>,
}

struct MailboxState {
    latest: Option<CapturedFrame>,
    next_sequence: u64,
    end: Option<CaptureEnd>,
    pacer: FramePacer,
}

impl FrameMailbox {
    pub(crate) fn new(pacing: FramePacing) -> Self {
        Self {
            wake: OnceLock::new(),
            state: Mutex::new(MailboxState {
                latest: None,
                next_sequence: 0,
                end: None,
                pacer: FramePacer::new(pacing),
            }),
        }
    }

    /// Whether a frame arriving now should be copied and delivered. Asked
    /// before the copy, so a skipped frame costs nothing.
    pub(crate) fn admit_frame(&self) -> bool {
        self.lock().pacer.admit(Instant::now())
    }

    /// Whether a throttled damage-driven capture should refresh to pick up a
    /// skipped trailing frame once the stream goes quiet past its due interval.
    #[cfg(target_os = "linux")]
    pub(crate) fn take_throttled_refresh_due(&self) -> bool {
        self.lock().pacer.throttled_refresh_due(Instant::now())
    }

    fn lock(&self) -> MutexGuard<'_, MailboxState> {
        // A panic while holding this lock can only interrupt a field
        // assignment, which leaves the state valid.
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    pub(crate) fn deliver(&self, width: u32, height: u32, pixels: Vec<u8>) {
        self.deliver_answer(width, height, pixels, None);
    }

    pub(crate) fn deliver_answer(
        &self,
        width: u32,
        height: u32,
        pixels: Vec<u8>,
        answers: Option<u64>,
    ) {
        let mut state = self.lock();
        let sequence = state.next_sequence;
        state.next_sequence += 1;
        let empty = state.latest.is_none();
        state.latest = Some(CapturedFrame {
            width,
            height,
            pixels,
            sequence,
            answers,
        });
        drop(state);
        if empty {
            self.notify();
        }
    }

    fn notify(&self) {
        if let Some(wake) = self.wake.get() {
            wake();
        }
    }

    pub(crate) fn end(&self, end: CaptureEnd) {
        self.lock().end.get_or_insert(end);
        self.notify();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wake_once_per_unread_batch_and_on_close() {
        let mailbox = FrameMailbox::new(FramePacing::Native);
        let (send, recv) = std::sync::mpsc::channel();
        assert!(mailbox
            .wake
            .set(Box::new(move || send.send(()).unwrap()))
            .is_ok());
        mailbox.deliver(1, 1, vec![0; 4]);
        mailbox.deliver(1, 1, vec![0; 4]);
        assert_eq!(recv.try_iter().count(), 1);
        mailbox.lock().latest.take();
        mailbox.deliver(1, 1, vec![0; 4]);
        mailbox.end(CaptureEnd::WindowClosed);
        assert_eq!(recv.try_iter().count(), 2);
    }

    #[test]
    fn take_returns_only_the_newest_frame_once() {
        let mailbox = FrameMailbox::new(FramePacing::Native);
        mailbox.deliver(1, 1, vec![0; 4]);
        mailbox.deliver(2, 1, vec![0; 8]);
        let frame = mailbox.lock().latest.take().expect("a frame was delivered");
        assert_eq!((frame.width, frame.sequence), (2, 1));
        assert!(mailbox.lock().latest.take().is_none());
    }

    #[test]
    fn the_first_end_reason_is_kept() {
        let mailbox = FrameMailbox::new(FramePacing::Native);
        mailbox.end(CaptureEnd::WindowClosed);
        mailbox.end(CaptureEnd::Failed("later".into()));
        assert_eq!(mailbox.lock().end, Some(CaptureEnd::WindowClosed));
    }
}
