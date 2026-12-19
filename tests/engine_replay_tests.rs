//! Engine replay on real storage (`file://` and `direct://` under the build's target directory).
//! The traces are made up.

use sai3_bench::engine_replay::check_complete;
use sai3_bench::engine_replay::core::Timing;
use sai3_bench::engine_replay::real_driver::{
    engine_folder, run_real, verify_start_state, EngineSetup, RealParams, Threads,
};
use sai3_bench::engine_replay::report::ReplayLog;
use sai3_bench::engine_replay::start::StartRange;
use sai3_bench::engine_replay::store::{EngineStore, MemoryStore, S3dlioStore};
use sai3_bench::engine_replay::trace::{
    load_trace, objects_present_at, OpKind, Trace, TraceOptions,
};
use sai3_bench::engine_replay::Stretch;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

const SEC: i64 = 1_000_000_000;
const MS: i64 = 1_000_000;

fn scratch() -> tempfile::TempDir {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("target/test-tmp");
    std::fs::create_dir_all(&root).unwrap();
    tempfile::Builder::new().tempdir_in(root).unwrap()
}

/// Write a trace file from rows `(op, thread, object, start_ns, end_ns, bytes)`.
fn write_trace(path: &Path, rows: &[(&str, u32, &str, i64, i64, u64)]) {
    let base = chrono::DateTime::parse_from_rfc3339("2030-01-01T00:00:00Z").unwrap();
    let mut text = String::from(
        "idx\tthread\top\tclient_id\tn_objects\tbytes\tendpoint\tfile\terror\tstart\tfirst_byte\tend\tduration_ns\n",
    );
    for (i, (op, thread, object, s, e, bytes)) in rows.iter().enumerate() {
        let st = base + chrono::Duration::nanoseconds(*s);
        let en = base + chrono::Duration::nanoseconds(*e);
        text.push_str(&format!(
            "{i}\t{thread}\t{op}\tc\t1\t{bytes}\tfile://\t{object}\t\t{}\t\t{}\t{}\n",
            st.to_rfc3339_opts(chrono::SecondsFormat::Nanos, true),
            en.to_rfc3339_opts(chrono::SecondsFormat::Nanos, true),
            e - s
        ));
    }
    std::fs::write(path, text).unwrap();
}

fn trace(path: &Path) -> Arc<Trace> {
    Arc::new(
        load_trace(
            path,
            TraceOptions {
                continue_on_error: false,
                require_load_numbers: true,
            },
        )
        .unwrap(),
    )
}

/// Make the objects present at each engine's starting point exist, with their sizes (what a
/// prefill does), by plain file writes.
fn make_start_state(t: &Trace, root: &Path, engines: &[EngineSetup]) {
    for e in engines {
        let folder = root.join(format!("engine-{:04}", e.number));
        std::fs::create_dir_all(&folder).unwrap();
        for o in objects_present_at(t, e.start_point_ns) {
            std::fs::write(folder.join(&o.name), vec![7u8; o.bytes as usize]).unwrap();
        }
    }
}

fn params(t: &Arc<Trace>, engines: &[EngineSetup], target: &str, timing: Timing) -> RealParams {
    RealParams {
        trace: Arc::clone(t),
        engines: engines.to_vec(),
        timing,
        reads: 4,
        writes: 4,
        writes_ahead: 64,
        stop_issuing_at: None,
        stretch: None,
        target: target.to_string(),
        continue_on_error: false,
        log: None,
        interrupt: None,
        link: None,
        start: None,
        moved: None,
        progress_every: None,
        op_limit: None,
    }
}

fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(4)
        .enable_all()
        .build()
        .unwrap()
}

/// A trace of three minutes: objects written early, loads of reads at 61 s and 121 s, writes and
/// deletes among them.
fn three_minute_trace(path: &Path, sizes: [u64; 3]) {
    write_trace(
        path,
        &[
            ("PUT", 0, "a", 0, 2 * MS, sizes[0]),
            ("PUT", 0, "b", 10 * MS, 12 * MS, sizes[1]),
            ("PUT", 0, "gone", 20 * MS, 22 * MS, sizes[2]),
            // minute 1
            ("GET", 1, "a", 61 * SEC, 61 * SEC + 3 * MS, sizes[0]),
            ("GET", 1, "b", 61 * SEC, 61 * SEC + 4 * MS, sizes[1]),
            (
                "PUT",
                0,
                "c",
                61 * SEC + 6 * MS,
                61 * SEC + 8 * MS,
                sizes[0],
            ),
            (
                "DELETE",
                0,
                "gone",
                61 * SEC + 9 * MS,
                61 * SEC + 10 * MS,
                0,
            ),
            (
                "GET",
                2,
                "a",
                61 * SEC + 50 * MS,
                61 * SEC + 52 * MS,
                sizes[0],
            ),
            // minute 2
            ("GET", 3, "c", 121 * SEC, 121 * SEC + 3 * MS, sizes[0]),
            (
                "PUT",
                0,
                "b",
                121 * SEC + 5 * MS,
                121 * SEC + 8 * MS,
                sizes[2],
            ),
            (
                "GET",
                4,
                "b",
                121 * SEC + 30 * MS,
                121 * SEC + 33 * MS,
                sizes[2],
            ),
            (
                "DELETE",
                0,
                "a",
                121 * SEC + 40 * MS,
                121 * SEC + 41 * MS,
                0,
            ),
        ],
    );
}

fn list_dir(folder: &Path) -> Vec<(String, u64)> {
    let mut v: Vec<(String, u64)> = std::fs::read_dir(folder)
        .map(|rd| {
            rd.map(|e| {
                let e = e.unwrap();
                (
                    e.file_name().to_string_lossy().to_string(),
                    e.metadata().unwrap().len(),
                )
            })
            .collect()
        })
        .unwrap_or_default();
    v.sort();
    v
}

/// Two engines at different minutes of the trace, each in its own folder, on `scheme://`.
fn two_engines_from_the_middle(scheme: &str, sizes: [u64; 3]) {
    let dir = scratch();
    let tracefile = dir.path().join("trace.tsv");
    three_minute_trace(&tracefile, sizes);
    let t = trace(&tracefile);
    let range = StartRange::new(Duration::from_secs(60), Duration::from_secs(120)).unwrap();
    let engines: Vec<EngineSetup> = (1..=2)
        .map(|n| EngineSetup {
            number: n,
            start_point_ns: range.start_ns_of(u64::from(n - 1)),
            delay_ns: 0,
            guest_of: None,
        })
        .collect();
    assert_eq!(engines[0].start_point_ns, 60 * SEC);
    assert_eq!(engines[1].start_point_ns, 120 * SEC);
    let root = dir.path().join("data");
    make_start_state(&t, &root, &engines);
    let target = format!("{scheme}://{}", root.display());
    let rt = runtime();
    let store = Arc::new(S3dlioStore::new());
    let outcome = rt
        .block_on(async {
            verify_start_state(store.as_ref(), &t, &target, &engines).await?;
            let mut p = params(&t, &engines, &target, Timing::Paced);
            // Paced, engine 1 would wait a recorded minute for the loads of minute 2.
            p.stop_issuing_at = Some(Duration::from_secs(3));
            run_real(p, Arc::clone(&store) as Arc<dyn EngineStore>).await
        })
        .unwrap();
    assert_eq!(outcome.error, None);
    for run in &outcome.runs {
        assert!(run.ops.iter().all(|o| o.error.is_none()), "{:?}", run.ops);
    }
    // engine 1 replays from minute 1: 3 reads, 1 write, 1 delete; the loads of minute 2 follow a
    // recorded minute later, after the 3 s at which issuing stops
    let e1 = &outcome.runs[0];
    let e2 = &outcome.runs[1];
    assert_eq!(e1.ops.len(), 5);
    assert_eq!(e2.ops.len(), 4, "engine 2: 2 reads, 1 write, 1 delete");
    // the folders hold what the trace leaves: engine 2 ends with c, b (rewritten), without a
    let f2 = root.join("engine-0002");
    let names: Vec<String> = list_dir(&f2).into_iter().map(|x| x.0).collect();
    assert_eq!(names, vec!["b".to_string(), "c".to_string()]);
    // written objects have the size of the trace and real data (not all one byte)
    let b = std::fs::read(f2.join("b")).unwrap();
    assert_eq!(b.len() as u64, sizes[2]);
    assert!(b.windows(2).any(|w| w[0] != w[1]));
}

