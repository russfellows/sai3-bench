//! Tests of the rules of engine replay, on the virtual driver.
//!
//! The small cases are worked out by hand: the expected times, in nanoseconds, are written out
//! (`ms(n)` is n milliseconds). The property test compares the engine with a second, deliberately
//! simple implementation of the same rules, written in this file only.

use super::core::{CoreConfig, EnginePlan, Timing};
use super::trace::test_support::trace_of;
use super::trace::{OpKind, Trace};
use super::virtual_driver::{run_virtual, SimContext, SimMode, SimModel, SimOutcome};
use super::{EngineRun, OpRecord};
use std::collections::HashMap;
use std::sync::Arc;

fn ms(n: i64) -> i64 {
    n * 1_000_000
}

fn cfg(reads: usize, writes: usize, timing: Timing) -> CoreConfig {
    CoreConfig {
        reads,
        writes,
        timing,
        start_point: 0,
        delay: 0,
        stop_issuing_at: None,
    }
}

fn run_with(trace: Trace, cfg: CoreConfig, model: &mut dyn SimModel) -> EngineRun {
    let plan = Arc::new(EnginePlan::build(Arc::new(trace), cfg).unwrap());
    run_virtual(1, plan, model).unwrap()
}

fn run(trace: Trace, cfg: CoreConfig, mode: SimMode) -> EngineRun {
    let mut mode = mode;
    run_with(trace, cfg, &mut mode)
}

/// The record of the operation with trace `idx`.
fn op(run: &EngineRun, idx: u64) -> &OpRecord {
    run.ops
        .iter()
        .find(|o| o.idx == idx)
        .unwrap_or_else(|| panic!("operation {idx} did not run"))
}

fn times(run: &EngineRun, idx: u64) -> (i64, i64) {
    let o = op(run, idx);
    (o.start_ns, o.end_ns)
}

// idx numbers below are the row numbers of the made-up traces, from 0.

/// Load 2 follows the actual end of load 1 plus the recorded gap.
#[test]
fn a_load_starts_at_the_actual_end_of_the_one_before_plus_the_recorded_gap() {
    // load 1: a recorded 0..20 ms, b 0..15 ms (recorded end 20); load 2: c 40..50 (gap 20)
    let t = trace_of(&[
        ("GET", 1, "a", 0, ms(20), 1),
        ("GET", 1, "b", 0, ms(15), 1),
        ("GET", 2, "c", ms(40), ms(50), 1),
    ]);
    // everything takes twice as long: a 40 ms, b 30 ms: load 1 ends at 40
    let r = run(t, cfg(8, 8, Timing::Paced), SimMode::Scale(2.0));
    assert_eq!(times(&r, 0), (0, ms(40)));
    assert_eq!(times(&r, 1), (0, ms(30)));
    // load 2 starts at 40 + 20 = 60 ms; c takes 20 ms
    assert_eq!(times(&r, 2), (ms(60), ms(80)));
    assert_eq!(op(&r, 2).due_ns, ms(60));
    let l2 = &r.loads[1];
    assert_eq!(
        (l2.start_ns, l2.recorded_start_ns, l2.end_ns),
        (ms(60), ms(40), Some(ms(80)))
    );
}

/// If the loads overlapped in the recording, load k starts relative to the actual START of k-1.
#[test]
fn overlapping_loads_start_from_the_actual_start_of_the_one_before() {
    // load 1 a 0..100; load 2 c 50..70 overlaps it; load 3 d 200..210 follows load 2 (gap 130)
    let t = trace_of(&[
        ("GET", 1, "a", 0, ms(100), 1),
        ("GET", 2, "c", ms(50), ms(70), 1),
        ("GET", 3, "d", ms(200), ms(210), 1),
    ]);
    let r = run(t, cfg(8, 8, Timing::Paced), SimMode::Scale(3.0));
    // a takes 300 ms
    assert_eq!(times(&r, 0), (0, ms(300)));
    // load 2: 0 + (50 - 0) = 50, however long load 1 takes; c takes 60 ms
    assert_eq!(times(&r, 1), (ms(50), ms(110)));
    // load 3 follows load 2 (not load 1): 110 + (200 - 70) = 240, while load 1 still runs
    assert_eq!(times(&r, 2), (ms(240), ms(270)));
}

