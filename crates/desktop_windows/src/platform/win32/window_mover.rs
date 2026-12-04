//! Moves and stacks windows for passthrough on a thread of its own, and
//! shapes the host.
//!
//! The calls are synchronous, made from this process: a synchronous call
//! waits for the window's thread, which is why it runs here, where a busy
//! application holds up only this thread, never the hooks or the caller.
//! Requests made meanwhile replace each other, so only the newest position
//! of each window, and the newest stack, is carried out.
//!
//! Stacking uses the topmost band, which any process may put a window in or
//! take it out of, whichever window has the foreground: there, no window
//! outside the band can come between the host and the window right below
//! it, whatever it does.

use std::collections::HashMap;
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread;
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{HWND, POINT, RECT};
use windows::Win32::Graphics::Gdi::{
    CombineRgn, CreateRectRgn, DeleteObject, SetWindowRgn, RGN_DIFF,
};
use windows::Win32::UI::WindowsAndMessaging::{
    BeginDeferWindowPos, DeferWindowPos, EndDeferWindowPos, GetWindowLongPtrW, SetWindowPos,
    GWL_EXSTYLE, HWND_NOTOPMOST, HWND_TOPMOST, SET_WINDOW_POS_FLAGS, SWP_NOACTIVATE, SWP_NOMOVE,
    SWP_NOSENDCHANGING, SWP_NOSIZE, SWP_NOZORDER, WS_EX_TOPMOST,
};

use super::{hwnd, RawWindowId};

/// A move or stack taking longer is logged.
const SLOW_ANSWER: Duration = Duration::from_millis(100);

/// Where the window kept right below the host sits.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Band {
    /// In the topmost band, right below the host: no other window can come
    /// between them. Activating a window raises it to the top of its band,
    /// above the host, so a window that is about to be activated goes in
    /// the other band first.
    Topmost,
    /// At the top of the windows outside the topmost band, the foreground
    /// window's place: it has the foreground, or is about to.
    TopOfOthers,
}

/// The host and the window kept right below it, in front of every other
/// window.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) struct Stack {
    pub(super) host: RawWindowId,
    pub(super) window: Option<RawWindowId>,
    pub(super) band: Band,
}

/// Where windows go once they are no longer kept in front.
#[derive(Clone, PartialEq, Eq, Debug)]
pub(super) struct SentBack {
    /// Front first.
    pub(super) windows: Vec<RawWindowId>,
    /// Right behind this window (the one the user went to), or, without
    /// one, at the top of the windows outside the topmost band.
    pub(super) behind: Option<RawWindowId>,
}

/// The host's shape. Chromium (Steam, Discord, Edge) stops drawing a window
/// it finds covered by an opaque rectangular window, which the host, drawn
/// in front of its guests, is. It ignores windows with any other shape, so
/// while the host shows guests it is cut to its rectangle less one corner
/// pixel.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum HostShape {
    /// Its full rectangle, with no region of its own.
    Rectangle,
    /// A window of this size, less its bottom right pixel.
    Notched { width: i32, height: i32 },
}

#[derive(Default)]
struct Requests {
    moves: HashMap<RawWindowId, POINT>,
    host_shape: Option<(RawWindowId, HostShape)>,
    stack: Option<Stack>,
    sent_back: Option<SentBack>,
    /// The stack last carried out, `None` once its windows were sent back.
    stacked: Option<Stack>,
    stopping: bool,
}

impl Requests {
    fn waiting(&self) -> bool {
        !self.moves.is_empty()
            || self.host_shape.is_some()
            || self.stack.is_some()
            || self.sent_back.is_some()
            || self.stopping
    }
}

pub(super) struct WindowMover {
    requests: Arc<(Mutex<Requests>, Condvar)>,
}

impl WindowMover {
    pub(super) fn start() -> std::io::Result<Self> {
        let requests = Arc::new((Mutex::new(Requests::default()), Condvar::new()));
        let worker_requests = Arc::clone(&requests);
        thread::Builder::new()
            .name("desktop_windows window mover".to_owned())
            .spawn(move || carry_out(&worker_requests))?;
        Ok(Self { requests })
    }

    /// Moves `window`'s top left corner to `origin`, keeping its place among
    /// the other windows.
    pub(super) fn move_to(&self, window: RawWindowId, origin: POINT) {
        lock(&self.requests.0).moves.insert(window, origin);
        self.requests.1.notify_one();
    }

    pub(super) fn shape_host(&self, host: RawWindowId, shape: HostShape) {
        lock(&self.requests.0).host_shape = Some((host, shape));
        self.requests.1.notify_one();
    }

    /// Puts the windows of `stack` in front of every other window, as asked
    /// whether or not they are already: the caller asks again and again to
    /// keep them there. A window that was kept below the host before, and
    /// is not now, leaves the topmost band.
    pub(super) fn keep_in_front(&self, stack: Stack) {
        let mut requests = lock(&self.requests.0);
        requests.sent_back = None;
        requests.stack = Some(stack);
        self.requests.1.notify_one();
    }