#[test]
fn two_engines_replay_from_different_minutes_on_file() {
    two_engines_from_the_middle("file", [8192, 4096, 100]);
}

#[test]
fn two_engines_replay_from_different_minutes_on_direct() {
    two_engines_from_the_middle("direct", [8192, 4096, 12288]);
}

fn setup_one_engine_at_minute_one() -> (tempfile::TempDir, Arc<Trace>, Vec<EngineSetup>, PathBuf) {
    let dir = scratch();
    let tracefile = dir.path().join("trace.tsv");
    three_minute_trace(&tracefile, [8192, 4096, 100]);
    let t = trace(&tracefile);
    let engines = vec![EngineSetup {
        number: 1,
        start_point_ns: 60 * SEC,
        delay_ns: 0,
        guest_of: None,
    }];
    let root = dir.path().join("data");
    make_start_state(&t, &root, &engines);
    (dir, t, engines, root)
}

fn verify(t: &Trace, root: &Path, engines: &[EngineSetup]) -> anyhow::Result<()> {
    let target = format!("file://{}", root.display());
    let store = S3dlioStore::new();
    runtime().block_on(verify_start_state(&store, t, &target, engines))
}

#[test]
fn the_start_state_check_passes_when_the_folder_holds_exactly_the_expected_objects() {
    let (_d, t, engines, root) = setup_one_engine_at_minute_one();
    verify(&t, &root, &engines).unwrap();
}

#[test]
fn the_start_state_check_stops_for_a_missing_object() {
    let (_d, t, engines, root) = setup_one_engine_at_minute_one();
    std::fs::remove_file(root.join("engine-0001/b")).unwrap();
    let e = verify(&t, &root, &engines).unwrap_err().to_string();
    assert!(
        e.contains("engine 0001") && e.contains("1 of the 3") && e.contains("'b'"),
        "{e}"
    );
}

#[test]
fn the_start_state_check_stops_for_an_object_of_the_wrong_size() {
    let (_d, t, engines, root) = setup_one_engine_at_minute_one();
    std::fs::write(root.join("engine-0001/a"), vec![1u8; 10]).unwrap();
    let e = verify(&t, &root, &engines).unwrap_err().to_string();
    assert!(
        e.contains("wrong size") && e.contains("'a'") && e.contains("10 bytes"),
        "{e}"
    );
}

#[test]
fn the_start_state_check_stops_for_an_unexpected_object() {
    let (_d, t, engines, root) = setup_one_engine_at_minute_one();
    std::fs::write(root.join("engine-0001/stray"), b"x").unwrap();
    let e = verify(&t, &root, &engines).unwrap_err().to_string();
    assert!(
        e.contains("not present at its starting point") && e.contains("'stray'"),
        "{e}"
    );
}

#[test]
fn a_missing_folder_is_fine_when_nothing_is_expected() {
    let dir = scratch();
    let tracefile = dir.path().join("trace.tsv");
    three_minute_trace(&tracefile, [8192, 4096, 100]);
    let t = trace(&tracefile);
    // at the very start nothing is present yet
    let engines = vec![EngineSetup {
        number: 1,
        start_point_ns: 0,
        delay_ns: 0,
        guest_of: None,
    }];
    verify(&t, &dir.path().join("no-such-root"), &engines).unwrap();
}

/// The first failed operation stops the replay and nothing is left running: a read of an object
/// that does not exist fails, and a write due much later is never issued.
#[test]
fn the_first_failed_operation_stops_the_replay() {
    let dir = scratch();
    let tracefile = dir.path().join("trace.tsv");
    write_trace(
        &tracefile,
        &[
            ("GET", 1, "missing", 0, 2 * MS, 64),
            ("PUT", 0, "late", 30 * SEC, 30 * SEC + MS, 64),
        ],
    );
    let t = trace(&tracefile);
    let engines = vec![EngineSetup {
        number: 1,
        start_point_ns: 0,
        delay_ns: 0,
        guest_of: None,
    }];
    let root = dir.path().join("data");
    std::fs::create_dir_all(root.join("engine-0001")).unwrap();
    let target = format!("file://{}", root.display());
    let started = std::time::Instant::now();
    let store = Arc::new(S3dlioStore::new());
    let outcome = runtime()
        .block_on(run_real(
            params(&t, &engines, &target, Timing::Recorded),
            store as Arc<dyn EngineStore>,
        ))
        .unwrap();
    assert!(
        started.elapsed() < Duration::from_secs(10),
        "it did not stop"
    );
    let err = outcome.error.expect("the failure is reported");
    assert!(
        err.contains("engine 0001") && err.contains("GET") && err.contains("missing"),
        "{err}"
    );
    assert!(!root.join("engine-0001/late").exists());
}

/// With --continue-on-error the failure is recorded and the replay goes on.
#[test]
fn with_continue_on_error_the_replay_goes_on() {
    let dir = scratch();
    let tracefile = dir.path().join("trace.tsv");
    write_trace(
        &tracefile,
        &[
            ("GET", 1, "missing", 0, 2 * MS, 64),
            ("PUT", 0, "later", 50 * MS, 51 * MS, 64),
        ],
    );
    let t = trace(&tracefile);
    let engines = vec![EngineSetup {
        number: 1,
        start_point_ns: 0,
        delay_ns: 0,
        guest_of: None,
    }];
    let root = dir.path().join("data");
    std::fs::create_dir_all(root.join("engine-0001")).unwrap();
    let target = format!("file://{}", root.display());
    let mut p = params(&t, &engines, &target, Timing::Recorded);
    p.continue_on_error = true;
    let outcome = runtime()
        .block_on(run_real(
            p,
            Arc::new(S3dlioStore::new()) as Arc<dyn EngineStore>,
        ))
        .unwrap();
    assert_eq!(outcome.error, None);
    let ops = &outcome.runs[0].ops;
    assert_eq!(ops.len(), 2);
    assert_eq!(ops.iter().filter(|o| o.error.is_some()).count(), 1);
    assert!(root.join("engine-0001/later").exists());
}

