//! Engine replay.
//!
//! An *engine* models an inference engine that loads cached data before it computes: it reads
//! the objects of a *load* (all the GETs with one load number) in parallel with a small number of
//! reads at once, and the next load starts when the previous one has ended (as in the recording),
//! not at a fixed time. Writes and deletes follow the engine's loads. Several engines replay the
//! same trace, each in its own folder and from its own starting point.
//!
//! * [`core`]: the rules as a pure state machine, [`core::EngineCore`];
//! * [`trace`]: the trace in memory;
//! * [`start`]: starting points of the engines;
//! * [`virtual_driver`]: the rules on a simulated store and clock;
//! * [`report`]: the report and the replay log;
//! * the real driver, buffers and storage are in [`real_driver`], [`buffers`] and [`store`].

pub mod buffers;
pub mod cli;
pub mod core;
pub mod direct;
mod folder;
#[cfg(test)]
mod gpu_tests;
pub mod moved;
#[cfg(test)]
mod moved_tests;
pub mod multi;
pub mod prefill;
pub mod progress;
#[cfg(test)]
mod progress_tests;
pub mod real_driver;
pub mod report;
pub mod score;
#[cfg(test)]
mod score_tests;
pub mod start;
pub mod store;
pub mod trace;
pub mod virtual_driver;

use serde::{Deserialize, Serialize};
use trace::OpKind;

/// What happened to one operation. Times are ns since the engine started replaying.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpRecord {
    pub engine: u32,
    /// `idx` of the trace row
    pub idx: u64,
    pub kind: OpKind,
    /// Load number of the trace (0: none). For a write, the load of its request: the latest load boundary, start or
    /// end, before it.
    pub load: u32,
    /// The recorded time it belongs to, ns since the starting point: its own start, and for a read of a load the start
    /// of that load
    pub recorded_ns: i64,
    pub due_ns: i64,
    /// When the object became ready (0 if the operation waited for nothing)
    pub ready_ns: i64,
    /// The latest of due, ready and the time its slot became free
    pub could_start_ns: i64,
    pub start_ns: i64,
    pub end_ns: i64,
    pub bytes: u64,
    /// A write: how long it waited for its data to be generated after it was told to start (part of
    /// the start delay, and the fault of this client, not of the storage). 0 in a simulation.
    pub data_wait_ns: i64,
    /// The error, if the operation failed
    pub error: Option<String>,
    /// Done by a guest engine (the receiving node of moved requests), not by the engine of that number
    #[serde(default)]
    pub guest: bool,
    /// A write of a request whose load moved to another node
    #[serde(default)]
    pub of_moved: bool,
    /// The GPU of the engine that did it (0 with one GPU)
    #[serde(default)]
    pub gpu: u8,
}

/// A load as it happened.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LoadRecord {
    pub engine: u32,
    /// Load number of the trace
    pub number: u32,
    pub reads: u32,
    /// Actual start (the moment the reads were due), ns since the engine started
    pub start_ns: i64,
    /// When it was due if nothing is slower or faster than recorded: its recorded start relative to the
    /// starting point, plus the delay of the engine's clock
    pub recorded_start_ns: i64,
    /// The same for its recorded end
    pub recorded_end_ns: i64,
    /// Actual end (end of the last read), when all its reads ended
    pub end_ns: Option<i64>,
    /// It landed on another node (see `moved`)
    #[serde(default)]
    pub moved: bool,
    /// Bytes its reads would read
    #[serde(default)]
    pub bytes: u64,
    /// A moved load on per-node storage: the time the engine stalls to recompute it (bytes / bytes per token / tokens
    /// per second); 0 otherwise
    #[serde(default)]
    pub recompute_ns: i64,
}

impl LoadRecord {
    /// How far the engine is behind its recording at time `t`, at or after this load's start and before the next
    /// one's. While the load is under way: its slip at the start, and by how much it is overdue. A load that takes
    /// longer than recorded is late before it ends, not only when the next one starts.
    pub fn slip_at(&self, t: i64) -> i64 {
        match self.end_ns {
            Some(end) if end <= t => end - self.recorded_end_ns,
            _ => (self.start_ns - self.recorded_start_ns).max(t - self.recorded_end_ns),
        }
    }
}