/// A free slot at once takes the next due read, in recorded order.
#[test]
fn a_free_read_slot_is_taken_at_once_by_the_next_due_read_in_recorded_order() {
    let t = trace_of(&[
        ("GET", 1, "x", 0, ms(10), 1),
        ("GET", 1, "y", 0, ms(30), 1),
        ("GET", 1, "z", 0, ms(5), 1),
        ("GET", 1, "w", 0, ms(5), 1),
    ]);
    let r = run(t, cfg(2, 4, Timing::Paced), SimMode::Recorded);
    assert_eq!(times(&r, 0), (0, ms(10)));
    assert_eq!(times(&r, 1), (0, ms(30)));
    // z takes the slot x frees at 10 ms; w the slot z frees at 15 ms
    assert_eq!(times(&r, 2), (ms(10), ms(15)));
    assert_eq!(times(&r, 3), (ms(15), ms(20)));
    let z = op(&r, 2);
    assert_eq!((z.due_ns, z.could_start_ns), (0, ms(10)));
    assert_eq!(op(&r, 3).could_start_ns, ms(15));
    // the load ends when its last read ends: y at 30 ms
    assert_eq!(r.loads[0].end_ns, Some(ms(30)));
}

/// A read whose object is not ready takes no slot and does not hold up later reads.
#[test]
fn a_read_that_is_not_ready_is_skipped_and_takes_no_slot() {
    // PUT o takes 100 ms (recorded 0..100). Load 1 has g1 (o) then g2 (p), one read at a time.
    let t = trace_of(&[
        ("PUT", 0, "o", 0, ms(100), 10),
        ("GET", 1, "o", 0, ms(1), 10),
        ("GET", 1, "p", 0, ms(10), 10),
    ]);
    let r = run(t, cfg(1, 1, Timing::Paced), SimMode::Recorded);
    assert_eq!(times(&r, 0), (0, ms(100)));
    // g2 takes the only slot at once although g1 comes first
    assert_eq!(times(&r, 2), (0, ms(10)));
    // g1 waits for the write: ready at 100 ms, starts then (the slot is free since 10 ms)
    let g1 = op(&r, 1);
    assert_eq!((g1.start_ns, g1.end_ns), (ms(100), ms(101)));
    assert_eq!(
        (g1.due_ns, g1.ready_ns, g1.could_start_ns),
        (0, ms(100), ms(100))
    );
}

/// A write tied to the end of a load that has not ended yet waits for that end.
#[test]
fn a_write_tied_to_a_load_end_is_due_at_the_actual_end_plus_the_offset() {
    // load 1: one read recorded 0..50 ms. PUT w1 at 20 ms (inside the load, tied to its start),
    // PUT w2 at 60 ms (10 ms after the recorded end, tied to the end).
    let t = trace_of(&[
        ("GET", 1, "r", 0, ms(50), 1),
        ("PUT", 0, "w1", ms(20), ms(25), 5),
        ("PUT", 0, "w2", ms(60), ms(65), 5),
    ]);
    // the read takes twice as long (100 ms); writes too, but they are not slowed here: scale
    // applies to every operation, so w1 takes 10 ms and w2 10 ms
    let r = run(t, cfg(4, 4, Timing::Paced), SimMode::Scale(2.0));
    assert_eq!(times(&r, 1), (ms(20), ms(30)));
    assert_eq!(op(&r, 1).due_ns, ms(20));
    // the load ends at 100 ms: w2 is due at 100 + 10 = 110 ms, not at its recorded 60 ms
    assert_eq!(r.loads[0].end_ns, Some(ms(100)));
    assert_eq!(times(&r, 2), (ms(110), ms(120)));
    assert_eq!(op(&r, 2).due_ns, ms(110));
}

/// A write with no earlier boundary is due at its recorded time.
#[test]
fn a_write_before_every_load_boundary_is_due_at_its_recorded_time() {
    let t = trace_of(&[
        ("PUT", 0, "w", 0, ms(2), 5),
        ("GET", 1, "r", ms(10), ms(12), 1),
    ]);
    let r = run(t, cfg(4, 4, Timing::Paced), SimMode::Recorded);
    assert_eq!(times(&r, 0), (0, ms(2)));
    // the first load starts at its recorded start
    assert_eq!(times(&r, 1), (ms(10), ms(12)));
}