/// The replay log has a row per operation with times in ns, written off the hot path.
#[test]
fn the_replay_log_is_written() {
    let dir = scratch();
    let tracefile = dir.path().join("trace.tsv");
    write_trace(
        &tracefile,
        &[
            ("PUT", 0, "x", 0, MS, 4096),
            ("PUT", 0, "y", 5 * MS, 6 * MS, 4096),
        ],
    );
    let t = trace(&tracefile);
    let engines = vec![EngineSetup {
        number: 1,
        start_point_ns: 0,
        delay_ns: 0,
        guest_of: None,
    }];
    let root = dir.path().join("data");
    let log = dir.path().join("replay.tsv.zst");
    let mut p = params(
        &t,
        &engines,
        &format!("file://{}", root.display()),
        Timing::Recorded,
    );
    p.log = Some(ReplayLog::create(&log).unwrap());
    runtime()
        .block_on(run_real(
            p,
            Arc::new(S3dlioStore::new()) as Arc<dyn EngineStore>,
        ))
        .unwrap();
    let text =
        String::from_utf8(zstd::decode_all(std::fs::File::open(&log).unwrap()).unwrap()).unwrap();
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(lines.len(), 3);
    assert!(lines[0].starts_with("engine\tidx\top"));
    assert!(lines[1].contains("\tPUT\t"));
    assert_eq!(engine_folder("file:///t/", 7), "file:///t/engine-0007");
}

/// Twelve engines that all write and read at the same moments, each with its own buffers. Every operation
/// runs, the objects have their sizes and no two writes have the same content.
#[test]
fn many_engines_with_writes_at_the_same_moment() {
    let dir = scratch();
    let path = dir.path().join("t.tsv");
    let size = 20_000u64;
    let mut rows = Vec::new();
    let names: Vec<String> = (0..24).map(|i| format!("o{i:02}")).collect();
    for (i, n) in names.iter().enumerate() {
        rows.push(("PUT", 0, n.as_str(), i as i64 * 1000, 2 * MS, size));
    }
    for (i, n) in names.iter().enumerate() {
        rows.push((
            "GET",
            1,
            n.as_str(),
            20 * MS + i as i64 * 1000,
            22 * MS,
            size,
        ));
    }
    write_trace(&path, &rows);
    let t = trace(&path);
    let engines: Vec<EngineSetup> = (1..=12)
        .map(|number| EngineSetup {
            number,
            start_point_ns: 0,
            delay_ns: 0,
            guest_of: None,
        })
        .collect();
    let target = format!("file://{}", dir.path().join("data").display());
    let p = params(&t, &engines, &target, Timing::Paced);
    let m = p.memory();
    // The data of 64 writes ahead, but the trace has only 24.
    assert_eq!((m.read_buffers, m.write_buffers), (12 * 4, 12 * (24 + 4)));
    let store: Arc<dyn EngineStore> = Arc::new(S3dlioStore::new());
    let out = runtime().block_on(run_real(p, store)).unwrap();
    assert_eq!(out.error, None);
    let mut contents = std::collections::HashSet::new();
    for r in &out.runs {
        assert_eq!(r.ops.len(), 48);
        assert!(r.ops.iter().all(|o| o.error.is_none()));
        // The first write is due at once, before its data can be there; a read waits for none.
        assert!(r.ops.iter().any(|o| o.data_wait_ns > 0));
        assert!(r
            .ops
            .iter()
            .all(|o| o.kind == OpKind::Write || o.data_wait_ns == 0));
        for n in &names {
            let file = dir.path().join(format!("data/engine-{:04}/{n}", r.engine));
            let data = std::fs::read(file).unwrap();
            assert_eq!(data.len() as u64, size);
            assert!(contents.insert(data), "two writes with the same content");
        }
    }
}

/// The measured time ends while a load is under way on slow storage: the load is finished and measured.
#[test]
fn a_load_under_way_at_the_end_of_the_measured_time_is_finished() {
    let dir = scratch();
    let path = dir.path().join("t.tsv");
    let rows: Vec<_> = ["a", "b", "c", "d", "e", "f"]
        .iter()
        .map(|n| ("GET", 1, *n, 0, MS, 4096))
        .chain([("GET", 2, "a", 10 * MS, 11 * MS, 4096)])
        .collect();
    write_trace(&path, &rows);
    let t = trace(&path);
    let mut store = MemoryStore::new();
    store.delay = Duration::from_millis(100);
    for n in ["a", "b", "c", "d", "e", "f"] {
        store.insert(&format!("mem://x/engine-0001/{n}"), vec![1; 4096]);
    }
    let engines = [EngineSetup {
        number: 1,
        start_point_ns: 0,
        delay_ns: 0,
        guest_of: None,
    }];
    let mut p = params(&t, &engines, "mem://x", Timing::Paced);
    p.stop_issuing_at = Some(Duration::from_millis(50));
    let out = runtime().block_on(run_real(p, Arc::new(store))).unwrap();
    assert_eq!(out.runs[0].ops.len(), 6, "the second load does not start");
    let end = out.runs[0].loads[0].end_ns.expect("the first load ended");
    assert!(end >= 200 * MS, "two rounds of 100 ms: {end}");
}

// ---------------------------------------------------------------------------------------
// Never best effort, never a part of the work reported as a success
// ---------------------------------------------------------------------------------------

/// Forty loads of two reads 10 ms apart, each with a write after it. Recorded times: 1 ms each.
fn forty_loads(path: &Path) -> usize {
    let mut rows = Vec::new();
    let names: Vec<String> = (0..40).map(|i| format!("n{i:02}")).collect();
    rows.push(("PUT", 0, "a", 0, MS, 64));
    rows.push(("PUT", 0, "b", 0, MS, 64));
    for (i, n) in names.iter().enumerate() {
        let at = (10 + 10 * i as i64) * MS;
        rows.push(("GET", i as u32 + 1, "a", at, at + MS, 64));
        rows.push(("GET", i as u32 + 1, "b", at, at + MS, 64));
        rows.push(("PUT", 0, n.as_str(), at + 2 * MS, at + 3 * MS, 64));
    }
    write_trace(path, &rows);
    rows.len()
}

/// Runs `replay` and says whether it did what it was asked to. "Limited by the client" (exit status 4) is no failure here: on a
/// busy machine a few of a handful of operations can start late, and these tests are about something else.
fn cli(args: &[&str]) -> (bool, String) {
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_sai3-bench"))
        .arg("replay")
        .args(args)
        .output()
        .unwrap();
    let text =
        String::from_utf8_lossy(&out.stdout).to_string() + &String::from_utf8_lossy(&out.stderr);
    (matches!(out.status.code(), Some(0 | 4)), text)
}