    pub(super) fn send_back(&self, sent_back: SentBack) {
        let mut requests = lock(&self.requests.0);
        requests.stack = None;
        requests.sent_back = Some(sent_back);
        self.requests.1.notify_one();
    }

    /// The stack in front of every other window as last carried out; `None`
    /// before the first, once its windows were sent back, and when it could
    /// not be carried out.
    pub(super) fn stacked(&self) -> Option<Stack> {
        lock(&self.requests.0).stacked
    }
}

impl Drop for WindowMover {
    /// Stops once the requests made so far are carried out. Not waited for:
    /// the thread may be waiting on a busy window, or on the host's own
    /// thread, which may be the one dropping this.
    fn drop(&mut self) {
        lock(&self.requests.0).stopping = true;
        self.requests.1.notify_one();
    }
}

fn lock(requests: &Mutex<Requests>) -> MutexGuard<'_, Requests> {
    // Holders replace whole entries, which a panic cannot leave half-done.
    requests
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn carry_out(requests: &(Mutex<Requests>, Condvar)) {
    let mut stacker = Stacker::default();
    loop {
        let (moves, host_shape, stack, sent_back, stopping) = {
            let mut waiting = lock(&requests.0);
            while !waiting.waiting() {
                waiting = requests
                    .1
                    .wait(waiting)
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
            }
            (
                std::mem::take(&mut waiting.moves),
                waiting.host_shape.take(),
                waiting.stack.take(),
                waiting.sent_back.take(),
                waiting.stopping,
            )
        };
        if let Some((host, shape)) = host_shape {
            apply_host_shape(host, shape);
        }
        if let Some(sent_back) = sent_back {
            stacker.send_back(&sent_back);
            lock(&requests.0).stacked = None;
        }
        if let Some(stack) = stack {
            let stacked = stacker.keep_in_front(stack);
            lock(&requests.0).stacked = stacked;
        }
        for (window, origin) in moves {
            move_window(window, origin);
        }
        if stopping {
            return;
        }
    }
}

/// The worker's own record of what it stacked.
#[derive(Default)]
struct Stacker {
    /// The window last kept right below the host.
    below_host: Option<RawWindowId>,
    /// Whether the last stack failed, so a failure kept up is told once.
    failing: bool,
}

impl Stacker {
    /// What of the stack was carried out: `None` when the host could not be
    /// put in front, without its window when the window could not be put
    /// below it.
    fn keep_in_front(&mut self, stack: Stack) -> Option<Stack> {
        if let Some(previous) = self
            .below_host
            .map(hwnd)
            .filter(|previous| stack.window.map(hwnd) != Some(*previous))
        {
            // No longer aimed at: it leaves the topmost band, where it would
            // cover the user's other windows once the host leaves it.
            if is_topmost(previous) {
                let _ = place_in_stack(previous, HWND_NOTOPMOST);
            }
        }
        self.below_host = stack.window;
        let host = hwnd(stack.host);
        let mut order = Vec::with_capacity(2);
        match (stack.window.map(hwnd), stack.band) {
            (None, _) => order.push((host, HWND_TOPMOST)),
            // Into the band first, then the host above it, in one step: the
            // window never shows above the host.
            (Some(window), Band::Topmost) if !is_topmost(window) => {
                order.extend([(window, HWND_TOPMOST), (host, HWND_TOPMOST)]);
            }
            // Right below the host, wherever the host is in the band: the
            // host stays below windows put above it since (an application's
            // own topmost popups).
            (Some(window), Band::Topmost) => {
                if !is_topmost(host) {
                    order.push((host, HWND_TOPMOST));
                }
                order.push((window, host));
            }
            (Some(window), Band::TopOfOthers) => {
                if !is_topmost(host) {
                    order.push((host, HWND_TOPMOST));
                }
                order.push((window, HWND_NOTOPMOST));
            }
        }
        let failures = stack_windows(&order);
        self.report(&failures, "keep the viewer's windows in front");
        let failed = |window: HWND| failures.iter().any(|(failed, _)| *failed == window);
        if failed(host) {
            None
        } else if stack.window.map(hwnd).is_some_and(failed) {
            Some(Stack {
                window: None,
                ..stack
            })
        } else {
            Some(stack)
        }
    }

