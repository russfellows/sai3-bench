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
}
