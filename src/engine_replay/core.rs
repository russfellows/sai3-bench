//! `EngineCore`: the rules of engine replay as a pure state machine.
//!
//! No clock, no I/O, no async. Times are integer nanoseconds since the engine started. The
//! caller (a driver) tells the core what happened and asks what to do:
//!
//! * [`EngineCore::completed`]`(op, now)`: operation `op` ended at `now`;
//! * [`EngineCore::advance`]`(now, out)`: appends to `out` the operations to start now;
//! * [`EngineCore::next_wake`]: the time the core wants `advance` called next, if any.
//!
//! The same code is driven by the real driver (actual clock, real storage) and the virtual driver
//! (simulated store on a virtual clock). A driver handles all completions at one instant before it
//! calls `advance` for that instant.
//!
//! # Rules
//!
//! *Loads.* A load is all the GETs with one load number. Its recorded start is the first
//! read's start, its recorded end the latest read end. Loads are ordered by recorded start.
//! The first load of those replayed starts at its recorded start (relative to the engine's
//! starting point). Load `k` starts at the actual end of load `k-1` plus (recorded start of `k`
//! minus recorded end of `k-1`). If they overlapped in the recording (recorded start of `k` before
//! recorded end of `k-1`) it starts at the actual start of `k-1` plus (recorded start of `k`
//! minus recorded start of `k-1`). The actual start of a load is the moment its reads are due;
//! its actual end is the end of its last read.
//!
//! *Reads.* All reads of a load are due at the load's start. At most R reads run at once, shared
//! by all loads. A free slot at once takes the next due read, in recorded order, whose object is
//! ready; a read that is not ready takes no slot and does not hold up later reads.
//!
//! *Writes and deletes* move with the engine: such an operation is tied to the latest load
//! boundary (the start or the end of a replayed load) at or before its recorded start, and is due
//! at that boundary's actual time plus (recorded start minus recorded boundary). With no earlier
//! boundary it is due at its recorded time. (Ties between boundaries at the same recorded time are
//! broken by load, then start before end.) They never take a read slot and never hold up a load.
//! At most W writes run at once, in recorded order among those due and ready; a write whose
//! object is not ready does not hold up later writes. Deletes are not limited.
//!
//! *Recorded timing.* Every operation is due at its recorded time relative to the starting point.
//! Slots and object order still apply.
//!
//! *A stretch of the recording* ([`CoreConfig::stretch`]) is the part between two recorded times. The engine is at a
//! recorded time when a write recorded then would be due (see above) and every load recorded before it has ended.
//! [`EngineCore::stretch_begin`] and [`EngineCore::stretch_end`] give these moments.
//!
//! *Object order.* See [`crate::object_order`]: a read waits for the last earlier write or delete
//! of its object, a write or delete waits for all earlier operations on it, failures count as
//! finished.
//!
//! *Time to start.* Besides when it started, each operation reports the moment it *could* have
//! started: the latest of its due time, the time its object became ready (the end of the last
//! operation it waited for) and the time the slot it takes became free.

use super::trace::{OpKind, Trace, TraceRow};
use crate::object_order::ObjectOrderTracker;
use std::cmp::Reverse;
use std::collections::{BTreeSet, BinaryHeap, HashMap, HashSet};
use std::sync::Arc;

/// No time yet.
pub const NO_TIME: i64 = i64::MIN;
/// No load.
pub const NO_LOAD: u32 = u32::MAX;
const NO_TIE: u32 = u32::MAX;

/// How operations are scheduled; see the module documentation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Timing {
    /// Load by load, from the actual ends of loads (the default)
    Paced,
    /// Every operation at its recorded time
    Recorded,
}

/// Parameters of one engine.
#[derive(Debug, Clone, Copy)]
pub struct CoreConfig {
    /// Reads at once (R)
    pub reads: usize,
    /// Writes at once (W)
    pub writes: usize,
    pub timing: Timing,
    /// The engine's starting point, ns since the origin of the trace
    pub start_point: i64,
    /// The engine's clock starts this much after the replay (ns)
    pub delay: i64,
    /// Operations are not started at or after this time (ns since the engine started)
    pub stop_issuing_at: Option<i64>,
    /// A part of the recording to find the actual begin and end of: from and to, ns of recorded time after the
    /// starting point
    pub stretch: Option<(i64, i64)>,
    /// Returns that land on another node (see `super::moved`), if any
    pub moved: Option<Moved>,
}

/// Loads of a home engine that land on another node, and what that means for this plan.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Moved {
    /// Which loads move: see [`super::moved::is_moved`]
    pub rule: super::moved::MoveRule,
    /// The home engine (its number decides which loads move)
    pub home: u32,
    pub role: MovedRole,
}

/// What the plan replays of the moved loads.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum MovedRole {
    /// The home engine with storage on each node: a moved load reads nothing; its clock waits this many ns per byte
    /// the load would have read (the recompute on the receiving node)
    HomeRecomputes { ns_per_byte: f64 },
    /// The home engine with shared storage: a moved load reads as before (from the receiving node), it is only marked
    HomeShared,
    /// The receiving node: only the writes of the moved requests, at their recorded times on the home engine's clock
    Guest,
}

