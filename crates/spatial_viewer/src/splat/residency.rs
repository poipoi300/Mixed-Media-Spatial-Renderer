//! Where resident gaussians live on the GPU, and how their space is reclaimed.
//!
//! Every image that is resident owns one contiguous span of a single large
//! storage buffer. A span is the unit of both upload and eviction: an image
//! arrives as one `write_buffer` into its span, and leaves by returning that
//! span to the free list.
//!
//! One buffer rather than one buffer per image, because the splat pass
//! dispatches over *all* resident gaussians at once. Per-image buffers would
//! need either a bind group per image (thousands of rebinds per frame) or a
//! bindless array the backend may not support; a single buffer makes the pass
//! a flat dispatch over an index range.
//!
//! The allocator is first-fit with coalescing. Catalog images differ ~100x in
//! gaussian count, so spans are wildly heterogeneous and a fixed-size slot
//! pool would either waste most of the buffer or refuse large images. Free
//! neighbours are merged on release, which is what keeps a long browsing
//! session from fragmenting the buffer into unusable slivers.
//!
//! **Spans are allocated in pairs of slots.** A record is 18 bytes, so a span
//! starting at slot `n` sits at byte offset `18n`, which is a multiple of 4
//! only when `n` is even -- and `Queue::write_buffer` rejects any offset that
//! is not. Rounding starts and lengths up to even here makes a misaligned
//! upload unrepresentable, rather than a rule every call site has to remember.
//! The cost is at most one wasted slot (18 bytes) per image.

/// A reserved, contiguous run of gaussian slots.
///
/// Carries its own length so a release cannot disagree with the reservation
/// that produced it — the caller never has to remember how big its span was.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SplatSpan {
    /// Index of the first gaussian slot, not a byte offset. Byte offsets are
    /// derived at the single point where the buffer is written, so a unit
    /// mix-up cannot silently corrupt a neighbouring image.
    pub start: u32,
    pub len: u32,
}

/// Slots per allocation unit.
///
/// Two, because `2 * BYTES_PER_GAUSSIAN` (36) is the smallest multiple of the
/// 18-byte record that is also a multiple of `COPY_BUFFER_ALIGNMENT` (4).
pub const SLOT_ALIGNMENT: u32 = 2;

impl SplatSpan {
    pub fn end(&self) -> u32 {
        self.start + self.len
    }

    /// Byte offset of this span in the gaussian buffer.
    ///
    /// Always a multiple of 4 for a span from [`SpanAllocator`], which is what
    /// `Queue::write_buffer` requires.
    #[allow(dead_code, reason = "the conversion is pinned by its unit test")]
    pub fn byte_offset(&self, bytes_per_gaussian: u32) -> u64 {
        u64::from(self.start) * u64::from(bytes_per_gaussian)
    }
}

/// First-fit free-list allocator over a fixed number of gaussian slots.
///
/// Tracks only ranges, never contents: it does not know what a gaussian is,
/// which keeps the allocation policy testable without a GPU.
#[derive(Clone)]
pub struct SpanAllocator {
    capacity: u32,
    /// Free ranges, kept sorted by `start` and never adjacent to each other.
    /// Both invariants are what make coalescing a local check of the two
    /// neighbours rather than a scan.
    free: Vec<SplatSpan>,
    allocated_slots: u32,
}

impl SpanAllocator {
    pub fn new(capacity: u32) -> Self {
        Self {
            capacity,
            free: if capacity > 0 {
                vec![SplatSpan {
                    start: 0,
                    len: capacity,
                }]
            } else {
                Vec::new()
            },
            allocated_slots: 0,
        }
    }

    pub fn capacity(&self) -> u32 {
        self.capacity
    }

    /// Maximum single-image record count that can ever be allocated from this
    /// buffer once [`SLOT_ALIGNMENT`] padding is applied.
    pub fn usable_capacity(&self) -> u32 {
        self.capacity - self.capacity % SLOT_ALIGNMENT
    }

    /// Number of contiguous slots required to reserve `len` records, rounded up
    /// to [`SLOT_ALIGNMENT`], or `None` for zero or overflowing counts.
    pub fn required_slots(len: u32) -> Option<u32> {
        (len > 0)
            .then(|| len.checked_next_multiple_of(SLOT_ALIGNMENT))
            .flatten()
    }

    /// Whether a single allocation of `len` records would succeed right now,
    /// using the exact [`SLOT_ALIGNMENT`] rounding [`Self::allocate`] applies.
    pub fn can_allocate(&self, len: u32) -> bool {
        let Some(padded) = Self::required_slots(len) else {
            return false;
        };
        self.largest_free_run() >= padded
    }