/// Storage so slow that the engine falls hours behind, in both timings: every operation still runs, none starts
/// before it is due, and the limits on what runs at once still hold.
#[test]
fn however_far_behind_every_operation_runs_by_the_rules() {
    let dir = scratch();
    let path = dir.path().join("t.tsv");
    let n = forty_loads(&path);
    let log = dir.path().join("log.tsv");
    for timing in ["paced", "recorded"] {
        let (ok, text) = cli(&[
            "--op-log",
            path.to_str().unwrap(),
            "--simulate",
            "fixed:600000",
            "--engine-timing",
            timing,
            "--reads-per-engine",
            "1",
            "--writes-per-engine",
            "1",
            "--replay-log",
            log.to_str().unwrap(),
        ]);
        assert!(ok, "{text}");
        let rows: Vec<Vec<String>> = std::fs::read_to_string(&log)
            .unwrap()
            .lines()
            .skip(1)
            .map(|l| l.split('\t').map(str::to_string).collect())
            .collect();
        assert_eq!(rows.len(), n, "{timing}");
        let mut reads = Vec::new();
        for r in &rows {
            let t = |i: usize| r[i].parse::<i64>().unwrap();
            assert!(
                t(4) <= t(6) && t(6) == t(7),
                "starts as soon as it can: {r:?}"
            );
            if r[2] == "GET" {
                reads.push((t(7), t(8)));
            }
        }
        reads.sort_unstable();
        assert!(
            reads.windows(2).all(|w| w[1].0 >= w[0].1),
            "one read at once"
        );
        assert!(reads.last().unwrap().1 > 13 * 3600 * SEC, "hours behind");
    }
}

/// Lateness is measured from the moment an operation could start. On slow storage the engine is far behind its
/// schedule, but the replay itself is not late.
#[test]
fn being_behind_is_schedule_slip_and_not_start_delay() {
    let dir = scratch();
    let path = dir.path().join("t.tsv");
    let n = forty_loads(&path);
    let t = trace(&path);
    let mut store = MemoryStore::new();
    store.delay = Duration::from_millis(30);
    let engines = [EngineSetup {
        number: 1,
        start_point_ns: 0,
        delay_ns: 0,
        guest_of: None,
    }];
    let mut p = params(&t, &engines, "mem://x", Timing::Paced);
    p.reads = 1;
    let out = runtime().block_on(run_real(p, Arc::new(store))).unwrap();
    assert_eq!(out.error, None);
    assert!(out.runs[0].finished);
    let ops = &out.runs[0].ops;
    assert_eq!(ops.len(), n);
    let last = out.runs[0].loads.last().unwrap();
    assert!(last.start_ns - last.recorded_start_ns > SEC, "far behind");
    let mut delays: Vec<i64> = ops.iter().map(|o| o.start_ns - o.could_start_ns).collect();
    delays.sort_unstable();
    assert!(delays[0] >= 0);
    assert!(delays[n / 2] < 10 * MS, "median delay {} ns", delays[n / 2]);
    // The second read of a load waits 30 ms for the only slot. That is not a delay of the replay.
    assert!(ops.iter().any(|o| o.could_start_ns - o.due_ns > 25 * MS));
}

#[test]
fn the_exit_status_is_a_success_only_if_everything_was_done() {
    let dir = scratch();
    let path = dir.path().join("t.tsv");
    forty_loads(&path);
    let p = path.to_str().unwrap();
    let target = |n: &str| format!("file://{}", dir.path().join(n).display());

    let (ok, text) = cli(&[
        "--op-log",
        p,
        "--target",
        &target("whole"),
        "--engines",
        "1",
    ]);
    assert!(ok, "{text}");

    // The set end of the measured time is an end that was asked for.
    let (ok, text) = cli(&[
        "--op-log",
        p,
        "--target",
        &target("part"),
        "--engines",
        "1",
        "--duration",
        "100ms",
    ]);
    assert!(ok, "{text}");
    assert!(text.contains("operations not started"), "{text}");

    // An engine that would have nothing to do.
    let (ok, text) = cli(&[
        "--op-log",
        p,
        "--target",
        &target("late"),
        "--engines",
        "1",
        "--start-from",
        "5m",
    ]);
    assert!(!ok && text.contains("it would do nothing"), "{text}");

    // One read of an object that nobody wrote: an error with and without --continue-on-error.
    let bad = dir.path().join("bad.tsv");
    write_trace(
        &bad,
        &[
            ("GET", 1, "nobody-wrote-me", 0, MS, 64),
            ("PUT", 0, "w", 20 * MS, 21 * MS, 64),
        ],
    );
    let b = bad.to_str().unwrap();
    let (ok, text) = cli(&["--op-log", b, "--target", &target("stop"), "--engines", "1"]);
    assert!(!ok && text.contains("replay stopped"), "{text}");
    let t = target("on");
    let (ok, text) = cli(&[
        "--op-log",
        b,
        "--target",
        &t,
        "--engines",
        "1",
        "--continue-on-error",
    ]);
    assert!(!ok && text.contains("1 operations failed"), "{text}");
    assert!(dir.path().join("on/engine-0001/w").exists());
}

/// A store that crashes inside a read.
struct Crashes(MemoryStore);

#[async_trait::async_trait]
impl EngineStore for Crashes {
    async fn read_into(&self, _: &str, _: &mut [u8]) -> anyhow::Result<()> {
        panic!("made-up crash")
    }
    async fn write(&self, uri: &str, data: bytes::Bytes) -> anyhow::Result<()> {
        self.0.write(uri, data).await
    }
    async fn delete(&self, uri: &str) -> anyhow::Result<()> {
        self.0.delete(uri).await
    }
    async fn size_of(&self, uri: &str) -> anyhow::Result<Option<u64>> {
        self.0.size_of(uri).await
    }
    async fn names_in(&self, uri: &str) -> anyhow::Result<Vec<String>> {
        self.0.names_in(uri).await
    }
}

#[test]
fn an_operation_that_crashes_stops_the_replay_with_an_error() {
    let dir = scratch();
    let path = dir.path().join("t.tsv");
    forty_loads(&path);
    let t = trace(&path);
    let engines = [EngineSetup {
        number: 1,
        start_point_ns: 0,
        delay_ns: 0,
        guest_of: None,
    }];
    let p = params(&t, &engines, "mem://x", Timing::Paced);
    let store: Arc<dyn EngineStore> = Arc::new(Crashes(MemoryStore::new()));
    let out = runtime().block_on(async {
        tokio::time::timeout(Duration::from_secs(20), run_real(p, store))
            .await
            .expect("it waits for ever for the crashed operation")
            .unwrap()
    });
    assert!(out.error.unwrap().contains("crashed"));
    assert!(!out.runs[0].finished);
    assert!(check_complete(&out.runs).is_err());
}

// ---------------------------------------------------------------------------------------
// Threads, direct I/O, files, folders, options, interrupts
// ---------------------------------------------------------------------------------------

/// A store whose reads block their thread, as those of a local store do: the read is made inside the poll.
#[derive(Default)]
struct BlocksItsThread {
    inner: MemoryStore,
    now: std::sync::atomic::AtomicUsize,
    most: std::sync::atomic::AtomicUsize,
}