/// The engine starts in the middle of the trace: loads that began before are left out whole.
#[test]
fn a_load_that_began_before_the_starting_point_is_left_out_with_its_later_reads() {
    // starting point 50 ms. Load 1 began at 0: left out, including its read b at 60 ms.
    // Load 2 starts at 120 ms: the first replayed load, at 120 - 50 = 70 ms.
    let t = trace_of(&[
        ("GET", 1, "a", 0, ms(100), 1),
        ("PUT", 0, "early", ms(30), ms(31), 1),
        ("PUT", 0, "p1", ms(70), ms(71), 1),
        ("GET", 1, "b", ms(60), ms(80), 1),
        ("GET", 2, "c", ms(120), ms(140), 1),
        ("PUT", 0, "p2", ms(130), ms(131), 1),
    ]);
    // sorted by start: a 0, early 30, b 60, p1 70, c 120, p2 130 (idx follows input order)
    let c = CoreConfig {
        start_point: ms(50),
        ..cfg(4, 4, Timing::Paced)
    };
    let r = run(t, c, SimMode::Recorded);
    let idx: Vec<u64> = {
        let mut v: Vec<u64> = r.ops.iter().map(|o| o.idx).collect();
        v.sort();
        v
    };
    assert_eq!(idx, vec![2, 4, 5], "p1, c and p2 only");
    assert_eq!(r.excluded_loads, 1);
    // c: first replayed load, at its recorded start relative to the starting point
    assert_eq!(times(&r, 4), (ms(70), ms(90)));
    // p1 (70 ms) has no earlier boundary of a replayed load: due at 70 - 50 = 20 ms
    assert_eq!(times(&r, 2), (ms(20), ms(21)));
    // p2 (130 ms) is tied to the start of the load (120 ms), +10 ms: 70 + 10 = 80 ms
    assert_eq!(times(&r, 5), (ms(80), ms(81)));
}

/// A rewrite 1 ms after a delete, on slow storage: it waits for the delete, and a later read of
/// the object waits for the rewrite.
#[test]
fn a_rewrite_after_a_delete_waits_for_the_delete_on_slow_storage() {
    let t = trace_of(&[
        ("DELETE", 0, "o", 0, ms(1), 0),
        ("PUT", 0, "o", ms(1), ms(2), 100),
        ("GET", 1, "o", ms(2), ms(3), 100),
    ]);
    // every operation takes 5 ms
    let r = run(t, cfg(4, 4, Timing::Paced), SimMode::FixedMs(5.0));
    assert_eq!(times(&r, 0), (0, ms(5)));
    // the first load boundary is the start of load 1 at 2 ms: the PUT (1 ms) is before it,
    // so it is due at its recorded 1 ms, but its object is ready only at 5 ms
    let put = op(&r, 1);
    assert_eq!(
        (
            put.due_ns,
            put.ready_ns,
            put.could_start_ns,
            put.start_ns,
            put.end_ns
        ),
        (ms(1), ms(5), ms(5), ms(5), ms(10))
    );
    // the read is due at 2 ms (first load, recorded start) but waits for the PUT
    let get = op(&r, 2);
    assert_eq!(
        (get.due_ns, get.ready_ns, get.start_ns),
        (ms(2), ms(10), ms(10))
    );
}

/// A failed operation counts as finished: what waited for it goes on.
#[test]
fn a_failed_operation_counts_as_finished() {
    struct FailPut;
    impl SimModel for FailPut {
        fn outcome(&mut self, ctx: &SimContext<'_>) -> SimOutcome {
            let kind = ctx.plan.row(ctx.op).kind;
            SimOutcome {
                duration: ms(4),
                error: (kind == OpKind::Write).then(|| "no space".to_string()),
            }
        }
    }
    let t = trace_of(&[
        ("PUT", 0, "o", 0, ms(1), 100),
        ("GET", 1, "o", ms(1), ms(2), 100),
        ("DELETE", 0, "o", ms(3), ms(4), 0),
    ]);
    let r = run_with(t, cfg(4, 4, Timing::Paced), &mut FailPut);
    let put = op(&r, 0);
    assert_eq!(put.error.as_deref(), Some("no space"));
    assert_eq!(put.end_ns, ms(4));
    // the read (first load, due at its recorded 1 ms) starts when the failed write ended
    assert_eq!(times(&r, 1), (ms(4), ms(8)));
    // the delete (3 ms) is tied to the end of load 1 (recorded 2 ms, +1 ms); the load really
    // ends at 8 ms, so the delete is due at 9 ms
    assert_eq!(times(&r, 2), (ms(9), ms(13)));
}

