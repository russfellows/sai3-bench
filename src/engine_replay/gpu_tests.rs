//! One engine on several GPUs: tests 8 and 10 of the design (see `Trace::split_for_gpus`).

use super::core::{CoreConfig, EnginePlan, Timing};
use super::report::{build_report, Ending, ReportSettings};
use super::trace::test_support::trace_of;
use super::trace::{OpKind, Trace};
use super::virtual_driver::{run_virtual, SimContext, SimMode, SimModel, SimOutcome};
use super::EngineRun;
use std::sync::Arc;

const MIB: u64 = 1 << 20;
const MS: i64 = 1_000_000;

/// Twenty loads of three reads every 100 ms; each request writes a new object; the one after next deletes it.
fn trace() -> Trace {
    let mut rows: Vec<(&str, u32, String, i64, i64, u64)> = Vec::new();
    for c in 0..5 {
        rows.push(("PUT", 0, format!("c{c}"), c, c + MS, 3 * MIB));
    }
    for load in 1..=20u32 {
        let t = i64::from(load) * 100 * MS;
        for k in 0..3 {
            rows.push((
                "GET",
                load,
                format!("c{}", (load + k) % 5),
                t + i64::from(k),
                t + 20 * MS,
                3 * MIB,
            ));
        }
        rows.push((
            "PUT",
            0,
            format!("n{load}"),
            t + 30 * MS,
            t + 35 * MS,
            2 * MIB + 12_345,
        ));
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

fn run(trace: &Trace, parts: u32, model: &mut dyn SimModel) -> EngineRun {
    let split = Arc::new(trace.split_for_gpus(parts).unwrap());
    let cfg = CoreConfig {
        reads: 4,
        writes: 4,
        timing: Timing::Paced,
        start_point: 0,
        delay: 0,
        stop_issuing_at: None,
        stretch: None,
        moved: None,
    };
    run_virtual(1, Arc::new(EnginePlan::build(split, cfg).unwrap()), model).unwrap()
}

fn settings(parts: u32) -> ReportSettings {
    ReportSettings {
        warmup_ns: 0,
        duration_ns: None,
        large_load_reads: 100,
        slow_load_secs: vec![],
        backlog_sample_ns: 1_000_000_000,
        stretch: None,
        moved: None,
        gpus_per_engine: parts,
        store_ranks: None,
        parts_per_object: parts,
        score: None,
    }
}

/// Test 8: every recorded operation becomes one per GPU on its own part; the parts add up to the recorded bytes; a load
/// ends with its last part; a delete removes every part; each GPU has its own reads at once.
#[test]
fn four_gpus_do_the_recorded_work_in_parts() {
    let t = trace();
    let r = run(&t, 4, &mut SimMode::Recorded);
    assert_eq!(r.ops.len(), t.rows.len() * 4);
    for row in &t.rows {
        let parts: Vec<_> = r.ops.iter().filter(|o| o.idx == row.idx).collect();
        assert_eq!(parts.len(), 4, "row {}", row.idx);
        let mut gpus: Vec<u8> = parts.iter().map(|o| o.gpu).collect();
        gpus.sort();
        assert_eq!(gpus, vec![0, 1, 2, 3]);
        assert_eq!(
            parts.iter().map(|o| o.bytes).sum::<u64>(),
            row.bytes,
            "row {}",
            row.idx
        );
    }
    for l in &r.loads {
        let last = r
            .ops
            .iter()
            .filter(|o| o.kind == OpKind::Read && o.load == l.number)
            .map(|o| o.end_ns)
            .max();
        assert_eq!(l.end_ns, last, "load {}", l.number);
        assert_eq!(l.reads, 12);
    }
    let deletes = r.ops.iter().filter(|o| o.kind == OpKind::Delete).count();
    assert_eq!(
        deletes,
        t.rows.iter().filter(|x| x.kind == OpKind::Delete).count() * 4
    );
    let report = build_report(std::slice::from_ref(&r), &settings(4), 0, Ending::default());
    let g = report.gpus.expect("the GPU section");
    // Three reads per load, one per GPU at a time each: 3 per GPU, 12 per engine
    assert_eq!((g.most_reads_per_gpu, g.most_reads_per_engine), (3, 12));
    assert_eq!(
        g.read_start_spread.max_ns,
        Some(0),
        "all GPUs' reads are due together"
    );
}

/// One GPU, or the cache stored once: exactly today's replay.
#[test]
fn one_part_is_the_replay_of_before() {
    let t = trace();
    let before = run(&t, 1, &mut SimMode::Recorded);
    let report = build_report(
        std::slice::from_ref(&before),
        &settings(1),
        0,
        Ending::default(),
    );
    assert!(report.gpus.is_none());
    assert!(before.ops.iter().all(|o| o.gpu == 0));
    assert_eq!(super::cli::parts_per_object(Some(4), Some(1)).unwrap(), 1);
    assert_eq!(super::cli::parts_per_object(Some(4), Some(4)).unwrap(), 4);
    assert!(super::cli::parts_per_object(Some(4), Some(2)).is_err());
    assert!(super::cli::parts_per_object(Some(3), None).is_err());
}

/// GPU 3 reads three times slower.
struct SlowGpu;

impl SimModel for SlowGpu {
    fn outcome(&mut self, ctx: &SimContext<'_>) -> SimOutcome {
        let row = ctx.plan.row(ctx.op);
        let slow = if row.gpu == 3 && row.kind == OpKind::Read {
            3
        } else {
            1
        };
        SimOutcome {
            duration: (row.end - row.start) * slow,
            error: None,
        }
    }
}

/// Test 10: a slow GPU is named as the slowest, and the engine's loads end with it.
#[test]
fn a_slow_gpu_is_named_and_holds_up_the_loads() {
    let r = run(&trace(), 4, &mut SlowGpu);
    for l in &r.loads {
        let gpu3 = r
            .ops
            .iter()
            .filter(|o| o.kind == OpKind::Read && o.load == l.number && o.gpu == 3)
            .map(|o| o.end_ns)
            .max();
        assert_eq!(l.end_ns, gpu3, "load {}", l.number);
    }
    let g = build_report(std::slice::from_ref(&r), &settings(4), 0, Ending::default())
        .gpus
        .unwrap();
    assert_eq!(g.slowest.len(), 1);
    assert_eq!((g.slowest[0].gpu, g.slowest[0].share), (3, 1.0));
    assert_eq!(g.last_to_finish[3], 1.0);
    assert!(
        g.read_end_spread.p50_ns.unwrap() >= 30 * MS,
        "{:?}",
        g.read_end_spread
    );
}

/// A large load is one of more than so many recorded chunks, not parts.
#[test]
fn a_large_load_counts_chunks() {
    let r = run(&trace(), 4, &mut SimMode::Recorded);
    let mut s = settings(4);
    s.large_load_reads = 5; // 3 chunks, 12 parts per load
    let report = build_report(std::slice::from_ref(&r), &s, 0, Ending::default());
    assert!(report.overall.loads.all.count > 0);
    assert_eq!(report.overall.loads.large.count, 0);
}

/// The spread of writes covers the writes of the measured loads only.
#[test]
fn write_spreads_cover_the_measured_loads() {
    let r = run(&trace(), 4, &mut SimMode::Recorded);
    let mut s = settings(4);
    s.warmup_ns = 1_050 * MS; // loads 1 to 10 are not measured
    let report = build_report(std::slice::from_ref(&r), &s, 0, Ending::default());
    let measured = report.engines[0].measured_loads.len() as u64;
    assert_eq!(measured, 10);
    let g = report.gpus.unwrap();
    // One write per request, each written by 4 GPUs
    assert_eq!(g.write_start_spread.count, measured);
}

/// The kept writes of moved requests are not in the spreads either.
#[test]
fn write_spreads_leave_out_kept_writes() {
    let t = Arc::new(trace().split_for_gpus(4).unwrap());
    let m = super::moved::MovedSettings::from_options(
        Some(1.0),
        Some(0),
        Some(super::moved::MovedStorage::PerNode),
        Some(1000.0),
        Some(4096),
        None,
        true,
    )
    .unwrap()
    .unwrap();
    let c = CoreConfig {
        reads: 4,
        writes: 4,
        timing: Timing::Paced,
        start_point: 0,
        delay: 0,
        stop_issuing_at: None,
        stretch: None,
        moved: Some(m.for_engine(1, None)),
    };
    let r = run_virtual(
        1,
        Arc::new(EnginePlan::build(t, c).unwrap()),
        &mut SimMode::Recorded,
    )
    .unwrap();
    let mut s = settings(4);
    s.moved = Some(m);
    let g = build_report(std::slice::from_ref(&r), &s, 0, Ending::default())
        .gpus
        .unwrap();
    assert_eq!(g.write_start_spread.count, 0, "every write is a kept write");
}

/// The report header always says how many GPUs and how the cache is stored.
#[test]
fn the_header_names_gpus_and_store_ranks() {
    let r = run(&trace(), 1, &mut SimMode::Recorded);
    let mut s = settings(1);
    s.gpus_per_engine = 4;
    s.store_ranks = Some(1);
    let report = build_report(std::slice::from_ref(&r), &s, 0, Ending::default());
    let text = super::report::render_text(&report);
    assert!(
        text.contains("GPUs per engine: 4, store ranks: 1, parts per object: 1"),
        "{text}"
    );
}
