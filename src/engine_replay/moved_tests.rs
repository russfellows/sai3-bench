//! Returns that land on another node: the review points on part 2 (see `super::moved`).

use super::core::{CoreConfig, EnginePlan, Moved, MovedRole, Timing};
use super::moved::{is_moved, MoveRule, MovedSettings, MovedStorage};
use super::report::{build_report, Ending, ReportSettings};
use super::trace::test_support::trace_of;
use super::trace::{OpKind, Trace};
use super::virtual_driver::{run_virtual, SimContext, SimMode, SimModel, SimOutcome};
use super::EngineRun;
use std::sync::Arc;

const MS: i64 = 1_000_000;
/// 1000 tokens/s at 4096 bytes per token: 1 ms per 4096 bytes
const NS_PER_BYTE: f64 = 1e9 / 4_096_000.0;

fn settings(moved: Option<MovedSettings>) -> ReportSettings {
    ReportSettings {
        warmup_ns: 0,
        duration_ns: None,
        large_load_reads: 100,
        slow_load_secs: vec![],
        backlog_sample_ns: 1_000_000_000,
        stretch: None,
        moved,
        gpus_per_engine: 1,
        store_ranks: None,
        parts_per_object: 1,
        score: None,
    }
}

fn per_node(share: f64, seed: u64) -> MovedSettings {
    MovedSettings::from_options(
        Some(share),
        Some(seed),
        Some(MovedStorage::PerNode),
        Some(1000.0),
        Some(4096),
        None,
        true,
    )
    .unwrap()
    .unwrap()
}

/// A seed with which load `yes` of engine 1 moves and load `no` does not, at share one half.
fn seed_moving(yes: u32, no: u32) -> u64 {
    (0..10_000)
        .find(|&seed| {
            let rule = MoveRule { share: 0.5, seed };
            is_moved(rule, 1, yes) && !is_moved(rule, 1, no)
        })
        .unwrap()
}

fn cfg(moved: Option<Moved>, timing: Timing) -> CoreConfig {
    CoreConfig {
        reads: 4,
        writes: 4,
        timing,
        start_point: 0,
        delay: 0,
        stop_issuing_at: None,
        stretch: None,
        moved,
    }
}

/// Engine 1 and its guest (the receiving node; here engine 2 of 2), as on one host.
fn home_and_guest(trace: &Trace, m: &MovedSettings, model: &mut dyn SimModel) -> Vec<EngineRun> {
    let trace = Arc::new(trace.clone());
    let home = EnginePlan::build(
        Arc::clone(&trace),
        cfg(Some(m.for_engine(1, None)), Timing::Paced),
    )
    .unwrap();
    let guest = EnginePlan::build(
        Arc::clone(&trace),
        cfg(Some(m.for_engine(2, Some(1))), Timing::Recorded),
    )
    .unwrap();
    let mut runs = vec![run_virtual(1, Arc::new(home), model).unwrap()];
    let mut g = run_virtual(2, Arc::new(guest), model).unwrap();
    g.guest_of = Some(1);
    runs.push(g);
    runs
}

/// Ten loads of three reads every 100 ms; each request writes one object that the one after next deletes.
fn trace() -> Trace {
    let mut rows: Vec<(&str, u32, String, i64, i64, u64)> = Vec::new();
    for c in 0..5 {
        rows.push(("PUT", 0, format!("c{c}"), c, c + MS, 4096 * 10));
    }
    for load in 1..=10u32 {
        let t = i64::from(load) * 100 * MS;
        for k in 0..3 {
            rows.push((
                "GET",
                load,
                format!("c{}", (load + k) % 5),
                t + i64::from(k),
                t + 20 * MS,
                4096 * 10,
            ));
        }
        rows.push(("PUT", 0, format!("n{load}"), t + 30 * MS, t + 35 * MS, 8192));
        if load > 2 {
            rows.push((
                "DELETE",
                0,
                format!("n{}", load - 2),
                t + 40 * MS,
                t + 41 * MS,
                0,
            ));
        }
    }
    let rows: Vec<(&str, u32, &str, i64, i64, u64)> = rows
        .iter()
        .map(|(o, l, n, s, e, b)| (*o, *l, n.as_str(), *s, *e, *b))
        .collect();
    trace_of(&rows)
}

/// Point 2: the totals hold the real traffic: the receiving node's writes, not the home writes kept for consistency.
/// With every load moved, that is as many writes, of as many bytes, as without moves.
#[test]
fn the_totals_count_the_receiving_node_and_not_the_kept_writes() {
    let t = trace();
    let none = home_and_guest(&t, &per_node(0.0001, 0), &mut SimMode::Recorded);
    let none_report = build_report(&none[..1], &settings(None), 0, Ending::default());
    let all = per_node(1.0, 0);
    let runs = home_and_guest(&t, &all, &mut SimMode::Recorded);
    let r = build_report(&runs, &settings(Some(all)), 0, Ending::default());
    let (c, c0) = (&r.overall.counts, &none_report.overall.counts);
    assert_eq!(
        (c.writes, c.write_bytes),
        (c0.writes, c0.write_bytes),
        "{c:?} {c0:?}"
    );
    assert_eq!(c.reads, 0);
    let m = r.moved.unwrap();
    assert!(m.home_writes_kept > 0 && m.home_writes_kept == m.extra_writes);
    // The home engine's own figures leave the kept writes out too.
    let home_writes = runs[0]
        .ops
        .iter()
        .filter(|o| o.kind == OpKind::Write)
        .count() as u64;
    assert_eq!(r.engines[0].counts.writes, home_writes - m.home_writes_kept);
}