/// `recorded-loads`: every load takes exactly its recorded time, and writes and deletes start
/// where the load boundaries put them.
#[test]
fn recorded_loads_gives_exact_load_times_and_write_and_delete_starts() {
    let t = trace_of(&[
        ("GET", 1, "a", 0, ms(20), 1),
        ("GET", 1, "b", ms(5), ms(30), 1),
        ("PUT", 0, "p", ms(35), ms(42), 1),
        ("DELETE", 0, "d", ms(40), ms(41), 0),
        ("GET", 2, "c", ms(60), ms(75), 1),
        ("PUT", 0, "q", ms(70), ms(71), 1),
    ]);
    let r = run(t, cfg(8, 8, Timing::Paced), SimMode::RecordedLoads);
    // load 1: recorded 0..30; both reads are due at its start (0) and end at 0 + their
    // recorded end minus the recorded load start
    assert_eq!(times(&r, 0), (0, ms(20)));
    assert_eq!(times(&r, 1), (0, ms(30)));
    assert_eq!(r.loads[0].start_ns, 0);
    assert_eq!(r.loads[0].end_ns, Some(ms(30)));
    // p (35 ms) is tied to the end of load 1 (30 ms) + 5; d (40 ms) + 10
    assert_eq!(times(&r, 2), (ms(35), ms(42)));
    assert_eq!(times(&r, 3), (ms(40), ms(41)));
    // load 2: 30 + (60 - 30) = 60; one read recorded 60..75: takes 15
    assert_eq!(r.loads[1].start_ns, ms(60));
    assert_eq!(times(&r, 4), (ms(60), ms(75)));
    assert_eq!(r.loads[1].end_ns, Some(ms(75)));
    // q (70 ms) is inside load 2: tied to its start (60 ms) + 10
    assert_eq!(times(&r, 5), (ms(70), ms(71)));
}

/// `recorded` timing: every start and end is the recorded one (relative to the starting point),
/// and GETs need no load number.
#[test]
fn recorded_timing_starts_and_ends_every_operation_as_recorded() {
    let t = trace_of(&[
        ("GET", 0, "a", ms(100), ms(130), 1),
        ("PUT", 0, "b", ms(110), ms(115), 1),
        ("GET", 0, "b", ms(116), ms(118), 1),
        ("DELETE", 0, "a", ms(140), ms(141), 0),
        ("GET", 0, "c", ms(150), ms(190), 1),
    ]);
    let r = run(t, cfg(8, 8, Timing::Recorded), SimMode::Recorded);
    for (idx, start, end) in [
        (0u64, 100, 130),
        (1, 110, 115),
        (2, 116, 118),
        (3, 140, 141),
        (4, 150, 190),
    ] {
        // the trace origin is the first row (100 ms), so recorded times are relative to it
        assert_eq!(times(&r, idx), (ms(start - 100), ms(end - 100)), "op {idx}");
    }
    // with a starting point, times are relative to it and earlier operations are not run
    let t = trace_of(&[
        ("GET", 0, "a", 0, ms(30), 1),
        ("GET", 0, "c", ms(50), ms(60), 1),
    ]);
    let c = CoreConfig {
        start_point: ms(40),
        ..cfg(8, 8, Timing::Recorded)
    };
    let r = run(t, c, SimMode::Recorded);
    assert_eq!(r.ops.len(), 1);
    assert_eq!(times(&r, 1), (ms(10), ms(20)));
}

/// Slots and object order still apply in recorded timing.
#[test]
fn recorded_timing_still_uses_slots_and_object_order() {
    let t = trace_of(&[
        ("PUT", 0, "o", 0, ms(10), 1),
        ("GET", 0, "o", ms(1), ms(2), 1),
        ("GET", 0, "p", ms(1), ms(6), 1),
        ("GET", 0, "q", ms(2), ms(3), 1),
    ]);
    // one read at a time; storage takes the recorded time
    let r = run(t, cfg(1, 1, Timing::Recorded), SimMode::Recorded);
    assert_eq!(times(&r, 0), (0, ms(10)));
    // GET p takes the only slot at 1 ms (the GET of o is not ready), ends at 6 ms
    assert_eq!(times(&r, 2), (ms(1), ms(6)));
    // GET q (due 2 ms) gets the slot at 6 ms
    assert_eq!(times(&r, 3), (ms(6), ms(7)));
    // GET o: ready at 10 ms, slot free since 7 ms
    assert_eq!(times(&r, 1), (ms(10), ms(11)));
}

/// With W writes at once, waiting writes keep recorded order and an unready write does not
/// block the ones behind it; deletes are not limited.
#[test]
fn writes_are_limited_to_w_in_recorded_order_and_deletes_are_not() {
    let t = trace_of(&[
        ("PUT", 0, "a", 0, ms(10), 1),
        ("PUT", 0, "b", 0, ms(10), 1),
        ("PUT", 0, "c", 0, ms(10), 1),
        ("DELETE", 0, "d", 0, ms(10), 0),
        ("DELETE", 0, "e", 0, ms(10), 0),
    ]);
    let r = run(t, cfg(4, 2, Timing::Paced), SimMode::Recorded);
    assert_eq!(times(&r, 0), (0, ms(10)));
    assert_eq!(times(&r, 1), (0, ms(10)));
    assert_eq!(
        times(&r, 2),
        (ms(10), ms(20)),
        "the third write waits for a slot"
    );
    assert_eq!(times(&r, 3), (0, ms(10)), "deletes take no slot");
    assert_eq!(times(&r, 4), (0, ms(10)));
}

