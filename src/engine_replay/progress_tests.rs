//! Progress of an engine replay while it runs (B-001, see `super::progress`).

use super::core::{CoreConfig, EngineCore, EnginePlan, StartOp, Timing};
use super::progress::{lines, project, EngineProgress, Limit, Progress, Projection};
use super::trace::test_support::trace_of;
use std::sync::Arc;

const MS: i64 = 1_000_000;
const SEC: i64 = 1_000_000_000;

fn plan() -> Arc<EnginePlan> {
    let t = trace_of(&[
        ("PUT", 0, "a", 0, 10 * MS, 4096),
        ("GET", 1, "a", 1000 * MS, 1010 * MS, 4096),
        ("GET", 2, "a", 2000 * MS, 2010 * MS, 4096),
    ]);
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
    Arc::new(EnginePlan::build(Arc::new(t), cfg).unwrap())
}

/// An engine whose load does not end falls behind the recording as time goes on, although no load starts late: the
/// next load is overdue from its recorded start on.
#[test]
fn an_engine_waiting_for_a_load_falls_behind() {
    let mut core = EngineCore::new(plan());
    let mut out: Vec<StartOp> = Vec::new();
    core.advance(0, &mut out);
    let put = out[0].op;
    core.completed(put, 10 * MS);
    out.clear();
    core.advance(1000 * MS, &mut out);
    assert_eq!(out.len(), 1, "load 1 began");
    // Load 1 never ends.
    assert_eq!(core.behind_ns(1500 * MS), 0);
    assert_eq!(core.behind_ns(2600 * MS), 600 * MS);
    // It ends at 2700 ms: load 2 begins 990 ms later, at 3690 ms instead of 2000 ms.
    core.completed(out[0].op, 2700 * MS);
    out.clear();
    core.advance(2700 * MS, &mut out);
    assert_eq!(core.behind_ns(2800 * MS), 1690 * MS);
}

fn engine(engine: u32, done: u64, behind_s: i64, projection: Projection) -> EngineProgress {
    EngineProgress {
        engine,
        done,
        planned: 1000,
        behind_ns: behind_s * SEC,
        elapsed_ns: 600 * SEC,
        finished: false,
        limit: Some(limit()),
        projection,
    }
}

/// A stretch of 15 minutes, given up after 3 times that
fn limit() -> Limit {
    Limit {
        stretch_end_ns: 900 * SEC,
        limit_ns: 2700 * SEC,
        max_slowdown: 3.0,
    }
}

/// One line per engine; a finished engine says "done"; a warning follows its own engine's line.
#[test]
fn a_line_for_each_engine_and_its_warning_next_to_it() {
    let p = Progress {
        at_ns: 720 * SEC,
        engines: vec![
            engine(1, 200, 450, Projection::Ends(3600 * SEC)),
            engine(2, 382, 152, Projection::Ends(1800 * SEC)),
            EngineProgress {
                finished: true,
                ..engine(3, 1000, 0, Projection::Reached)
            },
            engine(4, 0, 600, Projection::NoProgress),
        ],
    };
    let l = lines(&p);
    assert_eq!(l[0], "progress after 12.0 min");
    assert!(
        l[1].starts_with(
            "  engine 0001: 20.0 % of its operations done, 450.0 s behind the recording"
        ),
        "{l:?}"
    );
    assert!(
        l[2].starts_with("  WARNING: engine 0001 is projected to come to the end of its stretch after 60.0 min, past its limit of 45.0 min"),
        "{l:?}"
    );
    assert!(
        l[3].starts_with("  engine 0002: 38.2 % of its operations done, 152.0 s behind"),
        "{l:?}"
    );
    assert_eq!(l[4], "  engine 0003: done");
    assert!(
        l[6].starts_with("  WARNING: engine 0004 has made no progress in the recording"),
        "{l:?}"
    );
    assert_eq!(l.len(), 7, "{l:?}");
}

/// The projection follows the pace of the last few samples, not the whole run: an engine that was 7.5 minutes behind
/// but now keeps pace with the recording ends in time; one that stopped moving makes no progress.
#[test]
fn the_projection_follows_the_recent_pace() {
    let m = |e: i64, b: i64| (e * SEC, b * SEC);
    // From the start it would be late (210 s of recording in 660 s); over the last minute it kept pace.
    assert_eq!(
        project(&[m(600, 450), m(660, 450)], &limit()),
        Projection::Ends(1350 * SEC)
    );
    // One sample: the pace since the start
    assert_eq!(
        project(&[m(600, 300)], &limit()),
        Projection::Ends(1800 * SEC)
    );
    assert_eq!(
        project(&[m(600, 450), m(660, 510)], &limit()),
        Projection::NoProgress
    );
    assert_eq!(
        project(&[m(600, 0), m(1000, 0)], &limit()),
        Projection::Reached
    );
}

/// Each part of the lateness on its own: the last load's delay, an overdue next load, an operation under way past its
/// recorded end (a write that hangs delays no load, but the engine is behind all the same).
#[test]
fn the_lateness_has_three_parts() {
    use super::progress::EngineState;
    let s = |last: i64, next: Option<i64>, running: Option<i64>| EngineState {
        last_delay_ns: last * MS,
        next_load_rec_start_ns: next.map(|t| t * MS),
        oldest_running_end_ns: running.map(|t| t * MS),
        ..EngineState::default()
    };
    let now = 3000 * MS;
    assert_eq!(s(100, None, None).behind_ns(now), 100 * MS);
    assert_eq!(s(100, Some(2500), None).behind_ns(now), 500 * MS);
    assert_eq!(s(100, Some(2500), Some(1000)).behind_ns(now), 2000 * MS);
    assert_eq!(s(0, Some(4000), Some(3500)).behind_ns(now), 0);
}