    fn send_back(&mut self, sent_back: &SentBack) {
        // Kept below the host by a stack replaced by this before it was
        // carried out: it leaves the topmost band too.
        if let Some(previous) = self
            .below_host
            .take()
            .filter(|previous| !sent_back.windows.contains(previous))
            .map(hwnd)
        {
            if is_topmost(previous) {
                let _ = place_in_stack(previous, HWND_NOTOPMOST);
            }
        }
        let mut order = Vec::with_capacity(sent_back.windows.len());
        // Behind a window outside the topmost band, a window leaves the
        // band; each of them goes behind the one before.
        let mut behind = sent_back.behind.map(hwnd).unwrap_or(HWND_NOTOPMOST);
        for window in sent_back.windows.iter().map(|window| hwnd(*window)) {
            order.push((window, behind));
            behind = window;
        }
        let failures = stack_windows(&order);
        self.report(&failures, "send the viewer's windows back");
    }

    fn report(&mut self, failures: &[(HWND, windows::core::Error)], doing: &str) {
        match failures.first() {
            None => self.failing = false,
            Some((window, error)) => {
                if !self.failing {
                    log::warn!(
                        "could not {doing} (window {:x}): {error}",
                        window.0 as usize
                    );
                }
                self.failing = true;
            }
        }
    }
}

const STACKED: SET_WINDOW_POS_FLAGS =
    SET_WINDOW_POS_FLAGS(SWP_NOMOVE.0 | SWP_NOSIZE.0 | SWP_NOACTIVATE.0 | SWP_NOSENDCHANGING.0);

/// Puts each window right below the window or band paired with it, in
/// order, in one step where Windows can (the screen shows only the end
/// result), else one window at a time. Applications are not asked
/// (`SWP_NOSENDCHANGING`): they can neither refuse nor alter their place,
/// and an unchanged stack, asked for again and again, costs them nothing.
/// Returns the windows that could not be placed.
fn stack_windows(order: &[(HWND, HWND)]) -> Vec<(HWND, windows::core::Error)> {
    let started = Instant::now();
    let failures = stack_windows_now(order);
    report_slow_answer(started, || format!("stacking windows {order:?}"));
    failures
}

fn stack_windows_now(order: &[(HWND, HWND)]) -> Vec<(HWND, windows::core::Error)> {
    let together = unsafe { BeginDeferWindowPos(order.len() as i32) }.and_then(|mut positions| {
        for (window, insert_after) in order {
            positions = unsafe {
                DeferWindowPos(positions, *window, Some(*insert_after), 0, 0, 0, 0, STACKED)
            }?;
        }
        unsafe { EndDeferWindowPos(positions) }
    });
    if together.is_ok() {
        return Vec::new();
    }
    // One window gone, or out of reach (run as administrator), fails the
    // whole step: place the others still.
    order
        .iter()
        .filter_map(|(window, insert_after)| {
            place_in_stack(*window, *insert_after)
                .err()
                .map(|error| (*window, error))
        })
        .collect()
}

fn place_in_stack(window: HWND, insert_after: HWND) -> windows::core::Result<()> {
    unsafe { SetWindowPos(window, Some(insert_after), 0, 0, 0, 0, STACKED) }
}

pub(super) fn is_topmost(window: HWND) -> bool {
    let style = unsafe { GetWindowLongPtrW(window, GWL_EXSTYLE) } as u32;
    style & WS_EX_TOPMOST.0 != 0
}

fn move_window(window: RawWindowId, origin: POINT) {
    let started = Instant::now();
    let moved = unsafe {
        SetWindowPos(
            hwnd(window),
            None,
            origin.x,
            origin.y,
            0,
            0,
            SWP_NOSIZE | SWP_NOACTIVATE | SWP_NOZORDER,
        )
    };
    if let Err(error) = moved {
        log::debug!("could not move a window for passthrough: {error}");
    }
    report_slow_answer(started, || format!("moving window {:x}", window as usize));
}

/// An application slow to answer holds up every move and stack after its
/// own.
fn report_slow_answer(started: Instant, doing: impl FnOnce() -> String) {
    let took = started.elapsed();
    if took > SLOW_ANSWER {
        log::warn!("{} took {} ms", doing(), took.as_millis());
    }
}

fn apply_host_shape(host: RawWindowId, shape: HostShape) {
    let region = match shape {
        HostShape::Rectangle => None,
        HostShape::Notched { width, height } => unsafe {
            let whole = CreateRectRgn(0, 0, width, height);
            let corner = CreateRectRgn(width - 1, height - 1, width, height);
            let _ = CombineRgn(Some(whole), Some(whole), Some(corner), RGN_DIFF);
            let _ = DeleteObject(corner.into());
            Some(whole)
        },
    };
    // The window owns the region from here on, and frees it.
    if unsafe { SetWindowRgn(hwnd(host), region, true) } == 0 {
        if let Some(region) = region {
            let _ = unsafe { DeleteObject(region.into()) };
        }
        log::debug!("could not shape the host window: {shape:?}");
    }
}

/// The shape of `window` for a rectangle of `size`.
pub(super) fn notched(window: RECT) -> HostShape {
    HostShape::Notched {
        width: window.right - window.left,
        height: window.bottom - window.top,
    }
}