#[test]
fn issuing_stops_at_the_deadline_and_operations_in_flight_finish() {
    let t = trace_of(&[
        ("GET", 1, "a", 0, ms(10), 1),
        ("GET", 2, "b", ms(20), ms(30), 1),
        ("GET", 3, "c", ms(40), ms(50), 1),
        ("PUT", 0, "w", ms(55), ms(56), 1),
    ]);
    // recorded timing: a at 0, b at 20, c at 40, w at 55; issuing stops at 40 ms exactly
    let c = CoreConfig {
        stop_issuing_at: Some(ms(40)),
        ..cfg(4, 4, Timing::Recorded)
    };
    let r = run(t, c, SimMode::FixedMs(100.0));
    let mut idx: Vec<u64> = r.ops.iter().map(|o| o.idx).collect();
    idx.sort();
    assert_eq!(
        idx,
        vec![0, 1],
        "c is due at the deadline and does not start"
    );
    // in flight at the deadline: b (started at 20 ms) finishes at 120 ms
    assert_eq!(times(&r, 1), (ms(20), ms(120)));
    assert_eq!(r.end_ns, ms(120));
}

/// A load that is under way at the stop runs to its end, also the reads that had no slot yet, and so
/// does a write that was due before it. Otherwise the slowest loads would be missing from the report.
#[test]
fn what_is_due_before_the_stop_runs_to_its_end_and_nothing_after_it_starts() {
    let t = trace_of(&[
        ("GET", 1, "a", 0, ms(1), 1),
        ("GET", 1, "b", 0, ms(1), 1),
        ("GET", 1, "c", ms(1), ms(2), 1),
        ("PUT", 1, "v", ms(1), ms(2), 1),
        ("PUT", 1, "w", ms(1), ms(2), 1),
        ("PUT", 1, "x", ms(3), ms(4), 1), // after the load: due only once it has ended
        ("GET", 2, "a", ms(5), ms(6), 1),
    ]);
    // One read and one write at once, 100 ms each; the stop is at 50 ms.
    let c = CoreConfig {
        stop_issuing_at: Some(ms(50)),
        ..cfg(1, 1, Timing::Paced)
    };
    let r = run(t, c, SimMode::FixedMs(100.0));
    assert_eq!(times(&r, 0), (0, ms(100)));
    assert_eq!(times(&r, 1), (ms(100), ms(200)));
    assert_eq!(times(&r, 2), (ms(200), ms(300)));
    assert_eq!(times(&r, 3), (ms(1), ms(101)));
    assert_eq!(times(&r, 4), (ms(101), ms(201)));
    assert_eq!(r.ops.len(), 5, "neither x nor the second load starts");
    assert_eq!(r.loads[0].end_ns, Some(ms(300)));
    // The second load was already scheduled, for after the stop. It never began, so it is no unfinished load.
    assert_eq!(r.loads.len(), 1);
    assert!(r.unstarted_writes.is_empty());
}

// ---------------------------------------------------------------------------------------
// Property test against a second, simple implementation
// ---------------------------------------------------------------------------------------

/// Times of one operation as the simple implementation computes them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
struct Times {
    due: i64,
    ready: i64,
    could_start: i64,
    start: i64,
    end: i64,
}

