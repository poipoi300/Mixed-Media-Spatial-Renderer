use std::time::{Duration, Instant};

/// How many of the frames the OS sends a capture keeps. Frames that are not
/// kept are dropped before they are copied off the GPU, which is where a
/// capture's cost lies.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum FramePacing {
    /// Every frame, at the rate the window updates.
    Native,
    /// At most one frame per `minimum_interval`, evenly spaced.
    Throttled { minimum_interval: Duration },
    /// None. Resuming refreshes the shown frame if the window changed while
    /// paused.
    Paused,
}

impl FramePacing {
    pub const fn frames_per_second(rate: u32) -> Self {
        Self::Throttled {
            minimum_interval: Duration::from_nanos(1_000_000_000 / rate as u64),
        }
    }
}

/// Decides which arriving frames a capture keeps under a [`FramePacing`].
#[derive(Debug)]
pub(crate) struct FramePacer {
    pacing: FramePacing,
    /// When the next throttled frame is due. Advancing it by whole intervals
    /// (rather than restarting from each kept frame's arrival) keeps the
    /// average rate on target when arrivals jitter around the due time.
    next_due: Option<Instant>,
    /// A frame arrived while paused, so what is shown may be stale.
    missed_while_paused: bool,
}

impl FramePacer {
    pub(crate) fn new(pacing: FramePacing) -> Self {
        Self {
            pacing,
            next_due: None,
            missed_while_paused: false,
        }
    }

    /// Switches pacing. Returns whether the window changed during a pause
    /// that this ends, in which case the caller needs a fresh frame: the OS
    /// only sends one when the window changes again.
    pub(crate) fn set(&mut self, pacing: FramePacing) -> bool {
        let leaving_pause = self.pacing == FramePacing::Paused && pacing != FramePacing::Paused;
        self.pacing = pacing;
        self.next_due = None;
        leaving_pause && std::mem::take(&mut self.missed_while_paused)
    }

    pub(crate) fn admit(&mut self, arrival: Instant) -> bool {
        match self.pacing {
            FramePacing::Native => true,
            FramePacing::Paused => {
                self.missed_while_paused = true;
                false
            }
            FramePacing::Throttled { minimum_interval } => {
                // Frames come on the window's own schedule, so one may land
                // just short of the due time; a quarter interval of slack
                // takes it rather than waiting a whole extra frame.
                let slack = minimum_interval / 4;
                let due = self.next_due.unwrap_or(arrival);
                if arrival + slack < due {
                    return false;
                }
                // Fell more than an interval behind (the window was idle):
                // restart the schedule from now instead of bursting to catch
                // up.
                self.next_due = Some(if arrival >= due + minimum_interval {
                    arrival + minimum_interval
                } else {
                    due + minimum_interval
                });
                true
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn kept_over_one_second(pacer: &mut FramePacer, source_rate: u32) -> usize {
        let start = Instant::now();
        let source_interval = Duration::from_secs(1) / source_rate;
        (0..source_rate)
            .filter(|frame| pacer.admit(start + source_interval * *frame))
            .count()
    }

    #[test]
    fn throttling_a_faster_source_keeps_the_target_rate() {
        for source_rate in [60, 75, 120, 144, 240] {
            let mut pacer = FramePacer::new(FramePacing::frames_per_second(30));
            let kept = kept_over_one_second(&mut pacer, source_rate);
            assert!(
                (29..=31).contains(&kept),
                "{source_rate} Hz source kept {kept} frames"
            );
        }
    }

    #[test]
    fn jitter_around_the_due_time_does_not_halve_the_rate() {
        // A 60 Hz source whose every other frame lands a little early must
        // still give 30 frames, not 20.
        let mut pacer = FramePacer::new(FramePacing::frames_per_second(30));
        let start = Instant::now();
        let frame = Duration::from_secs(1) / 60;
        let kept = (0..60u32)
            .filter(|index| {
                let early = if index % 2 == 0 {
                    Duration::from_millis(1)
                } else {
                    Duration::ZERO
                };
                pacer.admit(start + frame * *index + Duration::from_millis(2) - early)
            })
            .count();
        assert!((29..=31).contains(&kept), "kept {kept}");
    }

    #[test]
    fn a_slower_source_is_not_throttled() {
        let mut pacer = FramePacer::new(FramePacing::frames_per_second(30));
        assert_eq!(kept_over_one_second(&mut pacer, 20), 20);
    }

    #[test]
    fn resuming_asks_for_a_fresh_frame_only_if_one_was_missed() {
        let mut pacer = FramePacer::new(FramePacing::Paused);
        assert!(
            !pacer.set(FramePacing::Native),
            "nothing arrived while paused"
        );
        pacer.set(FramePacing::Paused);
        assert!(!pacer.admit(Instant::now()));
        assert!(pacer.set(FramePacing::Native));
        assert!(pacer.admit(Instant::now()));
    }
}