#[async_trait::async_trait]
impl EngineStore for BlocksItsThread {
    async fn read_into(&self, _: &str, _: &mut [u8]) -> anyhow::Result<()> {
        use std::sync::atomic::Ordering::SeqCst;
        self.most
            .fetch_max(self.now.fetch_add(1, SeqCst) + 1, SeqCst);
        std::thread::sleep(Duration::from_millis(400));
        self.now.fetch_sub(1, SeqCst);
        Ok(())
    }
    async fn write(&self, uri: &str, data: bytes::Bytes) -> anyhow::Result<()> {
        self.inner.write(uri, data).await
    }
    async fn delete(&self, uri: &str) -> anyhow::Result<()> {
        self.inner.delete(uri).await
    }
    async fn size_of(&self, uri: &str) -> anyhow::Result<Option<u64>> {
        self.inner.size_of(uri).await
    }
    async fn names_in(&self, uri: &str) -> anyhow::Result<Vec<String>> {
        self.inner.names_in(uri).await
    }
}

/// More reads than CPUs, all blocking their threads: every one of them is in flight at once. With a runtime of
/// one worker for each CPU the rest would wait for a thread, and the storage would be blamed for it.
#[test]
fn every_read_slot_is_in_flight_even_if_reads_block_their_threads() {
    let dir = scratch();
    let path = dir.path().join("t.tsv");
    let names: Vec<String> = (0..4).map(|i| format!("o{i}")).collect();
    let rows: Vec<_> = names
        .iter()
        .map(|n| ("GET", 1, n.as_str(), 0, MS, 64))
        .collect();
    write_trace(&path, &rows);
    let t = trace(&path);
    let cpus = std::thread::available_parallelism().unwrap().get();
    let n = (cpus / 4 + 8) as u32;
    let engines: Vec<EngineSetup> = (1..=n)
        .map(|number| EngineSetup {
            number,
            start_point_ns: 0,
            delay_ns: 0,
            guest_of: None,
        })
        .collect();
    let store = Arc::new(BlocksItsThread::default());
    let p = params(&t, &engines, "mem://x", Timing::Paced);
    let threads = Threads::new(n as usize, 4, 4);
    assert_eq!(threads.workers, cpus + 4 * n as usize);
    assert!(threads.blocking > 4 * n as usize);
    let out = threads
        .runtime()
        .unwrap()
        .block_on(run_real(p, Arc::clone(&store) as Arc<dyn EngineStore>))
        .unwrap();
    assert_eq!(out.error, None);
    let most = store.most.load(std::sync::atomic::Ordering::SeqCst);
    assert_eq!(
        most,
        4 * n as usize,
        "{n} engines with 4 reads each, {cpus} CPUs"
    );
}

/// s3dlio's own counters say that every read and write of a `direct://` replay was direct, and the command prints
/// them. (What it does after a fallback is tested in `direct.rs`: a file system that refuses O_DIRECT is
/// not at hand here.)
#[test]
fn a_direct_replay_is_direct_and_says_so() {
    let dir = scratch();
    let path = dir.path().join("t.tsv");
    let rows = [
        ("PUT", 0, "a", 0, MS, 8192),
        ("PUT", 0, "b", 0, MS, 10_000),
        ("GET", 1, "a", 20 * MS, 21 * MS, 8192),
        ("GET", 1, "b", 20 * MS, 21 * MS, 10_000),
        ("GET", 2, "a", 30 * MS, 31 * MS, 8192),
    ];
    write_trace(&path, &rows);
    let target = format!("direct://{}", dir.path().join("data").display());
    let (ok, text) = cli(&[
        "--op-log",
        path.to_str().unwrap(),
        "--target",
        &target,
        "--engines",
        "1",
    ]);
    assert!(ok, "{text}");
    assert!(
        text.contains(
            "Direct I/O: 3 reads and 2 writes were direct, 0 reads and 0 writes fell back"
        ),
        "{text}"
    );
    assert!(text.contains("most in flight:  "), "{text}");
    assert!(text.contains("threads: "), "{text}");
    // Enough for a burst of writes unless told otherwise.
    assert!(text.contains("the data of 64 writes ahead"), "{text}");
}

#[test]
fn the_start_state_check_refuses_links_and_sub_folders() {
    let (dir, t, engines, root) = setup_one_engine_at_minute_one();
    let folder = root.join("engine-0001");
    verify(&t, &root, &engines).unwrap();
    std::fs::create_dir(folder.join("sub")).unwrap();
    let e = verify(&t, &root, &engines).unwrap_err().to_string();
    assert!(
        e.contains("links or sub-folders") && e.contains("'sub'"),
        "{e}"
    );
    std::fs::remove_dir(folder.join("sub")).unwrap();
    // An expected object that is a link to a file of the right size elsewhere.
    let name = std::fs::read_dir(&folder)
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let elsewhere = dir.path().join("elsewhere");
    std::fs::rename(&name, &elsewhere).unwrap();
    std::os::unix::fs::symlink(&elsewhere, &name).unwrap();
    let e = verify(&t, &root, &engines).unwrap_err().to_string();
    assert!(e.contains("links or sub-folders"), "{e}");
    // The engine's folder is itself a link.
    std::fs::remove_file(&name).unwrap();
    std::fs::rename(&elsewhere, &name).unwrap();
    std::fs::rename(&folder, dir.path().join("moved")).unwrap();
    std::os::unix::fs::symlink(dir.path().join("moved"), &folder).unwrap();
    let e = verify(&t, &root, &engines).unwrap_err().to_string();
    assert!(e.contains("is not a directory"), "{e}");
}

/// A log or report that cannot be written is found before anything is replayed.
#[test]
fn files_that_cannot_be_written_stop_the_replay_before_it_starts() {
    let dir = scratch();
    let path = dir.path().join("t.tsv");
    forty_loads(&path);
    let data = dir.path().join("data");
    let target = format!("file://{}", data.display());
    let nowhere = dir.path().join("no-such-folder/file");
    for option in ["--replay-log", "--report"] {
        let (ok, text) = cli(&[
            "--op-log",
            path.to_str().unwrap(),
            "--target",
            &target,
            "--engines",
            "1",
            option,
            nowhere.to_str().unwrap(),
        ]);
        assert!(!ok && text.contains("no-such-folder"), "{option}: {text}");
        assert!(!data.exists(), "{option}: something was written");
    }
}

/// No option is silently ignored: one that has no effect is refused.
#[test]
fn options_without_effect_are_refused() {
    let dir = scratch();
    let path = dir.path().join("t.tsv");
    forty_loads(&path);
    let p = path.to_str().unwrap();
    // Options of engine replay without engine replay.
    for (option, value) in [
        ("--reads-per-engine", "8"),
        ("--writes-per-engine", "8"),
        ("--writes-ahead", "8"),
        ("--engine-timing", "recorded"),
        ("--start-from", "1m"),
        ("--warmup", "1s"),
        ("--duration", "1s"),
        ("--large-load-reads", "5"),
        ("--slow-load-secs", "1"),
        ("--backlog-sample-secs", "1"),
        ("--report", "r.json"),
        ("--replay-log", "l.tsv"),
    ] {
        let (ok, text) = cli(&["--op-log", p, "--dry-run", option, value]);
        assert!(!ok && text.contains(option), "{option}: {text}");
    }
    // Options of the old replay with engine replay.
    let settings = dir.path().join("s.yaml");
    std::fs::write(&settings, "max_concurrent: 4\n").unwrap();
    for (option, value) in [
        ("--speed", "2.0"),
        ("--config", settings.to_str().unwrap()),
        ("--remap", settings.to_str().unwrap()),
        ("--target", "file:///nowhere"),
        ("--writes-ahead", "8"),
    ] {
        let (ok, text) = cli(&["--op-log", p, "--simulate", "recorded", option, value]);
        assert!(!ok && text.contains(option), "{option}: {text}");
    }
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_sai3-bench"))
        .args(["--op-log", dir.path().join("out.tsv.zst").to_str().unwrap()])
        .args(["replay", "--op-log", p, "--simulate", "recorded"])
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("--replay-log"));
}

