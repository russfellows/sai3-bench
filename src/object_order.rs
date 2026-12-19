//! Order of operations on one object.
//!
//! The rule, for the operations of one replay on one object, taken in recorded order:
//!
//! * a read waits for the last earlier write or delete to finish;
//! * a write or delete waits for all earlier operations on the object to finish;
//! * reads may overlap each other;
//! * an operation that failed counts as finished.
//!
//! [`ObjectOrderTracker`] turns that rule into dependencies: for each operation, registered in
//! recorded order, it returns the earlier operations it has to wait for. It has no clock and does
//! no waiting, so the same code serves the engine state machine (which keeps the dependencies as
//! counters) and the streaming replay (which waits on channels).

use chrono::{DateTime, Utc};
use std::collections::HashMap;
use std::hash::Hash;

struct ObjectState<H> {
    last_write: Option<H>,
    /// Reads registered after `last_write`
    readers: Vec<H>,
}

/// Tracks the operations registered on each object. `K` names an object, `H` is a handle to an
/// operation, which the caller defines (an index, a channel).
pub struct ObjectOrderTracker<K, H> {
    objects: HashMap<K, ObjectState<H>>,
}

impl<K: Hash + Eq, H: Clone> ObjectOrderTracker<K, H> {
    /// An empty tracker.
    pub fn new() -> Self {
        Self {
            objects: HashMap::new(),
        }
    }

    /// Register the next operation (in recorded order) on `key`; `me` is its own handle.
    ///
    /// Returns the handles it must wait for, for which `live` is true. Operations for which
    /// `live` is false (finished) are forgotten, which keeps the memory of a long replay bounded;
    /// pass `|_| true` to get every dependency, finished or not.
    pub fn register(&mut self, key: K, is_write: bool, me: H, live: impl Fn(&H) -> bool) -> Vec<H> {
        let state = self.objects.entry(key).or_insert_with(|| ObjectState {
            last_write: None,
            readers: Vec::new(),
        });
        if state.last_write.as_ref().is_some_and(|w| !live(w)) {
            state.last_write = None;
        }
        state.readers.retain(|r| live(r));
        if is_write {
            let mut deps = std::mem::take(&mut state.readers);
            if let Some(w) = state.last_write.take() {
                deps.insert(0, w);
            }
            state.last_write = Some(me);
            deps
        } else {
            let deps: Vec<H> = state.last_write.iter().cloned().collect();
            state.readers.push(me);
            deps
        }
    }

    /// Forget the objects that have no live operation. Call now and then in a long replay.
    pub fn prune(&mut self, live: impl Fn(&H) -> bool) {
        self.objects.retain(|_, state| {
            state.readers.retain(|r| live(r));
            if state.last_write.as_ref().is_some_and(|w| !live(w)) {
                state.last_write = None;
            }
            state.last_write.is_some() || !state.readers.is_empty()
        });
    }

    /// Number of objects with state (for tests and diagnostics).
    pub fn objects(&self) -> usize {
        self.objects.len()
    }
}

impl<K: Hash + Eq, H: Clone> Default for ObjectOrderTracker<K, H> {
    fn default() -> Self {
        Self::new()
    }
}

/// When the recording shows an operation ended: its start plus its duration. An operation
/// with no duration (or a duration too large to represent as a time) is treated as ended
/// at its start, so that a later operation on the object waits for it.
pub fn recorded_end(start: DateTime<Utc>, duration_ns: Option<u64>) -> DateTime<Utc> {
    let Some(ns) = duration_ns else {
        return start;
    };
    i64::try_from(ns)
        .ok()
        .and_then(|ns| start.checked_add_signed(chrono::Duration::nanoseconds(ns)))
        .unwrap_or(start)
}

struct TimedSlot<H> {
    handle: H,
    is_write: bool,
    /// The end of the operation in the recording
    end: DateTime<Utc>,
}