/// What must have happened before the engine is at a recorded time.
#[derive(Debug, Clone, Copy)]
struct Mark {
    /// The latest load boundary at or before it, as in `op_tie`, or NO_TIE
    tie: u32,
    /// Recorded time since that boundary (since the start of the replay without one)
    off: i64,
    /// Number of loads recorded before it; all must have ended
    loads: u32,
}

/// A load of the plan.
#[derive(Debug, Clone, Copy)]
pub struct LoadPlan {
    /// The load number of the trace
    pub number: u32,
    /// Recorded start, ns since the starting point
    pub rec_start: i64,
    /// Recorded end, ns since the starting point
    pub rec_end: i64,
    reads_off: u32,
    reads_len: u32,
    /// It landed on another node (see [`Moved`])
    pub moved: bool,
    /// The home engine waits this long instead of reading (ns); 0 when it reads
    pub recompute_ns: i64,
}

impl LoadPlan {
    /// Number of reads in the load.
    pub fn reads(&self) -> u32 {
        self.reads_len
    }
}

/// What one engine replays, computed once from the trace. Immutable.
pub struct EnginePlan {
    pub trace: Arc<Trace>,
    pub cfg: CoreConfig,
    /// Trace row of each operation, in recorded order
    ops: Vec<u32>,
    /// Dense load index of each read (`NO_LOAD`: none), and of non-reads always `NO_LOAD`
    op_load: Vec<u32>,
    loads: Vec<LoadPlan>,
    /// Operations of each load (reads), as positions in `ops`, grouped by load
    load_reads: Vec<u32>,
    /// For a write or delete (paced): boundary `2 * load + (0 start | 1 end)` it is tied to
    op_tie: Vec<u32>,
    /// For a write or delete: offset from its boundary, or its due time when it has none
    op_off: Vec<i64>,
    /// Writes and deletes tied to each boundary: `tied_ops[tied_off[b]..tied_off[b + 1]]`
    tied_off: Vec<u32>,
    tied_ops: Vec<u32>,
    /// Operations that wait for each operation: `dep_to[dep_off[p]..dep_off[p + 1]]`
    dep_off: Vec<u32>,
    dep_to: Vec<u32>,
    /// Number of operations each operation waits for
    dep_count: Vec<u32>,
    /// Begin and end of `cfg.stretch`
    marks: Vec<Mark>,
    /// Operations that are not done here: they count as done when they are due, without a record
    skip: Vec<bool>,
    skipped: usize,
    /// A write of a request whose load moved to another node
    of_moved: Vec<bool>,
    /// The load (dense index) of the request each write belongs to (`NO_LOAD`: none)
    req_load: Vec<u32>,
    /// GPUs of the engine (1 unless the trace is split, see `Trace::split_for_gpus`)
    pub gpus: u32,
    /// Per load and GPU (`k * gpus + g`): reads of that GPU in the load
    share_parts: Vec<u32>,
    /// Loads that began before the starting point and are left out
    pub excluded_loads: usize,
}

