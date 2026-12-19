//! Liveness of an agent's work, as a controller sees it (B-005). An agent's heartbeats come from a task of their own, so
//! they prove only that the agent is there, not that its work goes on. Each heartbeat also carries the agent's storage
//! operations under way and the number that have ended (successfully or not) since it started. An agent with operations
//! under way and none ended for longer than the operation time limit, plus a margin, is stuck: every operation has that
//! limit, so on a working agent something ends within it.

use crate::constants::LIVENESS_MARGIN_SECS;
use std::collections::HashMap;
use std::time::{Duration, Instant};

/// The controller's view of each agent's progress
#[derive(Debug)]
pub struct ProgressWatch {
    limit: Duration,
    /// Per agent with operations under way: operations ended when last seen to change (or when operations were first
    /// seen under way), and since when
    seen: HashMap<String, (u64, Instant)>,
}

impl ProgressWatch {
    /// `op_limit`: the job's time limit of a storage operation
    pub fn new(op_limit: Duration) -> Self {
        Self {
            limit: op_limit + Duration::from_secs(LIVENESS_MARGIN_SECS),
            seen: HashMap::new(),
        }
    }

    /// A heartbeat of `agent` at `now`: `in_flight` operations under way, `completed` ended so far. Returns why the
    /// agent is stuck, if it is.
    pub fn heartbeat(
        &mut self,
        agent: &str,
        in_flight: u64,
        completed: u64,
        now: Instant,
    ) -> Option<String> {
        // Nothing under way is never stuck; the clock of the next operation starts when it is first seen.
        if in_flight == 0 {
            self.seen.remove(agent);
            return None;
        }
        let entry = self
            .seen
            .entry(agent.to_string())
            .or_insert((completed, now));
        if completed != entry.0 {
            *entry = (completed, now);
            return None;
        }
        let still = now.duration_since(entry.1);
        (still > self.limit).then(|| {
            format!(
                "agent {agent} has {in_flight} storage operation(s) under way and none has ended for {:.0} s (operation time limit and margin {:.0} s): its work makes no progress",
                still.as_secs_f64(),
                self.limit.as_secs_f64()
            )
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LIMIT: Duration = Duration::from_secs(5);

    fn at(t0: Instant, secs: u64) -> Instant {
        t0 + Duration::from_secs(secs)
    }

    #[test]
    fn an_agent_whose_operations_end_is_alive() {
        let mut w = ProgressWatch::new(LIMIT);
        let t0 = Instant::now();
        for s in 0..100 {
            assert_eq!(w.heartbeat("a", 3, s, at(t0, s)), None);
        }
    }

    #[test]
    fn an_agent_with_nothing_under_way_is_waiting_not_stuck() {
        let mut w = ProgressWatch::new(LIMIT);
        let t0 = Instant::now();
        assert_eq!(w.heartbeat("a", 0, 7, t0), None);
        assert_eq!(w.heartbeat("a", 0, 7, at(t0, 1000)), None);
    }

    /// Stuck when operations are under way and none has ended for longer than the limit and the margin.
    #[test]
    fn an_agent_whose_operations_never_end_is_stuck() {
        let mut w = ProgressWatch::new(LIMIT);
        let t0 = Instant::now();
        let edge = LIMIT.as_secs() + LIVENESS_MARGIN_SECS;
        assert_eq!(w.heartbeat("a", 2, 9, t0), None);
        assert_eq!(w.heartbeat("a", 2, 9, at(t0, edge)), None);
        let why = w.heartbeat("a", 2, 9, at(t0, edge + 1)).unwrap();
        assert!(
            why.contains("agent a has 2 storage operation(s) under way"),
            "{why}"
        );
        // Each agent on its own
        assert_eq!(w.heartbeat("b", 2, 9, at(t0, edge + 1)), None);
    }

    /// A gap of a trace, or a wait at a barrier: nothing under way and nothing ending for far longer than the limit is
    /// not stuck; the operation after it has the whole limit from its first heartbeat, and is stuck only past it.
    #[test]
    fn a_long_gap_with_nothing_under_way_is_not_stuck() {
        let mut w = ProgressWatch::new(LIMIT);
        let t0 = Instant::now();
        let edge = LIMIT.as_secs() + LIVENESS_MARGIN_SECS;
        assert_eq!(w.heartbeat("a", 1, 5, t0), None);
        for s in (1..1000).step_by(10) {
            assert_eq!(w.heartbeat("a", 0, 6, at(t0, s)), None, "at {s} s");
        }
        let start = 1000;
        assert_eq!(w.heartbeat("a", 1, 6, at(t0, start)), None);
        assert_eq!(w.heartbeat("a", 1, 6, at(t0, start + edge)), None);
        assert!(w.heartbeat("a", 1, 6, at(t0, start + edge + 1)).is_some());
    }
}
