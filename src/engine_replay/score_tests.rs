//! Scores of an engine replay (see `super::score`), on made-up traces whose values can be worked out by hand.

use super::core::{CoreConfig, EnginePlan, Timing};
use super::moved::{MovedSettings, MovedStorage};
use super::report::{build_report, render_text, Ending, Report, ReportSettings};
use super::score::{unmatched_verdict, Requests, ScoreSettings};
use super::trace::test_support::trace_of;
use super::trace::Trace;
use super::virtual_driver::{run_virtual, SimMode};
use super::EngineRun;
use std::sync::Arc;

const MS: i64 = 1_000_000;
/// 10 tokens at 4096 bytes per token
const CHUNK: u64 = 40_960;

/// Request 1 writes "a" and loads nothing; request 2 loads "a" (10 tokens) and writes "b"; request 3 loads "a" and "b"
/// (20 tokens). Every operation takes 10 ms.
fn trace() -> Trace {
    trace_of(&[
        ("PUT", 0, "a", 0, 10 * MS, CHUNK),
        ("GET", 1, "a", 1000 * MS, 1010 * MS, CHUNK),
        ("PUT", 0, "b", 1020 * MS, 1030 * MS, CHUNK),
        ("GET", 2, "a", 2000 * MS, 2010 * MS, CHUNK),
        ("GET", 2, "b", 2000 * MS, 2010 * MS, CHUNK),
    ])
}

const HEADER: &str = "request\tclient_id\tfirst_op\tloads\tprompt_tokens\tengine_hit_tokens\tstorage_hit_tokens\toutput_tokens\tttft_ns\tgeneration_ns\tround\tcapture\tserver_log\tclient_round\n";

/// The requests of `trace()`, and request 4, open at the end of the recording (no finished round).
fn requests() -> Requests {
    Requests::parse(&format!(
        "{HEADER}\
         1\tclient-001\t0\t-\t1000\t0\t0\t100\t500000000\t1000000000\t0.1\tx\tx\tx\n\
         2\tclient-001\t1\t1\t1010\t0\t10\t100\t300000000\t1000000000\t0.2\tx\tx\tx\n\
         3\tclient-001\t3\t2\t1020\t0\t20\t100\t200000000\t1000000000\t0.3\tx\tx\tx\n\
         4\tclient-001\t-\t-\t500\t0\t0\t-\t-\t-\t-\tx\tx\tx\n"
    ))
    .unwrap()
}

fn scoring(requests: Requests) -> ScoreSettings {
    ScoreSettings {
        requests: Arc::new(requests),
        output_from: None,
        decode_tokens_per_sec: 100.0,
        decode_sessions: Some(1),
        decode_source: Some("made up".into()),
        recompute_tokens_per_sec: 1000.0,
        recompute_source: Some("made up".into()),
        kv_bytes_per_token: 4096,
    }
}

fn settings(score: Option<ScoreSettings>, gpus: u32) -> ReportSettings {
    ReportSettings {
        warmup_ns: 0,
        duration_ns: None,
        large_load_reads: 100,
        slow_load_secs: vec![],
        backlog_sample_ns: 1_000_000_000,
        stretch: None,
        moved: None,
        gpus_per_engine: gpus,
        store_ranks: None,
        parts_per_object: gpus,
        score,
    }
}

fn cfg() -> CoreConfig {
    CoreConfig {
        reads: 4,
        writes: 4,
        timing: Timing::Paced,
        start_point: 0,
        delay: 0,
        stop_issuing_at: None,
        stretch: None,
        moved: None,
    }
}

fn run(trace: Trace, cfg: CoreConfig, mode: &mut SimMode) -> EngineRun {
    run_virtual(
        1,
        Arc::new(EnginePlan::build(Arc::new(trace), cfg).unwrap()),
        mode,
    )
    .unwrap()
}

fn report(r: &EngineRun, s: &ReportSettings) -> Report {
    build_report(std::slice::from_ref(r), s, 0, Ending::default())
}