impl EnginePlan {
    /// Work out what an engine with the given parameters replays from `trace`.
    pub fn build(trace: Arc<Trace>, cfg: CoreConfig) -> anyhow::Result<Self> {
        let rows = &trace.rows;
        let first = rows.partition_point(|r| r.start < cfg.start_point);
        // Trace time of the replay's time 0. The engine's clock is delayed, so it is before the starting point.
        let s = cfg.start_point - cfg.delay;

        // Loads that began before the starting point are left out, with all their reads.
        let excluded: HashSet<u32> = rows[..first]
            .iter()
            .filter(|r| r.kind == OpKind::Read && r.load != 0)
            .map(|r| r.load)
            .collect();

        let mut ops: Vec<u32> = Vec::new();
        let mut op_load: Vec<u32> = Vec::new();
        let mut loads: Vec<LoadPlan> = Vec::new();
        let mut load_index: HashMap<u32, u32> = HashMap::new();
        let mut load_op_lists: Vec<Vec<u32>> = Vec::new();
        for (i, row) in rows.iter().enumerate().skip(first) {
            if row.kind == OpKind::Read && row.load != 0 {
                if excluded.contains(&row.load) {
                    continue;
                }
                let k = *load_index.entry(row.load).or_insert_with(|| {
                    loads.push(LoadPlan {
                        number: row.load,
                        rec_start: row.start - s,
                        rec_end: row.end - s,
                        reads_off: 0,
                        reads_len: 0,
                        moved: false,
                        recompute_ns: 0,
                    });
                    load_op_lists.push(Vec::new());
                    (loads.len() - 1) as u32
                });
                let l = &mut loads[k as usize];
                l.rec_end = l.rec_end.max(row.end - s);
                load_op_lists[k as usize].push(ops.len() as u32);
                op_load.push(k);
            } else {
                if row.kind == OpKind::Read && cfg.timing == Timing::Paced {
                    anyhow::bail!(
                        "row {}: a GET has no load number, which paced timing needs",
                        row.idx
                    );
                }
                op_load.push(NO_LOAD);
            }
            ops.push(i as u32);
        }
        let mut load_reads = Vec::with_capacity(ops.len());
        for (l, list) in loads.iter_mut().zip(&load_op_lists) {
            l.reads_off = load_reads.len() as u32;
            l.reads_len = list.len() as u32;
            load_reads.extend_from_slice(list);
        }

        // Writes and deletes: the latest load boundary at or before their recorded start.
        let n = ops.len();
        let mut op_tie = vec![NO_TIE; n];
        let mut op_off = vec![0i64; n];
        let nb = loads.len() * 2;
        let mut tied_count = vec![0u32; nb + 1];
        // (recorded time, load, 0 start | 1 end)
        let mut boundaries: Vec<(i64, u32, u32)> = Vec::with_capacity(nb);
        if cfg.timing == Timing::Paced {
            for (k, l) in loads.iter().enumerate() {
                boundaries.push((l.rec_start, k as u32, 0));
                boundaries.push((l.rec_end, k as u32, 1));
            }
            boundaries.sort_unstable();
            for p in 0..n {
                let row = &rows[ops[p] as usize];
                if !row.kind.is_write() {
                    continue;
                }
                let t = row.start - s;
                let at = boundaries.partition_point(|b| b.0 <= t);
                if at == 0 {
                    op_off[p] = t;
                } else {
                    let (bt, k, which) = boundaries[at - 1];
                    op_tie[p] = 2 * k + which;
                    op_off[p] = t - bt;
                    tied_count[(2 * k + which) as usize] += 1;
                }
            }
        } else {
            for p in 0..n {
                op_off[p] = rows[ops[p] as usize].start - s;
            }
        }
        // The request each write belongs to: the load of the latest boundary (start or end) at or before it, the rule of
        // paced timing (`op_tie`), also when the timing is another.
        let mut req_load = vec![NO_LOAD; n];
        {
            let mut all: Vec<(i64, u32)> = loads
                .iter()
                .enumerate()
                .flat_map(|(k, l)| [(l.rec_start, k as u32), (l.rec_end, k as u32)])
                .collect();
            all.sort_unstable();
            for p in 0..n {
                let row = &rows[ops[p] as usize];
                if row.kind.is_write() {
                    let at = all.partition_point(|b| b.0 <= row.start - s);
                    if at > 0 {
                        req_load[p] = all[at - 1].1;
                    }
                }
            }
        }
        let marks = cfg.stretch.map_or(Vec::new(), |(from, to)| {
            [from, to]
                .iter()
                .map(|t| {
                    let t = t + cfg.delay;
                    let at = boundaries.partition_point(|b| b.0 <= t);
                    let (tie, off) = match at.checked_sub(1).map(|i| boundaries[i]) {
                        Some((bt, k, which)) => (2 * k + which, t - bt),
                        None => (NO_TIE, t),
                    };
                    Mark {
                        tie,
                        off,
                        loads: loads.partition_point(|l| l.rec_start < t) as u32,
                    }
                })
                .collect()
        });

        // The GPUs, and each one's share of each load.
        let gpus = ops
            .iter()
            .map(|&i| u32::from(rows[i as usize].gpu) + 1)
            .max()
            .unwrap_or(1);
        let mut share_parts = vec![0u32; loads.len() * gpus as usize];
        for (k, list) in load_op_lists.iter().enumerate() {
            for &p in list {
                share_parts[k * gpus as usize + rows[ops[p as usize] as usize].gpu as usize] += 1;
            }
        }

        // Returns that land on another node.
        let mut skip = vec![false; n];
        let mut of_moved = vec![false; n];
        if let Some(m) = cfg.moved {
            for l in loads.iter_mut() {
                l.moved = super::moved::is_moved(m.rule, m.home, l.number);
            }
            // The writes of the moved requests: by the rule of paced timing, whatever the timing
            for (p, flag) in of_moved.iter_mut().enumerate() {
                let k = req_load[p];
                *flag = rows[ops[p] as usize].kind == OpKind::Write
                    && k != NO_LOAD
                    && loads[k as usize].moved;
            }
            match m.role {
                MovedRole::HomeShared => {}
                MovedRole::HomeRecomputes { ns_per_byte } => {
                    for (k, l) in loads.iter_mut().enumerate() {
                        if l.moved {
                            let reads = &load_op_lists[k];
                            let bytes: u64 = reads
                                .iter()
                                .map(|&p| rows[ops[p as usize] as usize].bytes)
                                .sum();
                            l.recompute_ns = (bytes as f64 * ns_per_byte).round() as i64;
                            for &p in reads {
                                skip[p as usize] = true;
                            }
                        }
                    }
                }
                MovedRole::Guest => {
                    // Only the writes of the moved requests
                    for p in 0..n {
                        skip[p] = !of_moved[p];
                    }
                }
            }
        }
        let skipped = skip.iter().filter(|x| **x).count();

        let mut tied_off = vec![0u32; nb + 1];
        for b in 0..nb {
            tied_off[b + 1] = tied_off[b] + tied_count[b];
        }
        let mut cursor = tied_off.clone();
        let mut tied_ops = vec![0u32; tied_off[nb] as usize];
        for (p, &tie) in op_tie.iter().enumerate() {
            if tie != NO_TIE {
                let b = tie as usize;
                tied_ops[cursor[b] as usize] = p as u32;
                cursor[b] += 1;
            }
        }

        // Object order, as dependencies.
        let mut tracker: ObjectOrderTracker<u32, u32> = ObjectOrderTracker::new();
        let mut dep_count = vec![0u32; n];
        let mut edges: Vec<(u32, u32)> = Vec::new();
        for p in 0..n {
            let row = &rows[ops[p] as usize];
            let deps = tracker.register(row.object, row.kind.is_write(), p as u32, |_| true);
            dep_count[p] = deps.len() as u32;
            for d in deps {
                edges.push((d, p as u32));
            }
        }
        let mut dep_off = vec![0u32; n + 1];
        for (from, _) in &edges {
            dep_off[*from as usize + 1] += 1;
        }
        for p in 0..n {
            dep_off[p + 1] += dep_off[p];
        }
        let mut cursor = dep_off.clone();
        let mut dep_to = vec![0u32; edges.len()];
        for (from, to) in &edges {
            dep_to[cursor[*from as usize] as usize] = *to;
            cursor[*from as usize] += 1;
        }

        Ok(Self {
            excluded_loads: excluded.len(),
            trace,
            cfg,
            ops,
            op_load,
            loads,
            load_reads,
            op_tie,
            op_off,
            tied_off,
            tied_ops,
            dep_off,
            dep_to,
            dep_count,
            marks,
            skip,
            skipped,
            of_moved,
            req_load,
            gpus,
            share_parts,
        })
    }