/// Ctrl-C: the replay ends soon with an error, its log can be read to the end, and there is a report.
#[test]
fn an_interrupt_leaves_a_readable_log_and_an_error() {
    let dir = scratch();
    let path = dir.path().join("t.tsv");
    write_trace(
        &path,
        &[
            ("PUT", 0, "a", 0, MS, 64),
            ("GET", 1, "a", 100 * MS, 101 * MS, 64),
            ("GET", 2, "a", 600 * SEC, 600 * SEC + MS, 64),
        ],
    );
    let log = dir.path().join("log.tsv.zst");
    let report = dir.path().join("r.json");
    let mut child = std::process::Command::new(env!("CARGO_BIN_EXE_sai3-bench"))
        .args(["replay", "--op-log", path.to_str().unwrap()])
        .args(["--engines", "1", "--duration", "1h", "--target"])
        .arg(format!("file://{}", dir.path().join("data").display()))
        .args(["--replay-log", log.to_str().unwrap()])
        .args(["--report", report.to_str().unwrap()])
        .stderr(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    // The first load reads what the write left, so both are done a little after the object is there.
    let object = dir.path().join("data/engine-0001/a");
    let t0 = std::time::Instant::now();
    while !object.exists() && t0.elapsed() < Duration::from_secs(20) {
        std::thread::sleep(Duration::from_millis(20));
    }
    std::thread::sleep(Duration::from_millis(800));
    // SAFETY: kill sends a signal to the child started above, which has not been waited for.
    assert_eq!(unsafe { libc::kill(child.id() as i32, libc::SIGINT) }, 0);
    let t0 = std::time::Instant::now();
    while child.try_wait().unwrap().is_none() {
        if t0.elapsed() > Duration::from_secs(20) {
            child.kill().unwrap();
            panic!("it did not stop");
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    let out = child.wait_with_output().unwrap();
    assert!(!out.status.success());
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("replay stopped: interrupted"), "{err}");
    let text = zstd::decode_all(std::fs::File::open(&log).unwrap()).expect("a complete file");
    assert_eq!(String::from_utf8(text).unwrap().lines().count(), 1 + 2);
    let json: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&report).unwrap()).unwrap();
    assert_eq!(json["overall"]["counts"]["reads"], 1);
    assert_eq!(json["complete"], false);
    assert_eq!(json["error"], "replay stopped: interrupted");
    assert_eq!(json["overall"]["loads"]["incomplete"], 0);
    // It was to run for an hour and was stopped after a few seconds.
    let measured = json["overall"]["measured_ns"].as_i64().unwrap();
    assert!(measured > SEC / 2 && measured < 60 * SEC, "{measured}");
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(text.contains("NOT A VALID RESULT"), "{text}");
    assert!(!text.contains("expected"), "{text}");
}

/// The disk of the log is full: the replay goes on, the report is printed and written, and the exit status says that
/// something is wrong.
#[test]
fn a_full_log_disk_does_not_lose_the_result() {
    let dir = scratch();
    let path = dir.path().join("t.tsv");
    let n = forty_loads(&path) as u64;
    let report = dir.path().join("r.json");
    let target = format!("file://{}", dir.path().join("data").display());
    for log in ["/dev/full", "simulated"] {
        let mut args = vec!["--op-log", path.to_str().unwrap()];
        args.extend(["--replay-log", "/dev/full"]);
        args.extend(["--report", report.to_str().unwrap()]);
        if log == "simulated" {
            args.extend(["--simulate", "recorded"]);
        } else {
            args.extend(["--target", &target, "--engines", "1"]);
        }
        let (ok, text) = cli(&args);
        assert!(
            !ok && text.contains("the replay log could not be written"),
            "{text}"
        );
        let json: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&report).unwrap()).unwrap();
        let c = &json["overall"]["counts"];
        let done = ["reads", "writes", "deletes"].map(|k| c[k].as_u64().unwrap());
        assert_eq!(done.iter().sum::<u64>(), n, "{log}");
        assert_eq!(json["complete"], false);
    }
}

// ---------------------------------------------------------------------------------------
// A stretch of the recording, on the real clock
// ---------------------------------------------------------------------------------------

/// Two engines on a store that takes 25 ms for what was recorded as 1 ms. Each plays the same recorded loads, and the first one
/// goes on until the second, which is later, has finished.
#[test]
fn a_recorded_stretch_on_the_real_clock() {
    let dir = scratch();
    let path = dir.path().join("t.tsv");
    forty_loads(&path);
    let t = trace(&path);
    let mut store = MemoryStore::new();
    store.delay = Duration::from_millis(25);
    let engines = [0, 300].map(|d| EngineSetup {
        number: 1 + (d > 0) as u32,
        start_point_ns: 0,
        delay_ns: d * MS,
        guest_of: None,
    });
    let mut p = params(&t, &engines, "mem://x", Timing::Paced);
    // Loads 6 to 15 are recorded from 60 ms to 160 ms.
    let stretch = Stretch {
        warmup_ns: 55 * MS,
        length_ns: 100 * MS,
        max_slowdown: 20.0,
    };
    p.stretch = Some(stretch);
    let out = runtime().block_on(run_real(p, Arc::new(store))).unwrap();
    assert_eq!((out.error, out.cannot_keep_up), (None, None));
    let last = out
        .runs
        .iter()
        .map(|r| r.stretch_end_ns.unwrap())
        .max()
        .unwrap();
    for r in &out.runs {
        assert!(r.finished);
        let (from, to) = stretch.range();
        let measured: Vec<_> = r
            .loads
            .iter()
            .filter(|l| (from..to).contains(&(l.recorded_start_ns - r.delay_ns)))
            .collect();
        assert_eq!(measured.len(), 10);
        assert!(measured.iter().all(|l| l.end_ns.is_some()));
        let length = r.stretch_end_ns.unwrap() - r.stretch_begin_ns.unwrap();
        assert!(length > 10 * 25 * MS, "ten loads of 25 ms: {length}");
        // Nothing starts long after the last engine has finished.
        assert!(r.ops.iter().all(|o| o.due_ns <= last + 5 * MS));
    }
    assert!(
        out.runs[0].loads.len() > out.runs[1].loads.len(),
        "the first one went on"
    );
}