/// The rules written the slowest, plainest way: every instant, look at every operation.
/// `durations[p]` is the time operation `p` (in recorded order) takes.
fn naive(trace: &Trace, cfg: CoreConfig, durations: &[i64]) -> HashMap<u64, Times> {
    let s = cfg.start_point - cfg.delay;
    let from = cfg.start_point;
    let rows: Vec<_> = trace.rows.iter().filter(|r| r.start >= from).collect();
    // loads that began before the starting point are excluded
    let early_loads: Vec<u32> = trace
        .rows
        .iter()
        .filter(|r| r.start < from && r.kind == OpKind::Read && r.load != 0)
        .map(|r| r.load)
        .collect();
    let rows: Vec<_> = rows
        .into_iter()
        .filter(|r| !(r.kind == OpKind::Read && early_loads.contains(&r.load)))
        .collect();
    let n = rows.len();
    // loads in order of recorded start: (number, recorded start, recorded end)
    let mut loads: Vec<(u32, i64, i64)> = Vec::new();
    for r in &rows {
        if r.kind == OpKind::Read && r.load != 0 {
            match loads.iter_mut().find(|l| l.0 == r.load) {
                Some(l) => l.2 = l.2.max(r.end - s),
                None => loads.push((r.load, r.start - s, r.end - s)),
            }
        }
    }
    let paced = cfg.timing == Timing::Paced;

    let mut start: Vec<Option<i64>> = vec![None; n];
    let mut end: Vec<Option<i64>> = vec![None; n];
    let mut times = vec![Times::default(); n];
    let load_of = |p: usize| loads.iter().position(|l| l.0 == rows[p].load);
    // slots: the time each slot was last freed (it is free from then on)
    let mut read_slots = vec![i64::MIN; cfg.reads];
    let mut write_slots = vec![i64::MIN; cfg.writes];
    let mut slot_busy: HashMap<usize, usize> = HashMap::new(); // op -> slot index (reads, writes)

    // Actual start and end of load k, when known by instant `t`.
    let load_start =
        |k: usize, end: &[Option<i64>], start: &[Option<i64>], t: i64| -> Option<i64> {
            fn rec(
                k: usize,
                loads: &[(u32, i64, i64)],
                rows: &[&super::trace::TraceRow],
                end: &[Option<i64>],
                t: i64,
            ) -> Option<i64> {
                if k == 0 {
                    return Some(loads[0].1);
                }
                let prev = loads[k - 1];
                if loads[k].1 < prev.2 {
                    Some(rec(k - 1, loads, rows, end, t)? + (loads[k].1 - prev.1))
                } else {
                    // the actual end of the load before: all its reads have ended by now
                    let mut latest = i64::MIN;
                    for (p, r) in rows.iter().enumerate() {
                        if r.kind == OpKind::Read && r.load == prev.0 {
                            match end[p] {
                                Some(e) if e <= t => latest = latest.max(e),
                                _ => return None,
                            }
                        }
                    }
                    Some(latest + (loads[k].1 - prev.2))
                }
            }
            let _ = start;
            rec(k, &loads, &rows, end, t)
        };
    let load_end = |k: usize, end: &[Option<i64>], t: i64| -> Option<i64> {
        let mut latest = i64::MIN;
        for (p, r) in rows.iter().enumerate() {
            if r.kind == OpKind::Read && r.load == loads[k].0 {
                match end[p] {
                    Some(e) if e <= t => latest = latest.max(e),
                    _ => return None,
                }
            }
        }
        Some(latest)
    };

    // all load boundaries: (recorded time, load, 0 start | 1 end)
    let mut boundaries: Vec<(i64, usize, u8)> = Vec::new();
    for (k, l) in loads.iter().enumerate() {
        boundaries.push((l.1, k, 0));
        boundaries.push((l.2, k, 1));
    }
    boundaries.sort();

    // The due time of operation p, if known at instant t.
    let due_of = |p: usize, end: &[Option<i64>], start: &[Option<i64>], t: i64| -> Option<i64> {
        let r = rows[p];
        let rec = r.start - s;
        if !paced {
            return Some(rec);
        }
        if r.kind == OpKind::Read {
            return load_start(load_of(p).unwrap(), end, start, t);
        }
        match boundaries.iter().rfind(|b| b.0 <= rec) {
            None => Some(rec),
            Some(&(bt, k, which)) => {
                let actual = if which == 0 {
                    load_start(k, end, start, t)?
                } else {
                    load_end(k, end, t)?
                };
                Some(actual + (rec - bt))
            }
        }
    };

    // Dependencies as the rule says it: scan every earlier operation on the same object.
    let deps_of = |p: usize| -> Vec<usize> {
        let o = rows[p].object;
        let earlier = (0..p).filter(|&q| rows[q].object == o);
        if rows[p].kind == OpKind::Read {
            earlier.filter(|&q| rows[q].kind.is_write()).collect()
        } else {
            earlier.collect()
        }
    };

    // Candidate instants: every time anything has been computed so far; start at 0.
    let mut t = 0i64;
    let mut guard = 0;
    loop {
        guard += 1;
        assert!(
            guard < 1_000_000,
            "the simple implementation does not terminate"
        );
        // Do everything possible at instant t until nothing changes.
        loop {
            let mut changed = false;
            // slots whose operation has ended by t are free (and keep the end time)
            for p in 0..n {
                if let (Some(_), Some(e)) = (start[p], end[p]) {
                    if e <= t {
                        if let Some(slot) = slot_busy.remove(&p) {
                            let kind = rows[p].kind;
                            let slots = if kind == OpKind::Read {
                                &mut read_slots
                            } else {
                                &mut write_slots
                            };
                            slots[slot] = e;
                            changed = true;
                        }
                    }
                }
            }
            for p in 0..n {
                if start[p].is_some() {
                    continue;
                }
                let Some(due) = due_of(p, &end, &start, t) else {
                    continue;
                };
                if due > t {
                    continue;
                }
                // ready: all operations it waits for have ended by t
                let mut ready = i64::MIN;
                let mut is_ready = true;
                for q in deps_of(p) {
                    match end[q] {
                        Some(e) if e <= t => ready = ready.max(e),
                        _ => is_ready = false,
                    }
                }
                if !is_ready {
                    continue;
                }
                let kind = rows[p].kind;
                let (slot_time, slot_index) = match kind {
                    OpKind::Delete => (i64::MIN, None),
                    _ => {
                        let slots = if kind == OpKind::Read {
                            &read_slots
                        } else {
                            &write_slots
                        };
                        let busy: Vec<usize> = slot_busy
                            .iter()
                            .filter(|(q, _)| {
                                (rows[**q].kind == OpKind::Read) == (kind == OpKind::Read)
                                    && rows[**q].kind != OpKind::Delete
                            })
                            .map(|(_, i)| *i)
                            .collect();
                        let free = (0..slots.len())
                            .filter(|i| !busy.contains(i))
                            .min_by_key(|i| slots[*i]);
                        match free {
                            Some(i) => (slots[i], Some(i)),
                            None => continue, // no slot: try the next operation
                        }
                    }
                };
                start[p] = Some(t);
                end[p] = Some(t + durations[p]);
                if let Some(i) = slot_index {
                    slot_busy.insert(p, i);
                }
                times[p] = Times {
                    due,
                    ready: ready.max(0).min(if ready == i64::MIN { 0 } else { ready }),
                    could_start: due.max(ready).max(slot_time),
                    start: t,
                    end: t + durations[p],
                };
                changed = true;
                // (a zero-length operation ends at t; the next pass frees its slot)
            }
            if !changed {
                break;
            }
        }
        if start.iter().all(|x| x.is_some()) && end.iter().all(|e| e.is_none_or(|e| e <= t)) {
            break;
        }
        // The next instant anything can happen: an operation ends, or something becomes due.
        let mut next = i64::MAX;
        for e in end.iter().flatten() {
            if *e > t {
                next = next.min(*e);
            }
        }
        // Due times known later than t: probe with a far-future "knowledge" instant.
        for p in 0..n {
            if start[p].is_none() {
                if let Some(due) = due_of(p, &end, &start, t) {
                    if due > t {
                        next = next.min(due);
                    }
                }
            }
        }
        assert!(
            next != i64::MAX,
            "the simple implementation is stuck at {t}"
        );
        t = next;
    }
    rows.iter()
        .enumerate()
        .map(|(p, r)| (r.idx, times[p]))
        .collect()
}