    /// Number of operations this engine really does (those of [`total_ops`](Self::total_ops) that are not skipped).
    pub fn planned_ops(&self) -> usize {
        self.ops.len() - self.skipped
    }

    /// The GPU of operation `p`.
    pub fn gpu(&self, p: u32) -> usize {
        usize::from(self.row(p).gpu)
    }

    /// The load number (of the trace) of the request write `p` belongs to, if any.
    pub fn request_load(&self, p: u32) -> Option<u32> {
        let k = self.req_load[p as usize];
        (k != NO_LOAD).then(|| self.loads[k as usize].number)
    }

    /// A write of a request whose load moved to another node (see [`Moved`]).
    pub fn is_of_moved(&self, p: u32) -> bool {
        self.of_moved[p as usize]
    }

    /// The operation is not done here (see [`Moved`]).
    pub fn is_skipped(&self, p: u32) -> bool {
        self.skip[p as usize]
    }

    /// Bytes the reads of load `k` (dense index) read, or would read.
    pub fn load_bytes(&self, k: usize) -> u64 {
        self.load_reads_of(k)
            .iter()
            .map(|&p| self.row(p).bytes)
            .sum()
    }

    /// Its reads are all skipped: the load is recomputed on another node.
    pub fn is_skipped_load(&self, k: usize) -> bool {
        let l = &self.loads[k];
        l.moved && l.reads_len > 0 && self.load_reads_of(k).iter().all(|&p| self.skip[p as usize])
    }

    /// Number of operations this engine replays.
    pub fn total_ops(&self) -> usize {
        self.ops.len()
    }

    /// The loads replayed, in recorded order.
    pub fn loads(&self) -> &[LoadPlan] {
        &self.loads
    }

    /// The trace row of operation `p`.
    pub fn row(&self, p: u32) -> &TraceRow {
        &self.trace.rows[self.ops[p as usize] as usize]
    }

    /// Dense index of the load of read `p`, if it belongs to one.
    pub fn load_of(&self, p: u32) -> Option<u32> {
        let k = self.op_load[p as usize];
        (k != NO_LOAD).then_some(k)
    }

    /// Recorded start of operation `p`, ns since the starting point.
    pub fn rec_start(&self, p: u32) -> i64 {
        self.relative(self.row(p).start)
    }

    /// The recorded time operation `p` belongs to, ns since the starting point: the start of its load for a read of a
    /// load, else its own.
    pub fn belongs_to(&self, p: u32) -> i64 {
        let t = match self.load_of(p) {
            Some(k) => self.loads[k as usize].rec_start,
            None => self.rec_start(p),
        };
        t - self.cfg.delay
    }

    /// A trace time as the time since the start of the replay at which it is due if nothing is slower or faster
    /// than recorded.
    pub fn relative(&self, trace_ns: i64) -> i64 {
        trace_ns - self.cfg.start_point + self.cfg.delay
    }

