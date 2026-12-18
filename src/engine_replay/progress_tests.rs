//! Progress of an engine replay while it runs (B-001, see `super::progress`).

use super::core::{CoreConfig, EngineCore, EnginePlan, StartOp, Timing};
use super::progress::{lines, EngineProgress, Limit, Progress};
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

fn engine(done: u64, behind_s: i64, elapsed_s: i64, limit: Option<Limit>) -> EngineProgress {
    EngineProgress {
        engine: 2,
        done,
        planned: 1000,
        behind_ns: behind_s * SEC,
        elapsed_ns: elapsed_s * SEC,
        limit,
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

#[test]
fn a_line_for_each_engine_with_its_share_done_and_how_far_behind() {
    let p = Progress {
        at_ns: 720 * SEC,
        engines: vec![engine(382, 152, 720, None)],
    };
    let text = lines(&p).join("\n");
    assert!(
        text.contains("engine 0002: 38.2 % of its operations done, 152.0 s behind the recording"),
        "{text}"
    );
    assert!(!text.contains("WARNING"), "{text}");
}

/// 10 minutes in and 5 behind, it goes at half the recorded speed: the stretch would end at 30 minutes, within the 45
/// allowed. 7.5 minutes behind, at a quarter: 60 minutes, past the limit.
#[test]
fn an_engine_projected_to_miss_its_limit_is_named() {
    let on_time = engine(400, 300, 600, Some(limit()));
    assert_eq!(on_time.projected_end_ns(), Some(1800 * SEC));
    let p = Progress {
        at_ns: 600 * SEC,
        engines: vec![on_time],
    };
    assert!(!lines(&p).join("\n").contains("WARNING"));
    let late = engine(200, 450, 600, Some(limit()));
    assert_eq!(late.projected_end_ns(), Some(3600 * SEC));
    let text = lines(&Progress {
        at_ns: 600 * SEC,
        engines: vec![late],
    })
    .join("\n");
    assert!(
        text.contains(
            "WARNING: engine 0002 is projected to come to the end of its stretch after 60.0 min, past its limit of 45.0 min"
        ),
        "{text}"
    );
    // No progress at all: it never comes to the end.
    let stuck = engine(0, 600, 600, Some(limit()));
    assert_eq!(stuck.projected_end_ns(), None);
    let text = lines(&Progress {
        at_ns: 600 * SEC,
        engines: vec![stuck],
    })
    .join("\n");
    assert!(
        text.contains("WARNING: engine 0002 has made no progress"),
        "{text}"
    );
}