/// A small deterministic generator (xorshift), so that no test depends on a random source.
struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
}

/// A made-up trace: loads of a few reads each, with writes and deletes between, on few objects
/// so that the object order matters.
fn random_trace(rng: &mut Rng) -> Trace {
    let objects = ["a", "b", "c", "d", "e"];
    let mut rows: Vec<(String, u32, String, i64, i64, u64)> = Vec::new();
    let mut t = 0i64;
    let nloads = 1 + rng.below(5) as u32;
    for load in 1..=nloads {
        let load_start = t;
        let mut load_end = t;
        for _ in 0..1 + rng.below(5) {
            let s = load_start + rng.below(4) as i64 * ms(1);
            let e = s + ms(1 + rng.below(20) as i64);
            load_end = load_end.max(e);
            rows.push((
                "GET".into(),
                load,
                objects[rng.below(5) as usize].into(),
                s,
                e,
                100,
            ));
        }
        for _ in 0..rng.below(4) {
            let s = load_start + rng.below(30) as i64 * ms(1);
            let e = s + ms(1 + rng.below(5) as i64);
            let op = if rng.below(3) == 0 { "DELETE" } else { "PUT" };
            rows.push((
                op.into(),
                0,
                objects[rng.below(5) as usize].into(),
                s,
                e,
                if op == "PUT" { 50 } else { 0 },
            ));
        }
        // the next load starts after, or sometimes before, this one ends
        t = if rng.below(3) == 0 {
            load_start + (load_end - load_start) / 2
        } else {
            load_end + rng.below(15) as i64 * ms(1)
        };
    }
    rows.sort_by_key(|r| r.3);
    let slices: Vec<(&str, u32, &str, i64, i64, u64)> = rows
        .iter()
        .map(|r| (r.0.as_str(), r.1, r.2.as_str(), r.3, r.4, r.5))
        .collect();
    trace_of(&slices)
}