/// Writes on the receiving node fail.
struct GuestFails;

impl SimModel for GuestFails {
    fn outcome(&mut self, ctx: &SimContext<'_>) -> SimOutcome {
        let row = ctx.plan.row(ctx.op);
        let guest = ctx
            .plan
            .cfg
            .moved
            .is_some_and(|m| m.role == MovedRole::Guest);
        SimOutcome {
            duration: row.end - row.start,
            error: guest.then(|| "refused".to_string()),
        }
    }
}

/// Point 1: failures on the receiving node count.
#[test]
fn failures_on_the_receiving_node_count() {
    let all = per_node(1.0, 0);
    let runs = home_and_guest(&trace(), &all, &mut GuestFails);
    let failed = runs[1].ops.iter().filter(|o| o.error.is_some()).count() as u64;
    assert!(failed > 0);
    let r = build_report(&runs, &settings(Some(all)), 0, Ending::default());
    assert_eq!(r.failures_total, failed);
    assert_eq!(r.overall.counts.failures, failed);
}

/// Point 3: a recompute stalls the whole engine: a load and a write due during it wait until it is over.
#[test]
fn a_recompute_stalls_the_engine() {
    // Load 1 (recomputed) at 0; load 2 overlaps it (starts 10 ms after it); a write 5 ms after load 1's start.
    let t = trace_of(&[
        ("PUT", 0, "a", -3 * MS, -2 * MS, 4096 * 100),
        ("GET", 1, "a", 0, 20 * MS, 4096 * 100),
        ("GET", 2, "a", 10 * MS, 30 * MS, 4096 * 100),
        ("PUT", 0, "w", 5 * MS, 6 * MS, 4096),
    ]);
    let m = per_node(0.5, seed_moving(1, 2));
    let home =
        EnginePlan::build(Arc::new(t), cfg(Some(m.for_engine(1, None)), Timing::Paced)).unwrap();
    let r = run_virtual(1, Arc::new(home), &mut SimMode::Recorded).unwrap();
    let start = |n: u32| r.loads.iter().find(|l| l.number == n).unwrap().start_ns;
    let recomputed = start(1) + (4096.0 * 100.0 * NS_PER_BYTE) as i64;
    assert!(
        start(2) >= recomputed,
        "load 2 began at {} during the recompute to {recomputed}",
        start(2)
    );
    // Writes and deletes run in the background, in the server, not on the GPU: they are not held.
    let w = r
        .ops
        .iter()
        .find(|o| o.kind == OpKind::Write && o.bytes == 4096)
        .unwrap();
    assert!(
        w.start_ns < recomputed,
        "the write was held until {} by the recompute",
        w.start_ns
    );
}

/// Point 3: a read that becomes free to start during a recompute (its object's earlier write ends) waits until the
/// recompute is over.
#[test]
fn a_read_freed_during_a_recompute_waits_for_it() {
    // Load 1 reads "b", whose write ends at 30 ms; load 2 (recomputed) begins at 10 ms and stalls the engine to 110 ms.
    let t = trace_of(&[
        ("PUT", 0, "a", 0, MS, 4096 * 100),
        ("PUT", 0, "b", MS, 30 * MS, 4096),
        ("GET", 1, "b", 2 * MS, 40 * MS, 4096),
        ("GET", 2, "a", 10 * MS, 20 * MS, 4096 * 100),
    ]);
    let m = per_node(0.5, seed_moving(2, 1));
    let home =
        EnginePlan::build(Arc::new(t), cfg(Some(m.for_engine(1, None)), Timing::Paced)).unwrap();
    let r = run_virtual(1, Arc::new(home), &mut SimMode::Recorded).unwrap();
    let load2 = r.loads.iter().find(|l| l.number == 2).unwrap();
    let recomputed = load2.start_ns + load2.recompute_ns;
    let read = r.ops.iter().find(|o| o.kind == OpKind::Read).unwrap();
    assert!(
        load2.recompute_ns > 0 && read.start_ns >= recomputed,
        "the read began at {} during the recompute to {recomputed}",
        read.start_ns
    );
}

/// Home writes kept for consistency fail.
struct KeptFails;

impl SimModel for KeptFails {
    fn outcome(&mut self, ctx: &SimContext<'_>) -> SimOutcome {
        let row = ctx.plan.row(ctx.op);
        let kept = ctx
            .plan
            .cfg
            .moved
            .is_some_and(|m| m.role != MovedRole::Guest)
            && ctx.plan.is_of_moved(ctx.op);
        SimOutcome {
            duration: row.end - row.start,
            error: kept.then(|| "refused".to_string()),
        }
    }
}