fn close(a: f64, b: f64) -> bool {
    (a - b).abs() < 1e-9 * b.abs().max(1.0)
}

/// Decode 300 tokens at 100/s: 3 s. Recompute 1000 + 1000 + 1000 tokens at 1000/s: 3 s. Loads: 10 ms each. Without a
/// cache all 3030 prompt tokens are recomputed; with perfect storage the 30 loaded tokens are free.
#[test]
fn scores_worked_out_by_hand() {
    let r = run(trace(), cfg(), &mut SimMode::Recorded);
    let rep = report(&r, &settings(Some(scoring(requests())), 1));
    let sc = rep.score.expect("scored");
    let o = &sc.overall;
    assert_eq!((o.requests, o.output_tokens), (3, 300));
    assert_eq!(o.gpu_time_ns, 6_020 * MS);
    assert!(close(o.tokens_per_sec.unwrap(), 300.0 / 6.02));
    assert!(close(o.no_cache_tokens_per_sec.unwrap(), 300.0 / 6.03));
    assert!(close(o.perfect_tokens_per_sec.unwrap(), 300.0 / 6.0));
    let between = (300.0 / 6.02 - 300.0 / 6.03) / (300.0 / 6.0 - 300.0 / 6.03);
    assert!(close(o.between.unwrap(), between));
    // (30 tokens of recompute avoided, 30 ms, less 20 ms of loads) / 30 ms
    assert!(close(o.gpu_time_saved.unwrap(), 1.0 / 3.0));
    assert_eq!(sc.passes, Some(false));
    assert_eq!((o.recorded_storage_hit_tokens, o.loaded_tokens), (30, 30));
    // Loads as recorded: the recorded times to the first token
    assert_eq!(o.ttft_estimated.max_ns, Some(500 * MS));
    assert_eq!(o.ttft_estimated.count, 3);
    assert_eq!(sc.engines.len(), 1);
    assert_eq!(sc.engines[0].score, *o);
}

/// Loads twice as slow: each request's time to the first token grows by the extra load time, and 40 ms of loads for
/// 30 ms of recompute avoided is worse than no cache.
#[test]
fn slower_loads_add_to_the_first_token_and_can_cost_more_than_recompute() {
    let r = run(trace(), cfg(), &mut SimMode::Scale(2.0));
    let o = report(&r, &settings(Some(scoring(requests())), 1))
        .score
        .unwrap()
        .overall;
    let mut ttft: Vec<i64> = vec![500 * MS, 310 * MS, 210 * MS];
    ttft.sort_unstable();
    assert_eq!(o.ttft_estimated.p50_ns, Some(ttft[1]));
    assert_eq!(o.ttft_estimated.max_ns, Some(500 * MS));
    assert!(close(o.gpu_time_saved.unwrap(), -1.0 / 3.0));
    assert!(o.tokens_per_sec.unwrap() < o.no_cache_tokens_per_sec.unwrap());
}

/// Request 4 has no finished round: it is left out, counted, and at 1 in 4 makes the scores unreliable.
#[test]
fn unmatched_requests_are_counted_and_left_out() {
    let r = run(trace(), cfg(), &mut SimMode::Recorded);
    let sc = report(&r, &settings(Some(scoring(requests())), 1))
        .score
        .unwrap();
    assert_eq!((sc.unmatched, sc.requests_total), (1, 4));
    assert!(sc.unreliable && sc.warning.is_some());
    assert_eq!(unmatched_verdict(1, 200), (None, false));
    assert!(matches!(unmatched_verdict(3, 200), (Some(_), false)));
    assert!(matches!(unmatched_verdict(11, 200), (Some(_), true)));
    assert_eq!(unmatched_verdict(0, 0), (None, false));
}