#[test]
fn a_store_that_is_too_slow_for_the_stretch_stops_soon() {
    let dir = scratch();
    let path = dir.path().join("t.tsv");
    forty_loads(&path);
    let t = trace(&path);
    let mut store = MemoryStore::new();
    store.delay = Duration::from_millis(400);
    let engines = [1, 2].map(|number| EngineSetup {
        number,
        start_point_ns: 0,
        delay_ns: 0,
        guest_of: None,
    });
    let mut p = params(&t, &engines, "mem://x", Timing::Paced);
    p.stretch = Some(Stretch {
        warmup_ns: 0,
        length_ns: 200 * MS,
        max_slowdown: 3.0,
    });
    let t0 = std::time::Instant::now();
    let out = runtime().block_on(run_real(p, Arc::new(store))).unwrap();
    assert!(out.cannot_keep_up.is_some() && out.error.is_none());
    // 600 ms, and what was in flight then.
    assert!(t0.elapsed() < Duration::from_secs(4), "{:?}", t0.elapsed());
    assert!(out
        .runs
        .iter()
        .all(|r| !r.finished && r.stretch_end_ns.is_none()));
    assert!(out
        .runs
        .iter()
        .flat_map(|r| &r.ops)
        .all(|o| o.start_ns < 700 * MS));
}

#[test]
fn the_command_measures_a_recorded_stretch_and_has_an_exit_status_for_too_slow() {
    let dir = scratch();
    let path = dir.path().join("t.tsv");
    forty_loads(&path);
    let report = dir.path().join("r.json");
    let status = |args: &[&str]| {
        let out = std::process::Command::new(env!("CARGO_BIN_EXE_sai3-bench"))
            .args(["replay", "--op-log", path.to_str().unwrap()])
            .args(["--report", report.to_str().unwrap()])
            .args(args)
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&out.stdout).to_string()
            + &String::from_utf8_lossy(&out.stderr);
        (out.status.code().unwrap(), text)
    };
    let stretch = ["--warmup", "55ms", "--recorded-duration", "100ms"];
    let (code, text) = status(&[&["--simulate", "fixed:2"], &stretch[..]].concat());
    assert_eq!(code, 0, "{text}");
    let json: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&report).unwrap()).unwrap();
    let e = &json["engines"][0];
    assert_eq!(e["recorded_length_ns"], 100 * MS);
    assert_eq!(e["measured_loads"].as_array().unwrap().len(), 10);
    assert_eq!(e["measured_loads"][0]["reads"], 2);
    assert_eq!(e["load_time_sum_ns"], 10 * 2 * MS);
    assert_eq!(json["stretch"]["full_load"], true);

    let (code, text) = status(&[&["--simulate", "fixed:100"], &stretch[..]].concat());
    assert_eq!(code, 3, "{text}");
    assert!(text.contains("CANNOT KEEP UP"), "{text}");
    let more = ["--simulate", "fixed:100", "--max-slowdown", "50"];
    let (code, text) = status(&[&more, &stretch[..]].concat());
    assert_eq!(code, 0, "{text}");

    // Refused: a fixed time as well, a limit without a stretch, more than the trace has.
    let s = ["--simulate", "recorded"];
    for (args, says) in [
        (
            vec!["--duration", "1s", "--recorded-duration", "100ms"],
            "exclude each other",
        ),
        (vec!["--max-slowdown", "2"], "needs --recorded-duration"),
        (
            vec!["--recorded-duration", "100ms", "--max-slowdown", "0.5"],
            "1 or more",
        ),
        (vec!["--recorded-duration", "10m"], "but the trace ends"),
    ] {
        let (code, text) = status(&[&s[..], &args[..]].concat());
        assert!(code == 1 && text.contains(says), "{args:?}: {text}");
    }
}

// ---------------------------------------------------------------------------------------
// Write data is there when a write is due
// ---------------------------------------------------------------------------------------

/// Two bursts of 64 writes of 4 MiB, 0.1 ms apart, half a second between the bursts. Nothing but the data can hold a write up:
/// the store is in memory and as many writes may run as there are. Every write must find its data ready.
#[test]
fn no_write_of_a_burst_waits_for_its_data() {
    let dir = scratch();
    let path = dir.path().join("t.tsv");
    let names: Vec<String> = (0..128).map(|i| format!("o{i:03}")).collect();
    let size = 4 << 20;
    let rows: Vec<_> = names
        .iter()
        .enumerate()
        .map(|(i, n)| {
            let at = 20 * MS + (i as i64 / 64) * 500 * MS + i as i64 * MS / 10;
            ("PUT", 0, n.as_str(), at, at + MS, size)
        })
        .collect();
    write_trace(&path, &rows);
    let t = trace(&path);
    let engines = [EngineSetup {
        number: 1,
        start_point_ns: 0,
        delay_ns: 0,
        guest_of: None,
    }];
    let mut p = params(&t, &engines, "mem://x", Timing::Paced);
    p.writes = 128;
    let store: Arc<dyn EngineStore> = Arc::new(Forgets);
    let out = runtime().block_on(run_real(p, store)).unwrap();
    assert_eq!(out.error, None);
    let waits: Vec<i64> = out.runs[0].ops.iter().map(|o| o.data_wait_ns).collect();
    assert_eq!(waits.len(), 128);
    let late = waits.iter().filter(|w| **w > 2 * MS).count();
    assert_eq!(
        late,
        0,
        "writes that waited more than 2 ms for their data: {late}, the longest {} ms",
        waits.iter().max().unwrap() / MS
    );
}

/// A store that takes everything at once and keeps nothing.
struct Forgets;

#[async_trait::async_trait]
impl EngineStore for Forgets {
    async fn read_into(&self, _: &str, _: &mut [u8]) -> anyhow::Result<()> {
        Ok(())
    }
    async fn write(&self, _: &str, _: bytes::Bytes) -> anyhow::Result<()> {
        Ok(())
    }
    async fn delete(&self, _: &str) -> anyhow::Result<()> {
        Ok(())
    }
    async fn size_of(&self, _: &str) -> anyhow::Result<Option<u64>> {
        Ok(None)
    }
    async fn names_in(&self, _: &str) -> anyhow::Result<Vec<String>> {
        Ok(Vec::new())
    }
}

/// One generator thread and one write ahead for a burst of 64: most writes wait, and the command says that this is no storage
/// result, with an exit status of its own.
#[test]
fn a_client_that_is_too_slow_has_its_own_exit_status() {
    let dir = scratch();
    let path = dir.path().join("t.tsv");
    let names: Vec<String> = (0..64).map(|i| format!("o{i}")).collect();
    let rows: Vec<_> = names
        .iter()
        .map(|n| ("PUT", 0, n.as_str(), 0, MS, 4 << 20))
        .collect();
    write_trace(&path, &rows);
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_sai3-bench"))
        .env("DGEN_THREADS", "1")
        .args(["replay", "--op-log", path.to_str().unwrap()])
        .args([
            "--engines",
            "1",
            "--writes-ahead",
            "1",
            "--writes-per-engine",
            "64",
        ])
        .args([
            "--target",
            &format!("file://{}", dir.path().join("data").display()),
        ])
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&out.stdout);
    assert_eq!(out.status.code(), Some(4), "{text}");
    assert!(text.contains("LIMITED BY THE CLIENT"), "{text}");
    assert!(text.contains("write data: 1 buffers ("), "{text}");
    assert!(text.contains(" GB/s per thread"), "{text}");
    assert!(
        text.contains("the bursts of this trace need about 64 writes ahead"),
        "{text}"
    );
    assert!(
        text.contains("warning: --writes-ahead 1 may be too few"),
        "{text}"
    );
}