    pub fn allocated_slots(&self) -> u32 {
        self.allocated_slots
    }

    #[allow(dead_code, reason = "fragmentation reporting, pinned by unit tests")]
    pub fn free_slots(&self) -> u32 {
        self.capacity - self.allocated_slots
    }

    /// Largest span that could be reserved right now.
    ///
    /// Distinct from [`free_slots`](Self::free_slots): fragmentation can leave
    /// plenty free in total but nothing large enough for one image. Reporting
    /// both is what lets a caller tell "budget full" apart from "fragmented",
    /// which want different responses.
    pub fn largest_free_run(&self) -> u32 {
        self.free.iter().map(|span| span.len).max().unwrap_or(0)
    }

    /// Reserves at least `len` contiguous slots, or `None` if no single run
    /// fits.
    ///
    /// The returned span is rounded up to [`SLOT_ALIGNMENT`], so its byte
    /// offset is always a legal `write_buffer` offset. The caller uploads its
    /// own `len` records into it and leaves any padding slot untouched -- it
    /// is never referenced, because instances carry their real gaussian count.
    pub fn allocate(&mut self, len: u32) -> Option<SplatSpan> {
        let padded = Self::required_slots(len)?;
        let index = self.free.iter().position(|span| span.len >= padded)?;
        let hole = self.free[index];
        debug_assert_eq!(
            hole.start % SLOT_ALIGNMENT,
            0,
            "free ranges must stay aligned or spans cut from them will not be"
        );
        let reserved = SplatSpan {
            start: hole.start,
            len: padded,
        };
        if hole.len == padded {
            self.free.remove(index);
        } else {
            self.free[index] = SplatSpan {
                start: hole.start + padded,
                len: hole.len - padded,
            };
        }
        self.allocated_slots += padded;
        Some(reserved)
    }

    /// Returns a span to the free list, merging it with adjacent free ranges.
    ///
    /// Panics on a span that is out of bounds or overlaps something already
    /// free: both mean the caller double-released or fabricated a span, and
    /// continuing would hand the same slots to two images, which shows up
    /// later as one image wearing another's pixels.
    pub fn release(&mut self, span: SplatSpan) {
        if span.len == 0 {
            return;
        }
        assert!(
            span.end() <= self.capacity,
            "released span {span:?} runs past capacity {}",
            self.capacity
        );

        let index = self
            .free
            .partition_point(|existing| existing.start < span.start);
        if let Some(previous) = index.checked_sub(1).and_then(|i| self.free.get(i)) {
            assert!(
                previous.end() <= span.start,
                "released span {span:?} overlaps free range {previous:?}"
            );
        }
        if let Some(next) = self.free.get(index) {
            assert!(
                span.end() <= next.start,
                "released span {span:?} overlaps free range {next:?}"
            );
        }

        self.free.insert(index, span);
        self.allocated_slots -= span.len;
        self.coalesce_around(index);
    }