/// Another run's output tokens, matched by worker and round: rounds 0.1 and 0.2 have 50 each there, round 0.3 none.
#[test]
fn output_tokens_from_another_run_by_round() {
    let other = Requests::parse(&format!(
        "{HEADER}\
         7\tclient-002\t0\t-\t1000\t0\t0\t50\t1\t1\t0.1\tx\tx\tx\n\
         9\tclient-001\t5\t-\t1010\t0\t0\t50\t1\t1\t0.2\tx\tx\tx\n"
    ))
    .unwrap();
    let mut s = scoring(requests());
    s.requests = Arc::new(requests().with_output_from(&other));
    let r = run(trace(), cfg(), &mut SimMode::Recorded);
    let sc = report(&r, &settings(Some(s), 1)).score.unwrap();
    assert_eq!((sc.overall.requests, sc.overall.output_tokens), (2, 100));
    assert_eq!(sc.unmatched, 2);
}

/// Every load moved to a node without the data (per-node storage): it is recomputed, saves nothing, and the engine's
/// GPU time is that of no cache.
#[test]
fn moved_loads_on_per_node_storage_save_nothing() {
    let m = MovedSettings::from_options(
        Some(1.0),
        Some(0),
        Some(MovedStorage::PerNode),
        Some(1000.0),
        Some(4096),
        None,
        true,
    )
    .unwrap()
    .unwrap();
    let mut c = cfg();
    c.moved = Some(m.for_engine(1, None));
    let r = run(trace(), c, &mut SimMode::Recorded);
    let mut s = settings(Some(scoring(requests())), 1);
    s.moved = Some(m);
    let o = report(&r, &s).score.unwrap().overall;
    assert!(close(o.gpu_time_saved.unwrap(), 0.0));
    // Perfect storage would still have provided all 30 tokens
    assert!(close(o.perfect_tokens_per_sec.unwrap(), 300.0 / 6.0));
    assert_eq!(o.loaded_tokens, 0);
    assert!(close(
        o.tokens_per_sec.unwrap(),
        o.no_cache_tokens_per_sec.unwrap()
    ));
    // The recompute replaces the recorded load: 10 ms of load become 10 ms (10 tokens) and 20 ms (20 tokens) of
    // recompute, so request 2 keeps 300 ms and request 3 has 210 ms.
    assert_eq!(o.ttft_estimated.p50_ns, Some(300 * MS));
}

/// One engine on 4 GPUs: the loaded tokens are those of the whole chunks, and each GPU has a quarter of the output.
#[test]
fn four_gpus_load_the_same_tokens() {
    let r = run(
        trace().split_for_gpus(4).unwrap(),
        cfg(),
        &mut SimMode::Recorded,
    );
    let o = report(&r, &settings(Some(scoring(requests())), 4))
        .score
        .unwrap()
        .overall;
    assert_eq!(o.loaded_tokens, 30);
    assert!(close(
        o.tokens_per_sec_per_gpu.unwrap(),
        o.tokens_per_sec.unwrap() / 4.0
    ));
}

/// A request without loads counts when its first operation is measured: request 1 writes in the warm-up.
#[test]
fn a_request_without_loads_counts_by_its_first_operation() {
    let r = run(trace(), cfg(), &mut SimMode::Recorded);
    let mut s = settings(Some(scoring(requests())), 1);
    s.warmup_ns = 500 * MS;
    let o = report(&r, &s).score.unwrap().overall;
    assert_eq!((o.requests, o.output_tokens), (2, 200));
}

/// The text says what the scores rest on and how far they hold.
#[test]
fn the_text_names_the_speeds_sessions_and_limits() {
    let r = run(trace(), cfg(), &mut SimMode::Recorded);
    let text = render_text(&report(&r, &settings(Some(scoring(requests())), 1)));
    for words in [
        "Scores",
        "output tokens per second",
        "GPU time saved",
        "provisional pass mark 90 %",
        "decode 100 tokens/s at 1 sessions (made up)",
        "recompute 1000 tokens/s (made up)",
        "another number of sessions needs its own decode speed",
        "UNRELIABLE",
        "only while storage keeps up",
    ] {
        assert!(text.contains(words), "missing {words:?} in\n{text}");
    }
}

