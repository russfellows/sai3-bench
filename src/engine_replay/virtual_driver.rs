//! The virtual driver: the rules of [`EngineCore`] on a simulated store and a virtual clock.
//!
//! A discrete-event loop. No storage is touched and nothing sleeps: the clock jumps from event
//! to event, so the result is exact to the nanosecond and the same every time, and 200,000
//! operations take a few seconds. At equal times, completions are handled before starts.
//!
//! The store is a model that says how long each operation takes ([`SimMode`]).

use super::core::{CoreConfig, EngineCore, EnginePlan, StartOp};
use super::trace::{OpKind, Trace};
use super::{CannotKeepUp, EngineRun, LoadRecord, OpRecord, Stretch, UnstartedWrite};
use anyhow::{anyhow, bail, Result};
use std::cmp::Reverse;
use std::collections::{BinaryHeap, HashMap};
use std::str::FromStr;
use std::sync::Arc;

/// How long a simulated operation takes.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum SimMode {
    /// Each operation takes its recorded time
    Recorded,
    /// A read ends at the actual start of its load plus (its recorded end minus the recorded
    /// start of the load), so every load takes exactly its recorded time; a read that starts
    /// after that moment takes no time. Writes and deletes take their recorded time.
    RecordedLoads,
    /// Recorded time times this factor
    Scale(f64),
    /// This many milliseconds for every operation
    FixedMs(f64),
}

impl FromStr for SimMode {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self> {
        match s {
            "recorded" => Ok(SimMode::Recorded),
            "recorded-loads" => Ok(SimMode::RecordedLoads),
            _ => {
                if let Some(f) = s.strip_prefix("scale:") {
                    let f: f64 = f.parse().map_err(|_| anyhow!("invalid factor in '{s}'"))?;
                    if !(f.is_finite() && f >= 0.0) {
                        bail!("the factor in '{s}' must be zero or more");
                    }
                    Ok(SimMode::Scale(f))
                } else if let Some(ms) = s.strip_prefix("fixed:") {
                    let ms: f64 = ms
                        .parse()
                        .map_err(|_| anyhow!("invalid milliseconds in '{s}'"))?;
                    if !(ms.is_finite() && ms >= 0.0) {
                        bail!("the milliseconds in '{s}' must be zero or more");
                    }
                    Ok(SimMode::FixedMs(ms))
                } else {
                    bail!("unknown simulation mode '{s}' (recorded, recorded-loads, scale:F, fixed:MS)")
                }
            }
        }
    }
}

/// What a store model is asked about an operation that starts.
pub struct SimContext<'a> {
    pub plan: &'a EnginePlan,
    /// Position of the operation in the plan
    pub op: u32,
    /// Start time, ns since the engine started
    pub start: i64,
    /// Actual start of the operation's load, for a read of a load
    pub load_start: Option<i64>,
}

/// What the model decides.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SimOutcome {
    /// ns the operation takes
    pub duration: i64,
    /// A failure to report, if the operation fails
    pub error: Option<String>,
}

/// A simulated store: decides how long each operation takes and whether it fails.
pub trait SimModel {
    fn outcome(&mut self, ctx: &SimContext<'_>) -> SimOutcome;
}

impl SimModel for SimMode {
    fn outcome(&mut self, ctx: &SimContext<'_>) -> SimOutcome {
        let row = ctx.plan.row(ctx.op);
        let recorded = row.end - row.start;
        let duration = match *self {
            SimMode::Recorded => recorded,
            SimMode::RecordedLoads => match (row.kind, ctx.plan.load_of(ctx.op), ctx.load_start) {
                (OpKind::Read, Some(k), Some(load_start)) => {
                    let l = ctx.plan.loads()[k as usize];
                    let end = load_start + (ctx.plan.relative(row.end) - l.rec_start);
                    (end - ctx.start).max(0)
                }
                _ => recorded,
            },
            SimMode::Scale(f) => (recorded as f64 * f).round() as i64,
            SimMode::FixedMs(ms) => (ms * 1e6).round() as i64,
        };
        SimOutcome {
            duration,
            error: None,
        }
    }
}

/// Run one engine on a virtual clock.
pub fn run_virtual(
    engine: u32,
    plan: Arc<EnginePlan>,
    model: &mut dyn SimModel,
) -> Result<EngineRun> {
    run_virtual_until(engine, plan, model, None)
}

/// What `run_stretch` found.
pub struct StretchOutcome {
    pub runs: Vec<EngineRun>,
    pub cannot_keep_up: Option<CannotKeepUp>,
}

/// Run engines that measure a stretch of the recording: each goes on until all have finished theirs.
///
/// The engines do not affect each other on a simulated store, so this runs each one alone to find when the last one has
/// finished, and then all of them again up to that moment. `configs` have the stretch set and no stop.
pub fn run_stretch(
    trace: &Arc<Trace>,
    configs: &[(u32, CoreConfig)],
    stretch: &Stretch,
    mode: SimMode,
) -> Result<StretchOutcome> {
    let ends = stretch_ends(trace, configs, stretch, mode)?;
    finish_stretch(trace, configs, stretch, mode, ends)
}

/// What the first pass of a simulated stretch found for some engines: when the last of them finished its stretch, and
/// the earliest limit an engine went past (with its number) if one was too slow. The engines of several hosts are
/// combined with [`StretchEnds::with`] before the second pass, so that they all stop at the same moment.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct StretchEnds {
    pub last_end: i64,
    pub too_slow: Option<(i64, u32)>,
}

