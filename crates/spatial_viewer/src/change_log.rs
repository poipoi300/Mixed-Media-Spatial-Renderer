//! Which items changed, for a reader that keeps up with them frame by frame
//! and would otherwise look at all of them again.

/// The items last changed, in order. Each reader remembers how far it read
/// ([`Self::end`]).
#[derive(Default)]
pub(crate) struct ChangeLog {
    /// How many changes were dropped before the first one here.
    dropped: u64,
    changes: Vec<usize>,
}

impl ChangeLog {
    /// Changes kept for the readers. One that is further behind has as much to
    /// do as if everything had changed.
    const ROOM: usize = 8192;

    pub(crate) fn note(&mut self, id: usize) {
        if self.changes.len() == Self::ROOM {
            self.dropped = self.end();
            self.changes.clear();
        }
        self.changes.push(id);
    }

    pub(crate) fn end(&self) -> u64 {
        self.dropped + self.changes.len() as u64
    }

    /// What changed since `read`, the end at that time, oldest first; `None`
    /// when that is no longer known.
    pub(crate) fn since(&self, read: u64) -> Option<&[usize]> {
        let from = usize::try_from(read.checked_sub(self.dropped)?).ok()?;
        self.changes.get(from..)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_reader_gets_every_change_once_or_is_told_it_missed_some() {
        let mut log = ChangeLog::default();
        assert_eq!(log.since(0), Some(&[][..]));
        log.note(7);
        log.note(8);
        assert_eq!(log.since(0), Some(&[7, 8][..]));
        let read = log.end();
        assert_eq!(log.since(read), Some(&[][..]));
        log.note(7);
        assert_eq!(log.since(read), Some(&[7][..]));
        for id in 0..ChangeLog::ROOM {
            log.note(id);
        }
        assert_eq!(log.since(read), None);
        assert_eq!(log.since(log.end()), Some(&[][..]));
        // One kept by a log that has since been replaced.
        assert_eq!(ChangeLog::default().since(read), None);
    }
}