fn check_against_naive(seed: u64, timing: Timing, mode: SimMode) {
    let mut rng = Rng(seed);
    let trace = random_trace(&mut rng);
    let start_point = if rng.below(3) == 0 {
        ms(rng.below(20) as i64)
    } else {
        0
    };
    let delay = ms(7 * rng.below(2) as i64);
    let c = CoreConfig {
        reads: 1 + rng.below(4) as usize,
        writes: 1 + rng.below(3) as usize,
        timing,
        start_point,
        delay,
        stop_issuing_at: None,
    };
    let plan = Arc::new(EnginePlan::build(Arc::new(trace), c).unwrap());
    // durations in recorded order for the operations the engine replays
    let mut mode = mode;
    let durations: Vec<i64> = (0..plan.total_ops() as u32)
        .map(|p| {
            mode.outcome(&SimContext {
                plan: &plan,
                op: p,
                start: 0,
                load_start: None,
            })
            .duration
        })
        .collect();
    let run = run_virtual(1, Arc::clone(&plan), &mut mode).unwrap();
    let expected = naive(&plan.trace, c, &durations);
    assert_eq!(run.ops.len(), expected.len(), "seed {seed}");
    for o in &run.ops {
        let e = expected[&o.idx];
        let got = Times {
            due: o.due_ns,
            ready: o.ready_ns,
            could_start: o.could_start_ns,
            start: o.start_ns,
            end: o.end_ns,
        };
        assert_eq!(
            got, e,
            "seed {seed}, {timing:?}, {mode:?}, operation {}",
            o.idx
        );
    }
}

#[test]
fn the_engine_agrees_with_a_simple_implementation_of_the_rules() {
    for seed in 1..=300u64 {
        check_against_naive(seed * 7919, Timing::Paced, SimMode::Scale(1.0));
        check_against_naive(seed * 104_729, Timing::Paced, SimMode::Scale(2.5));
        check_against_naive(seed * 15_485_863, Timing::Paced, SimMode::FixedMs(3.0));
        check_against_naive(seed * 32_452_843, Timing::Recorded, SimMode::Scale(1.7));
    }
}

#[test]
fn the_engine_agrees_with_the_simple_implementation_when_everything_takes_no_time() {
    for seed in 1..=150u64 {
        check_against_naive(seed * 2_750_159, Timing::Paced, SimMode::Scale(0.0));
        check_against_naive(seed * 3_000_017, Timing::Recorded, SimMode::FixedMs(0.0));
    }
}

/// 200,000 operations on the virtual clock must take seconds, not minutes.
#[test]
fn the_virtual_driver_is_fast() {
    use super::trace::TraceRow;
    let mut rows = Vec::new();
    let mut load = 0u32;
    let mut t = 0i64;
    let mut idx = 0u64;
    while rows.len() < 200_000 {
        load += 1;
        for i in 0..40u32 {
            rows.push(TraceRow {
                idx,
                start: t,
                end: t + ms(5 + i64::from(i % 7)),
                bytes: 1000,
                load,
                object: (idx % 5000) as u32,
                kind: OpKind::Read,
            });
            idx += 1;
        }
        for k in 0..8u32 {
            rows.push(TraceRow {
                idx,
                start: t + ms(2 + i64::from(k)),
                end: t + ms(4 + i64::from(k)),
                bytes: if k % 4 == 0 { 0 } else { 2000 },
                load: 0,
                object: ((idx * 7) % 5000) as u32,
                kind: if k % 4 == 0 {
                    OpKind::Delete
                } else {
                    OpKind::Write
                },
            });
            idx += 1;
        }
        t += ms(60);
    }
    rows.sort_by_key(|r| (r.start, r.idx));
    let trace = Trace {
        rows,
        objects: (0..5000).map(|i| format!("o{i}").into()).collect(),
        origin_unix_ns: 0,
        skipped_rows: 0,
    };
    let started = std::time::Instant::now();
    let r = run(trace, cfg(4, 4, Timing::Paced), SimMode::Recorded);
    let took = started.elapsed();
    eprintln!("{} operations in {took:?}", r.ops.len());
    assert!(r.ops.len() >= 200_000);
    assert!(took < std::time::Duration::from_secs(60), "{took:?}");
}