impl StretchEnds {
    /// Both together.
    pub fn with(self, other: StretchEnds) -> StretchEnds {
        StretchEnds {
            last_end: self.last_end.max(other.last_end),
            too_slow: match (self.too_slow, other.too_slow) {
                (Some(a), Some(b)) => Some(a.min(b)),
                (a, b) => a.or(b),
            },
        }
    }
}

/// First pass: each engine alone, until its own limit.
pub fn stretch_ends(
    trace: &Arc<Trace>,
    configs: &[(u32, CoreConfig)],
    stretch: &Stretch,
    mode: SimMode,
) -> Result<StretchEnds> {
    let mut ends = StretchEnds::default();
    // Guests have no stretch of their own
    for (engine, cfg) in configs.iter().filter(|c| !is_guest(&c.1)) {
        let limit = stretch.limit_ns(cfg.delay);
        let mut alone = *cfg;
        alone.stop_issuing_at = Some(limit);
        let plan = Arc::new(EnginePlan::build(Arc::clone(trace), alone)?);
        let run = run_virtual(*engine, plan, &mut mode.clone())?;
        let mine = match run.stretch_end_ns.filter(|t| *t <= limit) {
            Some(end) => StretchEnds {
                last_end: end,
                too_slow: None,
            },
            None => StretchEnds {
                last_end: 0,
                too_slow: Some((limit, *engine)),
            },
        };
        ends = ends.with(mine);
    }
    Ok(ends)
}

/// Second pass: all engines go on until the last one has finished its stretch, or give up at the first limit passed.
pub fn finish_stretch(
    trace: &Arc<Trace>,
    configs: &[(u32, CoreConfig)],
    stretch: &Stretch,
    mode: SimMode,
    ends: StretchEnds,
) -> Result<StretchOutcome> {
    let mut runs = Vec::new();
    for (engine, cfg) in configs {
        let (stop, give_up) = match ends.too_slow {
            Some((at, _)) => (None, Some(at)),
            None => (Some(ends.last_end), None),
        };
        let mut cfg = *cfg;
        cfg.stop_issuing_at = stop;
        let plan = Arc::new(EnginePlan::build(Arc::clone(trace), cfg)?);
        runs.push(run_virtual_until(
            *engine,
            plan,
            &mut mode.clone(),
            give_up,
        )?);
    }
    Ok(StretchOutcome {
        runs,
        cannot_keep_up: ends
            .too_slow
            .map(|(_, engine)| CannotKeepUp::new(engine, stretch)),
    })
}

/// A guest: the receiving node of moved requests (see `super::moved`).
fn is_guest(cfg: &CoreConfig) -> bool {
    cfg.moved
        .is_some_and(|m| m.role == super::core::MovedRole::Guest)
}