#[test]
fn a_requests_file_needs_its_columns() {
    assert!(Requests::parse("request\tloads\n1\t-\n").is_err());
    assert!(Requests::parse(&format!(
        "{HEADER}1\tc\t0\tx\t1\t0\t0\t1\t1\t1\t0.1\tx\tx\tx\n"
    ))
    .is_err());
    let r = requests();
    assert_eq!(r.rows[2].loads, vec![2]);
    assert_eq!((r.rows[3].output_tokens, r.rows[3].first_op), (None, None));
    assert_eq!(r.clients(), 1);
}

/// The scores need both speeds and the bytes per token; the requests file is next to the trace unless named.
#[test]
fn the_scores_need_their_speeds_and_the_requests_file() {
    use super::cli::{default_requests_path, report_settings, EngineReplayArgs};
    let dir = tempfile::tempdir().unwrap();
    let trace = dir.path().join("t.tsv.zst");
    assert_eq!(
        default_requests_path(&trace),
        dir.path().join("t.requests.tsv")
    );
    assert_eq!(
        default_requests_path(&dir.path().join("u.tsv")),
        dir.path().join("u.requests.tsv")
    );
    let mut args = EngineReplayArgs {
        decode_tokens_per_sec: Some(100.0),
        ..Default::default()
    };
    assert!(
        report_settings(&args, &trace).is_err(),
        "no recompute speed"
    );
    args.recompute_tokens_per_sec = Some(1000.0);
    args.kv_bytes_per_token = Some(4096);
    assert!(report_settings(&args, &trace).is_err(), "no requests file");
    std::fs::write(
        dir.path().join("t.requests.tsv"),
        format!("{HEADER}1\tclient-001\t0\t-\t1000\t0\t0\t100\t1\t1\t0.1\tx\tx\tx\n"),
    )
    .unwrap();
    let s = report_settings(&args, &trace).unwrap().score.unwrap();
    assert_eq!((s.requests.rows.len(), s.decode_tokens_per_sec), (1, 100.0));
    let lone = EngineReplayArgs {
        requests: Some(dir.path().join("t.requests.tsv")),
        ..Default::default()
    };
    assert!(
        report_settings(&lone, &trace).is_err(),
        "a requests file without the scores"
    );
    assert!(report_settings(&EngineReplayArgs::default(), &trace)
        .unwrap()
        .score
        .is_none());
}

/// On several hosts each engine is scored on its own and the whole run is the sum: the merged report gives the scores of
/// one host, and each host its own engines' sum.
#[test]
fn hosts_give_the_scores_of_one_host() {
    use super::multi::{merge, HostResult};
    let runs: Vec<EngineRun> = (1..=4)
        .map(|e| {
            let plan = EnginePlan::build(Arc::new(trace()), cfg()).unwrap();
            run_virtual(
                e,
                Arc::new(plan),
                &mut SimMode::Scale(1.0 + f64::from(e) / 4.0),
            )
            .unwrap()
        })
        .collect();
    let s = settings(Some(scoring(requests())), 1);
    let one = build_report(&runs, &s, 0, Ending::default()).score.unwrap();
    let host = |agent: &str, part: &[EngineRun]| HostResult {
        agent: agent.into(),
        first_engine: part[0].engine,
        last_engine: part[part.len() - 1].engine,
        runs: part.to_vec(),
        error: None,
        direct_io: None,
        cannot_keep_up: None,
        started_at_ns: None,
        skipped_rows: 0,
        clock_offset_ns: None,
        clock_uncertainty_ns: None,
    };
    let merged = merge(vec![host("b", &runs[2..]), host("a", &runs[..2])], &[], &s)
        .score
        .unwrap();
    assert_eq!(merged.overall, one.overall);
    assert_eq!(merged.engines, one.engines);
    assert_eq!(merged.hosts.len(), 2);
    assert_eq!(merged.hosts[0].agent, "a");
    assert_eq!(
        merged.hosts[0].score.requests + merged.hosts[1].score.requests,
        one.overall.requests
    );
    assert_eq!(
        merged.hosts[1].score.gpu_time_ns,
        one.engines[2].score.gpu_time_ns + one.engines[3].score.gpu_time_ns
    );
}