/// The order rule of the replay, which follows the recording: an operation waits for an
/// earlier operation on the same object only if the log shows that the earlier one had ended
/// when the later one started (`end <= start`, with the end taken from [`recorded_end`]), and
/// at least one of the two writes or deletes. Operations that overlapped in the recording
/// stay concurrent, and reads never wait for reads.
///
/// Waiting for the last write alone is not enough under this rule: an operation may have
/// overlapped the last write but not an earlier one, so every earlier operation that is still
/// live is checked.
///
/// Like [`ObjectOrderTracker`] it has no clock and does no waiting; the strict rule (wait for
/// every earlier operation) stays in [`ObjectOrderTracker`].
pub struct RecordedOrderTracker<K, H> {
    objects: HashMap<K, Vec<TimedSlot<H>>>,
}

impl<K: Hash + Eq, H: Clone> RecordedOrderTracker<K, H> {
    /// An empty tracker.
    pub fn new() -> Self {
        Self {
            objects: HashMap::new(),
        }
    }

    /// Register the next operation (in recorded order) on `key`, which started at `start`
    /// and ended at `end` in the recording. Returns the handles it must wait for. Operations
    /// for which `live` is false (finished) are forgotten.
    pub fn register(
        &mut self,
        key: K,
        is_write: bool,
        me: H,
        start: DateTime<Utc>,
        end: DateTime<Utc>,
        live: impl Fn(&H) -> bool,
    ) -> Vec<H> {
        let slots = self.objects.entry(key).or_default();
        slots.retain(|s| live(&s.handle));
        let deps = slots
            .iter()
            .filter(|s| s.end <= start && (is_write || s.is_write))
            .map(|s| s.handle.clone())
            .collect();
        slots.push(TimedSlot {
            handle: me,
            is_write,
            end,
        });
        deps
    }

    /// Forget the objects that have no live operation. Call now and then in a long replay.
    pub fn prune(&mut self, live: impl Fn(&H) -> bool) {
        self.objects.retain(|_, slots| {
            slots.retain(|s| live(&s.handle));
            !slots.is_empty()
        });
    }

    /// Number of objects with state (for tests and diagnostics).
    pub fn objects(&self) -> usize {
        self.objects.len()
    }
}

impl<K: Hash + Eq, H: Clone> Default for RecordedOrderTracker<K, H> {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn all(_: &u32) -> bool {
        true
    }

    #[test]
    fn a_read_waits_for_the_last_earlier_write_only() {
        let mut t: ObjectOrderTracker<&str, u32> = ObjectOrderTracker::new();
        assert!(t.register("a", true, 0, all).is_empty());
        assert_eq!(t.register("a", false, 1, all), vec![0]);
        // reads do not wait for each other
        assert_eq!(t.register("a", false, 2, all), vec![0]);
        // another object is independent
        assert!(t.register("b", false, 3, all).is_empty());
    }

    #[test]
    fn a_write_waits_for_the_last_write_and_all_reads_since() {
        let mut t: ObjectOrderTracker<&str, u32> = ObjectOrderTracker::new();
        t.register("a", true, 0, all);
        t.register("a", false, 1, all);
        t.register("a", false, 2, all);
        assert_eq!(t.register("a", true, 3, all), vec![0, 1, 2]);
        // the next read waits for write 3 alone
        assert_eq!(t.register("a", false, 4, all), vec![3]);
        // a delete is a write
        assert_eq!(t.register("a", true, 5, all), vec![3, 4]);
    }

    #[test]
    fn a_read_with_no_earlier_write_waits_for_nothing() {
        let mut t: ObjectOrderTracker<&str, u32> = ObjectOrderTracker::new();
        assert!(t.register("a", false, 0, all).is_empty());
        assert!(t.register("a", false, 1, all).is_empty());
        // but a write after them waits for both
        assert_eq!(t.register("a", true, 2, all), vec![0, 1]);
    }

    #[test]
    fn finished_operations_are_forgotten() {
        let mut t: ObjectOrderTracker<&str, u32> = ObjectOrderTracker::new();
        t.register("a", true, 0, all);
        t.register("a", false, 1, all);
        // 0 and 1 have finished
        let dead = |h: &u32| *h > 1;
        assert!(t.register("a", true, 2, dead).is_empty());
        t.prune(|h| *h > 2);
        assert_eq!(t.objects(), 0);
    }