fn run_virtual_until(
    engine: u32,
    plan: Arc<EnginePlan>,
    model: &mut dyn SimModel,
    give_up_at: Option<i64>,
) -> Result<EngineRun> {
    let mut given_up = false;
    let cfg: CoreConfig = plan.cfg;
    let mut core = EngineCore::new(Arc::clone(&plan));
    // (time, sequence, operation): the sequence keeps equal times in start order
    let mut completions: BinaryHeap<Reverse<(i64, u64, u32)>> = BinaryHeap::new();
    let mut in_flight: HashMap<u32, OpRecord> = HashMap::new();
    let mut run = EngineRun {
        engine,
        start_point_ns: cfg.start_point,
        delay_ns: cfg.delay,
        planned_ops: plan.planned_ops() as u64,
        guest_of: cfg
            .moved
            .filter(|m| m.role == super::core::MovedRole::Guest)
            .map(|m| m.home),
        excluded_loads: plan.excluded_loads as u64,
        ..Default::default()
    };
    let mut seq = 0u64;
    let mut starts: Vec<StartOp> = Vec::new();
    let mut now = 0i64;
    let mut first = true;
    loop {
        // The next instant: the earliest completion or wake-up (the first pass is time 0).
        let next = match (completions.peek().map(|Reverse(c)| c.0), core.next_wake()) {
            (Some(c), Some(w)) => Some(c.min(w)),
            (c, w) => c.or(w),
        };
        let next = match give_up_at {
            Some(at) if !given_up => Some(next.map_or(at, |n| n.min(at))),
            _ => next,
        };
        let t = if first {
            first = false;
            next.map_or(0, |n| n.min(0))
        } else if let Some(n) = next {
            n
        } else if core.is_finished() {
            break;
        } else {
            bail!(
                "engine {engine}: the replay cannot make progress ({} of {} operations done)",
                core.done(),
                plan.total_ops()
            );
        };
        now = now.max(t);
        // Completions first, then starts.
        while let Some(Reverse((ct, _, op))) = completions.peek().copied() {
            if ct > now {
                break;
            }
            completions.pop();
            core.completed(op, ct);
            let mut rec = in_flight.remove(&op).expect("a started operation");
            rec.end_ns = ct;
            run.end_ns = run.end_ns.max(ct);
            run.ops.push(rec);
        }
        if give_up_at.is_some_and(|at| now >= at) && !given_up {
            given_up = true;
            core.give_up();
        }
        starts.clear();
        core.advance(now, &mut starts);
        for s in &starts {
            let row = plan.row(s.op);
            let load = plan.load_of(s.op);
            let outcome = model.outcome(&SimContext {
                plan: &plan,
                op: s.op,
                start: now,
                load_start: load.and_then(|k| core.load_start(k)),
            });
            seq += 1;
            completions.push(Reverse((now + outcome.duration.max(0), seq, s.op)));
            in_flight.insert(
                s.op,
                OpRecord {
                    engine,
                    gpu: row.gpu,
                    idx: row.idx,
                    kind: row.kind,
                    // A write of a moved request: the load of that request
                    load: if plan.is_of_moved(s.op) {
                        plan.request_load(s.op).unwrap_or(0)
                    } else {
                        row.load
                    },
                    recorded_ns: plan.belongs_to(s.op),
                    due_ns: s.due,
                    ready_ns: s.ready.max(0),
                    could_start_ns: s.could_start.max(0),
                    start_ns: now,
                    end_ns: now,
                    bytes: row.bytes,
                    data_wait_ns: 0,
                    error: outcome.error,
                    guest: is_guest(&plan.cfg),
                    of_moved: plan.is_of_moved(s.op),
                },
            );
        }
        if core.is_finished() && completions.is_empty() {
            break;
        }
    }
    run.finished = core.is_finished() && !given_up;
    run.stretch_begin_ns = core.stretch_begin().filter(|t| *t <= now);
    run.stretch_end_ns = core.stretch_end().filter(|t| *t <= now);
    run.stopped_at_ns = (!run.finished).then_some(now);
    // A guest's loads are its home engine's; it has none of its own.
    let guest = plan
        .cfg
        .moved
        .is_some_and(|m| m.role == super::core::MovedRole::Guest);
    for (k, l) in plan.loads().iter().enumerate().filter(|_| !guest) {
        if let Some(start) = core.load_start(k as u32) {
            run.loads.push(LoadRecord {
                recompute_ns: l.recompute_ns,
                engine,
                number: l.number,
                moved: l.moved,
                bytes: plan.load_bytes(k),
                reads: l.reads(),
                start_ns: start,
                recorded_start_ns: l.rec_start,
                recorded_end_ns: l.rec_end,
                end_ns: core.load_end(k as u32),
            });
        }
    }
    for (p, due) in core.due_unstarted_writes() {
        let row = plan.row(p);
        run.unstarted_writes.push(UnstartedWrite {
            engine,
            idx: row.idx,
            due_ns: due,
            bytes: row.bytes,
        });
    }
    Ok(run)
}