    /// Merges the newly inserted range at `index` with either neighbour it
    /// now touches. Runs after every insert, so at most two merges are ever
    /// needed to restore the "no two free ranges are adjacent" invariant.
    fn coalesce_around(&mut self, index: usize) {
        if index + 1 < self.free.len() && self.free[index].end() == self.free[index + 1].start {
            self.free[index].len += self.free[index + 1].len;
            self.free.remove(index + 1);
        }
        if index > 0 && self.free[index - 1].end() == self.free[index].start {
            self.free[index - 1].len += self.free[index].len;
            self.free.remove(index);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn allocates_from_the_front_and_tracks_usage() {
        // Even lengths, so alignment padding does not change the arithmetic.
        let mut allocator = SpanAllocator::new(100);
        let first = allocator.allocate(30).expect("space for 30");
        let second = allocator.allocate(20).expect("space for 20");

        assert_eq!(first, SplatSpan { start: 0, len: 30 });
        assert_eq!(second, SplatSpan { start: 30, len: 20 });
        assert_eq!(allocator.allocated_slots(), 50);
        assert_eq!(allocator.free_slots(), 50);
    }

    #[test]
    fn refuses_a_request_larger_than_capacity() {
        let mut allocator = SpanAllocator::new(10);
        assert_eq!(allocator.allocate(11), None);
        // The failed request must not have consumed anything.
        assert_eq!(
            allocator.allocate(10),
            Some(SplatSpan { start: 0, len: 10 })
        );
    }

    #[test]
    fn released_neighbours_merge_into_one_run() {
        // Without coalescing, browsing a catalog would fragment the buffer
        // into slivers and large images would stop fitting even with most of
        // the buffer free -- so the merge is the property under test, not the
        // free count.
        let mut allocator = SpanAllocator::new(90);
        let a = allocator.allocate(30).expect("a");
        let b = allocator.allocate(30).expect("b");
        let c = allocator.allocate(30).expect("c");

        allocator.release(a);
        allocator.release(c);
        assert_eq!(allocator.largest_free_run(), 30);

        // Releasing the middle span joins all three into one run.
        allocator.release(b);
        assert_eq!(allocator.free_slots(), 90);
        assert_eq!(allocator.largest_free_run(), 90);
        assert_eq!(
            allocator.allocate(90),
            Some(SplatSpan { start: 0, len: 90 })
        );
    }

    #[test]
    fn fragmentation_is_visible_separately_from_free_space() {
        let mut allocator = SpanAllocator::new(100);
        let a = allocator.allocate(40).expect("a");
        let _keep = allocator.allocate(20).expect("keep");
        let c = allocator.allocate(40).expect("c");

        allocator.release(a);
        allocator.release(c);

        // 80 free, but split by the retained span in the middle.
        assert_eq!(allocator.free_slots(), 80);
        assert_eq!(allocator.largest_free_run(), 40);
        assert_eq!(allocator.allocate(41), None);
    }

    #[test]
    fn reuses_a_released_span_for_a_later_image() {
        let mut allocator = SpanAllocator::new(50);
        let first = allocator.allocate(50).expect("fills the buffer");
        assert_eq!(allocator.allocate(1), None);

        allocator.release(first);
        assert_eq!(
            allocator.allocate(50),
            Some(SplatSpan { start: 0, len: 50 })
        );
    }

    #[test]
    #[should_panic(expected = "overlaps free range")]
    fn double_release_is_rejected() {
        // A silent double release would hand the same slots to two images and
        // surface much later as one image wearing another's pixels.
        let mut allocator = SpanAllocator::new(20);
        let span = allocator.allocate(10).expect("span");
        allocator.release(span);
        allocator.release(span);
    }

    #[test]
    fn every_span_starts_at_a_legal_write_offset() {
        // `Queue::write_buffer` rejects an offset that is not a multiple of 4.
        // With 18-byte records only even slot indices qualify, and the first
        // odd one crashed a real run at offset 247734.
        let mut allocator = SpanAllocator::new(100_000);
        let mut spans = Vec::new();
        // Deliberately odd lengths, which is what real gaussian counts are.
        for len in [13_763, 1, 15_094, 7, 11_797, 3] {
            let span = allocator.allocate(len).expect("space");
            assert_eq!(
                span.byte_offset(18) % 4,
                0,
                "span {span:?} would be rejected by write_buffer"
            );
            assert!(span.len >= len, "span must hold every record asked for");
            spans.push(span);
        }
        // And they must not overlap despite the rounding.
        spans.sort_by_key(|span| span.start);
        for pair in spans.windows(2) {
            assert!(
                pair[0].end() <= pair[1].start,
                "padded spans overlap: {:?} then {:?}",
                pair[0],
                pair[1]
            );
        }
    }

    #[test]
    fn releasing_padded_spans_still_coalesces() {
        // Rounding lengths up must not leave one-slot holes that never merge.
        let mut allocator = SpanAllocator::new(1_000);
        let a = allocator.allocate(101).expect("a");
        let b = allocator.allocate(201).expect("b");
        allocator.release(a);
        allocator.release(b);

        assert_eq!(allocator.allocated_slots(), 0);
        assert_eq!(
            allocator.largest_free_run(),
            1_000,
            "the whole buffer must come back as one run"
        );
    }

    #[test]
    fn byte_offsets_scale_by_record_size() {
        let span = SplatSpan {
            start: 1_000,
            len: 10,
        };
        assert_eq!(span.byte_offset(18), 18_000);
        assert_eq!(span.end(), 1_010);
    }

    #[test]
    fn a_zero_capacity_allocator_has_no_free_range() {
        let mut allocator = SpanAllocator::new(0);
        assert_eq!(allocator.largest_free_run(), 0);
        assert_eq!(allocator.allocate(1), None);
    }

    #[test]
    fn trailing_unaligned_free_slot_reports_not_allocatable() {
        // Capacity 3 holds one 2-slot span and leaves a 1-slot tail that cannot
        // satisfy even a 1-record allocation (which pads up to 2 slots).
        let mut allocator = SpanAllocator::new(3);
        assert_eq!(allocator.usable_capacity(), 2);
        assert!(allocator.can_allocate(1));
        assert!(allocator.allocate(1).is_some());

        assert_eq!(allocator.largest_free_run(), 1);
        assert!(!allocator.can_allocate(1));
        assert_eq!(allocator.allocate(1), None);
    }
}