    // ---- RecordedOrderTracker -------------------------------------------------------------

    fn at(ms: i64) -> DateTime<Utc> {
        DateTime::<Utc>::from_timestamp_millis(1_800_000_000_000 + ms).unwrap()
    }

    /// Register an operation that started at `start` ms and lasted `dur` ms.
    fn reg(
        t: &mut RecordedOrderTracker<&'static str, u32>,
        write: bool,
        me: u32,
        start: i64,
        dur: i64,
    ) -> Vec<u32> {
        t.register("a", write, me, at(start), at(start + dur), |_: &u32| true)
    }

    #[test]
    fn recorded_end_is_start_plus_duration_or_start_without_one() {
        assert_eq!(recorded_end(at(5), Some(2_000_000)), at(7));
        assert_eq!(recorded_end(at(5), None), at(5));
        assert_eq!(recorded_end(at(5), Some(u64::MAX)), at(5));
    }

    #[test]
    fn a_later_operation_waits_for_one_that_had_ended() {
        let mut t = RecordedOrderTracker::new();
        assert!(reg(&mut t, true, 0, 0, 40).is_empty());
        // the read started 60 ms after the write ended
        assert_eq!(reg(&mut t, false, 1, 100, 40), vec![0]);
        // a start at exactly the recorded end counts as ended
        assert_eq!(reg(&mut t, false, 2, 40, 1), vec![0]);
    }

    #[test]
    fn operations_that_overlapped_in_the_recording_stay_concurrent() {
        let mut t = RecordedOrderTracker::new();
        reg(&mut t, true, 0, 0, 100);
        // starts while the write was still running
        assert!(reg(&mut t, false, 1, 50, 10).is_empty());
        // a write at 99 ms follows the read (ended at 60 ms), not the write it overlapped
        assert_eq!(reg(&mut t, true, 2, 99, 10), vec![1]);
    }

    #[test]
    fn an_operation_with_no_duration_counts_as_ended() {
        let mut t: RecordedOrderTracker<&str, u32> = RecordedOrderTracker::new();
        t.register("a", true, 0, at(10), recorded_end(at(10), None), |_| true);
        assert_eq!(t.register("a", false, 1, at(10), at(11), |_| true), vec![0]);
    }

    #[test]
    fn reads_never_wait_for_reads_but_a_write_waits_for_every_ended_read() {
        let mut t = RecordedOrderTracker::new();
        reg(&mut t, false, 0, 0, 10);
        assert!(reg(&mut t, false, 1, 20, 10).is_empty());
        assert_eq!(reg(&mut t, true, 2, 40, 10), vec![0, 1]);
        // a delete after the write waits for it too
        assert_eq!(reg(&mut t, true, 3, 60, 10), vec![0, 1, 2]);
    }

    #[test]
    fn the_last_write_alone_is_not_enough() {
        let mut t = RecordedOrderTracker::new();
        reg(&mut t, true, 0, 0, 10); // ended at 10
        reg(&mut t, true, 1, 5, 100); // overlapped it, ends at 105
                                      // the read starts at 20: after write 0 ended, during write 1
        assert_eq!(reg(&mut t, false, 2, 20, 5), vec![0]);
        // later than both
        assert_eq!(reg(&mut t, false, 3, 200, 5), vec![0, 1]);
    }

    #[test]
    fn finished_operations_are_forgotten_by_the_recorded_order() {
        let mut t: RecordedOrderTracker<&str, u32> = RecordedOrderTracker::new();
        t.register("a", true, 0, at(0), at(1), |_| true);
        let dead = |h: &u32| *h > 0;
        assert!(t.register("a", false, 1, at(10), at(11), dead).is_empty());
        t.prune(|h| *h > 1);
        assert_eq!(t.objects(), 0);
    }

    #[test]
    fn objects_are_independent_in_the_recorded_order() {
        let mut t: RecordedOrderTracker<&str, u32> = RecordedOrderTracker::new();
        t.register("a", true, 0, at(0), at(1), |_| true);
        assert!(t
            .register("b", false, 1, at(10), at(11), |_| true)
            .is_empty());
    }
}