/// A write that was due but never started (the replay stopped at an error first, or an earlier
/// operation on its object was due only after the stop).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnstartedWrite {
    pub engine: u32,
    pub idx: u64,
    pub due_ns: i64,
    pub bytes: u64,
}

/// Everything one engine did.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct EngineRun {
    pub engine: u32,
    /// The engine's starting point, ns since the start of the trace
    pub start_point_ns: i64,
    /// How long the engine's clock was delayed, ns
    pub delay_ns: i64,
    pub ops: Vec<OpRecord>,
    pub loads: Vec<LoadRecord>,
    pub unstarted_writes: Vec<UnstartedWrite>,
    /// Time of the last event (an operation ending), ns since the engine started
    pub end_ns: i64,
    /// Operations the engine was to replay
    pub planned_ops: u64,
    /// Operations of the trace that are before the starting point and not replayed
    pub skipped_before_start: u64,
    /// Loads left out because they began before the starting point
    pub excluded_loads: u64,
    /// The engine came to its end: the last operation of the trace, or the set end of the measured
    /// time with everything that was due before it. False for every other way to stop.
    pub finished: bool,
    /// When the engine stopped, if it did not come to its end
    pub stopped_at_ns: Option<i64>,
    /// When it began and ended the measured stretch of the recording (`--recorded-duration`), if it did
    pub stretch_begin_ns: Option<i64>,
    pub stretch_end_ns: Option<i64>,
    /// A guest (see `real_driver::EngineSetup::guest_of`): the receiving node of this home engine's moved requests
    #[serde(default)]
    pub guest_of: Option<u32>,
}

impl EngineRun {
    /// When the engine came to the end of the trace, if it did.
    pub fn trace_ended_at(&self) -> Option<i64> {
        (self.finished && self.ops.len() as u64 == self.planned_ops).then_some(self.end_ns)
    }
}

/// A stretch of the recording that every engine replays and that is measured, however long it takes.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Stretch {
    /// Recorded time before it, ns after the starting point
    pub warmup_ns: i64,
    pub length_ns: i64,
    /// Give up after this many times the recorded time
    pub max_slowdown: f64,
}

impl Stretch {
    /// From and to, ns of recorded time after the starting point.
    pub fn range(&self) -> (i64, i64) {
        (self.warmup_ns, self.warmup_ns + self.length_ns)
    }

    /// When an engine with this clock delay must have come to the end of the stretch, ns since the start of the replay.
    pub fn limit_ns(&self, delay_ns: i64) -> i64 {
        delay_ns + ((self.warmup_ns + self.length_ns) as f64 * self.max_slowdown).round() as i64
    }
}

/// The storage was too slow: an engine did not come to the end of its stretch in time. A result, but not a measurement.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CannotKeepUp(pub String, pub u32);

impl std::fmt::Display for CannotKeepUp {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "cannot keep up: {}", self.0)
    }
}

impl std::error::Error for CannotKeepUp {}

/// The client was the limit: the replay was done, but it says nothing about the storage.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClientLimited(pub String);

impl std::fmt::Display for ClientLimited {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "limited by the client, not a storage result: {}", self.0)
    }
}

impl std::error::Error for ClientLimited {}

impl CannotKeepUp {
    fn new(engine: u32, s: &Stretch) -> Self {
        let message = format!(
            "engine {engine:04} did not finish its {:.1} s of recorded time (warm-up included) in {} times that time",
            (s.warmup_ns + s.length_ns) as f64 / 1e9,
            s.max_slowdown
        );
        Self(message, engine)
    }

    /// The engine that was too slow
    pub fn engine(&self) -> u32 {
        self.1
    }
}

/// An error unless every engine came to its end and no operation failed. A replay that did only a part
/// of its work is never a success, whatever the reason.
pub fn check_complete(runs: &[EngineRun]) -> anyhow::Result<()> {
    if let Some(r) = runs.iter().find(|r| !r.finished) {
        anyhow::bail!(
            "the replay is not complete: engine {:04} did {} of {} operations",
            r.engine,
            r.ops.len(),
            r.planned_ops
        );
    }
    let failed = runs
        .iter()
        .flat_map(|r| &r.ops)
        .filter(|o| o.error.is_some())
        .count();
    if failed > 0 {
        anyhow::bail!("{failed} operations failed");
    }
    Ok(())
}

#[cfg(test)]
mod rules_tests;