#[test]
fn a_replay_that_needs_more_memory_than_there_is_does_not_start() {
    let dir = scratch();
    let path = dir.path().join("t.tsv");
    write_trace(&path, &[("PUT", 0, "huge", 0, MS, 1 << 46)]);
    let data = dir.path().join("data");
    let target = format!("file://{}", data.display());
    let (ok, text) = cli(&[
        "--op-log",
        path.to_str().unwrap(),
        "--target",
        &target,
        "--engines",
        "1",
    ]);
    assert!(
        !ok && text.contains("--writes-ahead") && text.contains("of memory are free"),
        "{text}"
    );
    assert!(!data.exists(), "nothing was started");
}

/// With G GPUs per engine every GPU has its own reads and writes at once: buffers and threads are sized for G parts per
/// engine, each of a part's size, so that no read waits for fresh memory.
#[test]
fn four_gpus_get_buffers_and_threads_for_their_parts() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("t.tsv");
    write_trace(
        &path,
        &[
            ("PUT", 0, "a", 0, 1_000_000, 4 << 20),
            ("GET", 1, "a", 2_000_000, 3_000_000, 4 << 20),
        ],
    );
    let t = trace(&path);
    let engines = [EngineSetup {
        number: 1,
        start_point_ns: 0,
        delay_ns: 0,
        guest_of: None,
    }];
    let one = params(&t, &engines, "file:///x", Timing::Paced);
    let four = params(
        &Arc::new(t.split_for_gpus(4).unwrap()),
        &engines,
        "file:///x",
        Timing::Paced,
    );
    let (m1, m4) = (one.memory(), four.memory());
    assert_eq!(m4.read_buffers, 4 * m1.read_buffers);
    assert_eq!(m4.write_buffers, 4 * m1.write_buffers);
    assert!(m4.read_buffer_bytes >= 1 << 20 && m4.read_buffer_bytes < m1.read_buffer_bytes);
    let (t1, t4) = (one.threads(), four.threads());
    assert_eq!(t4.workers - t1.workers, 3 * 4);
    assert_eq!(t4.blocking - t1.blocking, 3 * 4);
}

/// B-001: a replay sends how far each engine has come every so often, to the other hosts (here the test).
#[test]
fn a_replay_tells_its_progress() {
    use sai3_bench::engine_replay::multi::{HostLink, LocalEvent, Remote};
    let dir = scratch();
    let path = dir.path().join("t.tsv");
    let ops = forty_loads(&path) as u64;
    let t = trace(&path);
    let mut store = MemoryStore::new();
    store.delay = Duration::from_millis(20);
    for n in ["a", "b"] {
        store.insert(&format!("mem://x/engine-0001/{n}"), vec![1; 64]);
    }
    let engines = [EngineSetup {
        number: 1,
        start_point_ns: 0,
        delay_ns: 0,
        guest_of: None,
    }];
    let (to_others, mut heard) = tokio::sync::mpsc::unbounded_channel();
    let (_keep, from_others) = tokio::sync::watch::channel(Remote::Nothing);
    let mut p = params(&t, &engines, "mem://x", Timing::Paced);
    p.link = Some(HostLink {
        to_others,
        from_others,
    });
    p.progress_every = Some(Duration::from_millis(50));
    runtime().block_on(run_real(p, Arc::new(store))).unwrap();
    let mut seen = Vec::new();
    while let Ok(e) = heard.try_recv() {
        if let LocalEvent::Progress(p) = e {
            assert_eq!(p.engines.len(), 1);
            assert_eq!((p.engines[0].engine, p.engines[0].planned), (1, ops));
            seen.push(p.engines[0].done);
        }
    }
    assert!(seen.len() >= 3, "{seen:?}");
    assert!(seen.windows(2).all(|w| w[0] <= w[1]), "{seen:?}");
    assert!(seen[0] < ops && seen[seen.len() - 1] > seen[0], "{seen:?}");
}

/// B-001: an engine waiting on an operation that never ends is shown falling further behind in each progress report,
/// although the engine itself does nothing.
#[test]
fn a_hung_operation_shows_growing_lateness() {
    use sai3_bench::engine_replay::multi::{HostLink, LocalEvent, Remote};
    let dir = scratch();
    let path = dir.path().join("t.tsv");
    forty_loads(&path);
    let t = trace(&path);
    let store = MemoryStore::new();
    for n in ["a", "b"] {
        store.insert(&format!("mem://x/engine-0001/{n}"), vec![1; 64]);
    }
    // The first read of "b" never returns.
    store
        .hang_reads
        .lock()
        .unwrap()
        .push("mem://x/engine-0001/b".into());
    let engines = [EngineSetup {
        number: 1,
        start_point_ns: 0,
        delay_ns: 0,
        guest_of: None,
    }];
    let (to_others, mut heard) = tokio::sync::mpsc::unbounded_channel();
    let (_keep, from_others) = tokio::sync::watch::channel(Remote::Nothing);
    let (stop, stopped) = tokio::sync::watch::channel(false);
    let mut p = params(&t, &engines, "mem://x", Timing::Paced);
    p.link = Some(HostLink {
        to_others,
        from_others,
    });
    p.interrupt = Some(stopped);
    p.progress_every = Some(Duration::from_millis(100));
    let rt = runtime();
    rt.spawn(async move {
        tokio::time::sleep(Duration::from_millis(900)).await;
        let _ = stop.send(true);
    });
    let _ = rt.block_on(run_real(p, Arc::new(store)));
    let mut behind = Vec::new();
    let mut done = Vec::new();
    while let Ok(e) = heard.try_recv() {
        if let LocalEvent::Progress(p) = e {
            behind.push(p.engines[0].behind_ns);
            done.push(p.engines[0].done);
        }
    }
    // From the third report on (the hang begins at once), the lateness grows while nothing is done.
    assert!(behind.len() >= 5, "{behind:?}");
    let tail = &behind[2..];
    assert!(tail.windows(2).all(|w| w[1] > w[0]), "{behind:?}");
    assert!(done[2..].windows(2).all(|w| w[1] == w[0]), "{done:?}");
}

/// B-005: a read that never answers fails after the operation time limit, naming the operation and its object, and the
/// replay ends.
#[test]
fn a_read_that_never_answers_fails_after_the_time_limit() {
    let dir = scratch();
    let path = dir.path().join("t.tsv");
    forty_loads(&path);
    let t = trace(&path);
    let store = MemoryStore::new();
    for n in ["a", "b"] {
        store.insert(&format!("mem://x/engine-0001/{n}"), vec![1; 64]);
    }
    store
        .hang_reads
        .lock()
        .unwrap()
        .push("mem://x/engine-0001/b".into());
    let engines = [EngineSetup {
        number: 1,
        start_point_ns: 0,
        delay_ns: 0,
        guest_of: None,
    }];
    let mut p = params(&t, &engines, "mem://x", Timing::Paced);
    p.op_limit = Some(Duration::from_millis(200));
    let rt = runtime();
    let out = rt
        .block_on(async {
            tokio::time::timeout(Duration::from_secs(20), run_real(p, Arc::new(store))).await
        })
        .expect("the replay ends")
        .unwrap();
    let e = out.error.expect("it failed");
    assert!(
        e.contains("storage operation read on mem://x/engine-0001/b took longer than its time limit of 0.2 s"),
        "{e}"
    );
}