/// Point 1 of the second review: failures of the writes kept for consistency are not failures of the real traffic;
/// they have their own line.
#[test]
fn failures_of_kept_writes_are_apart() {
    let all = per_node(1.0, 0);
    let runs = home_and_guest(&trace(), &all, &mut KeptFails);
    let failed = runs[0].ops.iter().filter(|o| o.error.is_some()).count() as u64;
    assert!(failed > 0);
    let r = build_report(&runs, &settings(Some(all)), 0, Ending::default());
    assert_eq!((r.failures_total, r.overall.counts.failures), (0, 0));
    assert_eq!(r.moved.unwrap().home_writes_kept_failed, failed);
}

/// Point 4: a write belongs to the request of the latest load boundary before it, start or end, as for paced timing. With
/// load A (0 to 50 ms) moved and load B (10 to 20 ms, overlapping A) not, a write at 60 ms follows A's end: A's request.
/// A write after a load that began before the starting point (and is left out) belongs to no moved request.
#[test]
fn a_write_belongs_to_the_latest_load_boundary() {
    // Times after the trace's first row; the engine starts at 3 ms, so load 9 (at 2 ms) is left out.
    let t = trace_of(&[
        ("PUT", 0, "a", 0, MS, 8192),
        ("GET", 9, "a", 2 * MS, 5 * MS, 8192),
        ("PUT", 0, "x", 6 * MS, 7 * MS, 8192),
        ("GET", 1, "a", 8 * MS, 50 * MS, 8192),
        ("GET", 2, "a", 12 * MS, 20 * MS, 8192),
        ("PUT", 0, "y", 60 * MS, 61 * MS, 8192),
    ]);
    let m = per_node(0.5, seed_moving(1, 2));
    let mut c = cfg(Some(m.for_engine(1, None)), Timing::Paced);
    c.start_point = 3 * MS;
    let plan = EnginePlan::build(Arc::new(t), c).unwrap();
    let write = |name: &str| {
        (0..plan.total_ops() as u32)
            .find(|&p| plan.trace.object_name(plan.row(p).object) == name)
            .unwrap()
    };
    assert!(
        !plan.is_of_moved(write("x")),
        "after the left-out load 9 only"
    );
    assert!(
        plan.is_of_moved(write("y")),
        "after the end of moved load 1"
    );
}

/// Point 5: the moved counts cover the measured loads only, all the same set; the recompute time is that of the formula.
#[test]
fn the_moved_counts_cover_the_measured_loads() {
    let t = trace();
    let m = per_node(0.5, 3);
    let runs = home_and_guest(&t, &m, &mut SimMode::Recorded);
    let mut s = settings(Some(m));
    s.warmup_ns = 300 * MS; // the first loads are not measured
    let r = build_report(&runs, &s, 0, Ending::default());
    let measured: Vec<_> = r.engines[0].measured_loads.iter().map(|l| l.load).collect();
    let moved: Vec<_> = runs[0]
        .loads
        .iter()
        .filter(|l| l.moved && measured.contains(&l.number))
        .collect();
    let mr = r.moved.unwrap();
    assert!(
        !moved.is_empty()
            && runs[0]
                .loads
                .iter()
                .any(|l| l.moved && !measured.contains(&l.number))
    );
    assert_eq!(mr.loads, moved.len() as u64);
    assert_eq!(
        mr.reads_not_issued,
        moved.iter().map(|l| u64::from(l.reads)).sum::<u64>()
    );
    assert_eq!(
        mr.bytes_not_read,
        moved.iter().map(|l| l.bytes).sum::<u64>()
    );
    let formula: i64 = moved
        .iter()
        .map(|l| (l.bytes as f64 * NS_PER_BYTE).round() as i64)
        .sum();
    assert_eq!(mr.recompute_ns, formula);
    assert_eq!(mr.extra_writes, mr.home_writes_kept);
}

/// Point 5: a moved load that also waits for an earlier write to the object it would read takes longer than its
/// recompute; the report gives the recompute time of the formula and the wait apart.
#[test]
fn a_wait_on_an_earlier_write_is_not_recompute_time() {
    // The write of "a" ends 300 ms after the load begins; the recompute takes 100 ms.
    let t = trace_of(&[
        ("PUT", 0, "a", 0, 310 * MS, 4096 * 100),
        ("GET", 1, "a", 10 * MS, 20 * MS, 4096 * 100),
    ]);
    let m = per_node(1.0, 0);
    let home =
        EnginePlan::build(Arc::new(t), cfg(Some(m.for_engine(1, None)), Timing::Paced)).unwrap();
    let r = run_virtual(1, Arc::new(home), &mut SimMode::Recorded).unwrap();
    let report = build_report(
        std::slice::from_ref(&r),
        &settings(Some(m)),
        0,
        Ending::default(),
    );
    let mr = report.moved.unwrap();
    assert_eq!(mr.loads, 1);
    assert_eq!(mr.recompute_ns, 100 * MS);
    assert_eq!(mr.recompute_wait_ns, 200 * MS);
}