    fn load_reads_of(&self, k: usize) -> &[u32] {
        let l = &self.loads[k];
        &self.load_reads[l.reads_off as usize..(l.reads_off + l.reads_len) as usize]
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum EventKind {
    /// The reads of this load (dense index) become due
    LoadStart(u32),
    /// This operation (position) becomes due
    OpDue(u32),
    /// The begin or end of the stretch: nothing to do, but the driver wants to be there
    Mark,
    /// The recompute of this moved load (dense index) has ended
    Recomputed(u32),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct Event {
    time: i64,
    seq: u64,
    kind: EventKind,
}

/// An operation for the driver to start.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StartOp {
    /// Position of the operation in the plan
    pub op: u32,
    /// When it was due
    pub due: i64,
    /// When its object became ready (end of the last operation it waited for), or `NO_TIME`
    pub ready: i64,
    /// The latest of due, ready and the time its slot became free
    pub could_start: i64,
}

/// The state machine of one engine. See the module documentation.
pub struct EngineCore {
    plan: Arc<EnginePlan>,
    /// Operations each operation still waits for
    pending: Vec<u32>,
    due_at: Vec<i64>,
    ready_at: Vec<i64>,
    started: Vec<bool>,
    load_start: Vec<i64>,
    /// Its reads are due. The start of a load is known before that, and after a stop it may never come.
    load_begun: Vec<bool>,
    load_end: Vec<i64>,
    load_left: Vec<u32>,
    /// First load whose start is not yet known (paced)
    next_load: usize,
    events: BinaryHeap<Reverse<Event>>,
    seq: u64,
    /// Per GPU of the engine
    startable_reads: Vec<BTreeSet<u32>>,
    startable_writes: Vec<BTreeSet<u32>>,
    startable_deletes: BTreeSet<u32>,
    /// Skipped operations that can count as done, with the time at which they could
    skippable: Vec<(u32, i64)>,
    /// Times the free read and write slots became free (`NO_TIME`: free from the start)
    /// Per GPU: each GPU has its own reads and writes at once
    read_slots: Vec<Vec<i64>>,
    write_slots: Vec<Vec<i64>>,
    /// Per load and GPU (`k * gpus + g`): parts left of that GPU's share of the load, and when the share ended
    share_left: Vec<u32>,
    share_end: Vec<i64>,
    /// Per load: shares that have not ended. The load ends when the last share has.
    shares_open: Vec<u32>,
    /// A recompute stalls the whole engine (its GPU) from `.0` to `.1`: what becomes due then waits until it is over
    stall: (i64, i64),
    running: usize,
    done: usize,
    stopped: bool,
    stop_at: Option<i64>,
    given_up: bool,
    /// Actual times of `plan.marks`
    mark_at: Vec<i64>,
    /// So many loads, from the first on, have all ended
    loads_ended: usize,
}

impl EngineCore {
    /// A core at time 0 for `plan`.
    pub fn new(plan: Arc<EnginePlan>) -> Self {
        let n = plan.total_ops();
        let nl = plan.loads.len();
        let mut core = Self {
            pending: plan.dep_count.clone(),
            due_at: vec![NO_TIME; n],
            ready_at: vec![NO_TIME; n],
            started: vec![false; n],
            load_start: vec![NO_TIME; nl],
            load_begun: vec![false; nl],
            load_end: vec![NO_TIME; nl],
            load_left: plan.loads.iter().map(|l| l.reads_len).collect(),
            next_load: 0,
            events: BinaryHeap::new(),
            seq: 0,
            startable_reads: vec![BTreeSet::new(); plan.gpus as usize],
            startable_writes: vec![BTreeSet::new(); plan.gpus as usize],
            startable_deletes: BTreeSet::new(),
            skippable: Vec::new(),
            read_slots: vec![vec![NO_TIME; plan.cfg.reads.max(1)]; plan.gpus as usize],
            write_slots: vec![vec![NO_TIME; plan.cfg.writes.max(1)]; plan.gpus as usize],
            stall: (NO_TIME, NO_TIME),
            share_left: plan.share_parts.clone(),
            share_end: vec![NO_TIME; plan.share_parts.len()],
            shares_open: (0..nl)
                .map(|k| {
                    let g = plan.gpus as usize;
                    plan.share_parts[k * g..(k + 1) * g]
                        .iter()
                        .filter(|n| **n > 0)
                        .count() as u32
                })
                .collect(),
            running: 0,
            done: 0,
            stopped: false,
            stop_at: plan.cfg.stop_issuing_at,
            given_up: false,
            mark_at: vec![NO_TIME; plan.marks.len()],
            loads_ended: 0,
            plan,
        };
        match core.plan.cfg.timing {
            Timing::Recorded => {
                for k in 0..nl {
                    core.load_start[k] = core.plan.loads[k].rec_start;
                }
                for p in 0..n as u32 {
                    let t = core.plan.rec_start(p);
                    core.push(t, EventKind::OpDue(p));
                }
            }
            Timing::Paced => {
                for p in 0..n as u32 {
                    let pu = p as usize;
                    if core.plan.row(p).kind.is_write() && core.plan.op_tie[pu] == NO_TIE {
                        let t = core.plan.op_off[pu];
                        core.push(t, EventKind::OpDue(p));
                    }
                }
                core.schedule_loads();
            }
        }
        core.find_marks();
        core
    }

    /// Stop at `time`: what is due from then on does not start.
    pub fn stop_at(&mut self, time: i64) {
        self.stop_at = Some(self.stop_at.map_or(time, |t| t.min(time)));
    }

    /// Start nothing more, not even what is due already.
    pub fn give_up(&mut self) {
        self.given_up = true;
    }

    /// When the engine was, or will be, at the begin of `cfg.stretch`, as soon as that is known.
    pub fn stretch_begin(&self) -> Option<i64> {
        self.mark_at.first().copied().filter(|t| *t != NO_TIME)
    }

    /// The same for its end: every load recorded in the stretch has ended, and the recorded time has passed.
    pub fn stretch_end(&self) -> Option<i64> {
        self.mark_at.get(1).copied().filter(|t| *t != NO_TIME)
    }

    fn find_marks(&mut self) {
        while self.loads_ended < self.load_left.len() && self.load_left[self.loads_ended] == 0 {
            self.loads_ended += 1;
        }
        for i in 0..self.mark_at.len() {
            let m = self.plan.marks[i];
            if self.mark_at[i] != NO_TIME || self.loads_ended < m.loads as usize {
                continue;
            }
            let boundary = if m.tie == NO_TIE {
                0
            } else if m.tie.is_multiple_of(2) {
                self.load_start[(m.tie / 2) as usize]
            } else {
                self.load_end[(m.tie / 2) as usize]
            };
            if boundary == NO_TIME {
                continue;
            }
            let last = self.load_end[..m.loads as usize].iter().copied().max();
            self.mark_at[i] = (boundary + m.off).max(last.unwrap_or(NO_TIME));
            self.push(self.mark_at[i], EventKind::Mark);
        }
    }

    pub fn plan(&self) -> &Arc<EnginePlan> {
        &self.plan
    }

    fn push(&mut self, time: i64, kind: EventKind) {
        self.seq += 1;
        self.events.push(Reverse(Event {
            time,
            seq: self.seq,
            kind,
        }));
    }

    /// Fix the start of every load whose start is now known (paced timing).
    fn schedule_loads(&mut self) {
        while self.next_load < self.plan.loads.len() {
            let k = self.next_load;
            let l = self.plan.loads[k];
            let start = if k == 0 {
                l.rec_start
            } else {
                let prev = self.plan.loads[k - 1];
                if l.rec_start < prev.rec_end {
                    // overlapped in the recording: from the actual start of the one before
                    self.load_start[k - 1] + (l.rec_start - prev.rec_start)
                } else if self.load_left[k - 1] == 0 {
                    self.load_end[k - 1] + (l.rec_start - prev.rec_end)
                } else {
                    return;
                }
            };
            // A load that would begin during a recompute begins after it.
            let start = if self.stalled(start) {
                self.stall.1
            } else {
                start
            };
            self.load_start[k] = start;
            self.push(start, EventKind::LoadStart(k as u32));
            self.release_tied(2 * k, start);
            self.next_load += 1;
        }
    }

    /// The boundary `b` has happened at `time`: the writes tied to it become due.
    fn release_tied(&mut self, b: usize, time: i64) {
        let plan = Arc::clone(&self.plan);
        let ops = &plan.tied_ops[plan.tied_off[b] as usize..plan.tied_off[b + 1] as usize];
        for &p in ops {
            self.push(time + plan.op_off[p as usize], EventKind::OpDue(p));
        }
    }

    fn make_due(&mut self, p: u32, time: i64) {
        self.due_at[p as usize] = time;
        if let Some(k) = self.plan.load_of(p) {
            self.load_begun[k as usize] = true;
        }
        if self.pending[p as usize] == 0 {
            self.make_startable(p);
        }
    }

    fn make_startable(&mut self, p: u32) {
        if self.plan.is_skipped(p) {
            let pu = p as usize;
            self.skippable
                .push((p, self.due_at[pu].max(self.ready_at[pu])));
            return;
        }
        match self.plan.row(p).kind {
            OpKind::Read => self.startable_reads[self.plan.gpu(p)].insert(p),
            OpKind::Write => self.startable_writes[self.plan.gpu(p)].insert(p),
            OpKind::Delete => self.startable_deletes.insert(p),
        };
    }

    /// Operation `op` ended at `now`. Its failure, if it failed, changes nothing here: a
    /// failed operation counts as finished.
    pub fn completed(&mut self, op: u32, now: i64) {
        let kind = self.plan.row(op).kind;
        self.running -= 1;
        match kind {
            OpKind::Read => self.read_slots[self.plan.gpu(op)].push(now),
            OpKind::Write => self.write_slots[self.plan.gpu(op)].push(now),
            OpKind::Delete => {}
        }
        self.finish(op, now);
        self.skip_what_can_be_skipped();
    }

    /// Skipped operations that can count as done do so, and what they free in turn.
    fn skip_what_can_be_skipped(&mut self) {
        while let Some((p, at)) = self.skippable.pop() {
            self.started[p as usize] = true;
            self.finish(p, at);
        }
    }

    /// Operation `op` is done at `now`: what waits for it is freed.
    fn finish(&mut self, op: u32, now: i64) {
        self.done += 1;
        let plan = Arc::clone(&self.plan);
        for &d in
            &plan.dep_to[plan.dep_off[op as usize] as usize..plan.dep_off[op as usize + 1] as usize]
        {
            let du = d as usize;
            self.pending[du] -= 1;
            self.ready_at[du] = self.ready_at[du].max(now);
            if self.pending[du] == 0 && self.due_at[du] != NO_TIME {
                self.make_startable(d);
            }
        }
        if let Some(k) = plan.load_of(op) {
            let k = k as usize;
            self.load_left[k] -= 1;
            let share = k * plan.gpus as usize + plan.gpu(op);
            self.share_end[share] = self.share_end[share].max(now);
            self.share_left[share] -= 1;
            if self.share_left[share] == 0 {
                self.share_ended(k, plan.gpu(op), self.share_end[share]);
            }
        }
    }

    /// GPU `g`'s share of load `k` (dense index) ended at `at`. The load ends with its last share. (Later, a share may
    /// end on another host and be reported here.)
    fn share_ended(&mut self, k: usize, g: usize, at: i64) {
        let _ = g;
        self.load_end[k] = self.load_end[k].max(at);
        self.shares_open[k] -= 1;
        if self.shares_open[k] == 0 {
            let end = self.load_end[k];
            if self.plan.cfg.timing == Timing::Paced {
                self.release_tied(2 * k + 1, end);
                self.schedule_loads();
            }
            self.find_marks();
        }
    }

    /// The engine is stalled by a recompute at `t`.
    fn stalled(&self, t: i64) -> bool {
        self.stall.0 != NO_TIME && t >= self.stall.0 && t < self.stall.1
    }

    /// When GPU `g`'s share of load `k` ended, if it has.
    pub fn share_end(&self, k: u32, g: usize) -> Option<i64> {
        let share = k as usize * self.plan.gpus as usize + g;
        let left = self.share_left.get(share).copied().unwrap_or(1);
        (left == 0 && self.share_end[share] != NO_TIME).then_some(self.share_end[share])
    }

    /// Append to `out` the operations to start now, at time `now`.
    pub fn advance(&mut self, now: i64, out: &mut Vec<StartOp>) {
        if self.given_up {
            return;
        }
        if let Some(stop) = self.stop_at {
            if now >= stop {
                self.stopped = true;
            }
        }
        let limit = if self.stopped {
            self.stop_at.unwrap_or(i64::MAX).saturating_sub(1)
        } else {
            now
        };
        while let Some(Reverse(ev)) = self.events.peek().copied() {
            if ev.time > now.min(limit) {
                break;
            }
            self.events.pop();
            match ev.kind {
                // During a recompute the GPU starts no load or read of its own: they wait until it is over. Writes and
                // deletes are the server's, in the background, and go on.
                EventKind::LoadStart(k) if self.stalled(ev.time) => {
                    self.load_start[k as usize] = self.stall.1;
                    self.push(self.stall.1, ev.kind);
                }
                EventKind::LoadStart(k) => {
                    let plan = Arc::clone(&self.plan);
                    let l = plan.loads[k as usize];
                    if plan.is_skipped_load(k as usize) {
                        // Recomputed elsewhere: the load ends when that is done, and the engine waits for it.
                        self.load_begun[k as usize] = true;
                        let end = ev.time + l.recompute_ns;
                        self.stall = if self.stalled(ev.time) {
                            (self.stall.0, self.stall.1.max(end))
                        } else {
                            (ev.time, end)
                        };
                        self.push(end, EventKind::Recomputed(k));
                    } else {
                        for &p in plan.load_reads_of(k as usize) {
                            self.make_due(p, ev.time);
                        }
                    }
                }
                EventKind::Recomputed(k) => {
                    let plan = Arc::clone(&self.plan);
                    for &p in plan.load_reads_of(k as usize) {
                        self.make_due(p, ev.time);
                    }
                }
                EventKind::OpDue(p) => self.make_due(p, ev.time),
                EventKind::Mark => {}
            }
            self.skip_what_can_be_skipped();
        }
        // Whatever was due before the stop still runs. Cutting off a load that is under way would
        // leave the slowest loads out of the report.
        // No read starts during a recompute, however it became free to start; the end of the recompute is an event
        // (`Recomputed`), so `advance` is called again then.
        let reading = !self.stalled(now);
        for g in 0..self.plan.gpus as usize {
            while reading && !self.startable_reads[g].is_empty() && !self.read_slots[g].is_empty() {
                let p = self.startable_reads[g]
                    .pop_first()
                    .expect("checked non-empty");
                let slot = take_slot(&mut self.read_slots[g]);
                out.push(self.start(p, slot));
            }
            while !self.startable_writes[g].is_empty() && !self.write_slots[g].is_empty() {
                let p = self.startable_writes[g]
                    .pop_first()
                    .expect("checked non-empty");
                let slot = take_slot(&mut self.write_slots[g]);
                out.push(self.start(p, slot));
            }
        }
        while let Some(p) = self.startable_deletes.pop_first() {
            out.push(self.start(p, NO_TIME));
        }
    }

    fn start(&mut self, p: u32, slot_free: i64) -> StartOp {
        let pu = p as usize;
        self.started[pu] = true;
        self.running += 1;
        let due = self.due_at[pu];
        let ready = self.ready_at[pu];
        StartOp {
            op: p,
            due,
            ready,
            could_start: due.max(ready).max(slot_free),
        }
    }

    /// The time at which the core wants `advance` called next (an operation or load becomes due,
    /// or the stop is reached). `None` when only completions can change anything.
    pub fn next_wake(&self) -> Option<i64> {
        if self.stopped || self.given_up {
            return None;
        }
        let ev = self.events.peek().map(|Reverse(e)| e.time);
        match (ev, self.stop_at) {
            (Some(e), Some(s)) => Some(e.min(s)),
            (Some(e), None) => Some(e),
            (None, Some(s)) => Some(s),
            (None, None) => None,
        }
    }

    /// Nothing is running and nothing will ever start: all operations are done, or the stop was
    /// reached and what was due before it is done. Ask after `advance`, which starts what can start.
    pub fn is_finished(&self) -> bool {
        self.running == 0 && (self.stopped || self.given_up || self.done == self.plan.total_ops())
    }

    /// Nothing is running, nothing is scheduled and operations are left: the rules cannot
    /// make progress (only possible with zero-length reads tied to their own load end).
    pub fn is_stuck(&self) -> bool {
        !self.is_finished()
            && self.running == 0
            && self.events.is_empty()
            && self.startable_reads.iter().all(BTreeSet::is_empty)
            && self.startable_writes.iter().all(BTreeSet::is_empty)
            && self.startable_deletes.is_empty()
            && self.stop_at.is_none_or(|_| self.stopped)
    }

    /// When operation `p` will be due, as far as can be told now. Exact once the load it is tied to has come so far; before
    /// that it is its recorded time plus how far the engine is behind at present.
    pub fn expected_due(&self, p: u32) -> i64 {
        let pu = p as usize;
        if self.due_at[pu] != NO_TIME {
            return self.due_at[pu];
        }
        let tie = self.plan.op_tie[pu];
        if tie != NO_TIE {
            let k = (tie / 2) as usize;
            let known = if tie.is_multiple_of(2) {
                self.load_start[k]
            } else if self.load_left[k] == 0 {
                self.load_end[k]
            } else {
                NO_TIME
            };
            if known != NO_TIME {
                return known + self.plan.op_off[pu];
            }
        }
        // Loads start in order, so the last one with a known start is the one before `next_load`.
        let behind = self
            .next_load
            .checked_sub(1)
            .map_or(0, |k| self.load_start[k] - self.plan.loads[k].rec_start);
        self.plan.rec_start(p) + behind
    }

    /// Operations running now.
    pub fn running(&self) -> usize {
        self.running
    }

    /// Operations done.
    pub fn done(&self) -> usize {
        self.done
    }

    /// How far the engine is behind the recording at `now`: the delay of the last load whose start is known, or, if the
    /// next load is overdue (its start waits for the one before to end), the time since it was recorded to begin.
    pub fn behind_ns(&self, now: i64) -> i64 {
        let (last, next) = self.schedule_state();
        last.max(next.map_or(0, |r| now - r)).max(0)
    }

    /// What `behind_ns` depends on besides the time: the delay of the last load whose start is known, and the
    /// recorded start of the next load, if its start is not known yet. A progress report computes the lateness from
    /// these at its own time, whatever the engine is doing.
    pub fn schedule_state(&self) -> (i64, Option<i64>) {
        let loads = &self.plan.loads;
        let last = self
            .next_load
            .checked_sub(1)
            .map_or(0, |k| self.load_start[k] - loads[k].rec_start);
        (last, loads.get(self.next_load).map(|l| l.rec_start))
    }

    /// Actual start of load `k` (dense index), if it has begun.
    pub fn load_start(&self, k: u32) -> Option<i64> {
        self.load_begun[k as usize].then(|| self.load_start[k as usize])
    }

    /// Actual end of load `k`, when all its reads have ended.
    pub fn load_end(&self, k: u32) -> Option<i64> {
        let t = self.load_end[k as usize];
        (self.load_left[k as usize] == 0 && t != NO_TIME).then_some(t)
    }

    /// Writes that are due but have not started, with their due times (for the write backlog).
    pub fn due_unstarted_writes(&self) -> Vec<(u32, i64)> {
        (0..self.plan.total_ops() as u32)
            .filter(|&p| {
                self.plan.row(p).kind == OpKind::Write
                    && !self.started[p as usize]
                    && self.due_at[p as usize] != NO_TIME
            })
            .map(|p| (p, self.due_at[p as usize]))
            .collect()
    }
}

/// Take the slot that became free first.
fn take_slot(slots: &mut Vec<i64>) -> i64 {
    let (i, _) = slots
        .iter()
        .enumerate()
        .min_by_key(|(_, t)| **t)
        .expect("a free slot");
    slots.swap_remove(i)
}
