//! `replay-prefill` and the replay that follows it, on file:// and direct:// under the build's
//! target directory. The traces are made up.

use sai3_bench::engine_replay::cli::{self, EngineReplayArgs, TimingArg};
use sai3_bench::engine_replay::prefill::{
    prefill, FreeSpace, PrefillArgs, PresentList, StatvfsFreeSpace,
};
use sai3_bench::engine_replay::store::{EngineStore, S3dlioStore};
use sai3_bench::engine_replay::trace::{load_trace, objects_present_at, Trace, TraceOptions};
use sai3_bench::engine_replay::ClientLimited;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
use std::sync::Arc;
use std::time::Duration;

const SEC: i64 = 1_000_000_000;
const MS: i64 = 1_000_000;

fn scratch() -> tempfile::TempDir {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("target/test-tmp");
    std::fs::create_dir_all(&root).unwrap();
    tempfile::Builder::new().tempdir_in(root).unwrap()
}

type Row = (&'static str, u32, &'static str, i64, i64, u64);

fn write_trace(path: &Path, rows: &[Row]) {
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

/// A three-minute trace; objects of the given sizes (a, b, c).
fn rows(sizes: [u64; 3]) -> Vec<Row> {
    vec![
        ("PUT", 0, "a", 0, 2 * MS, sizes[0]),
        ("PUT", 0, "b", 10 * MS, 12 * MS, sizes[1]),
        ("PUT", 0, "gone", 20 * MS, 22 * MS, sizes[2]),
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
    ]
}

fn trace(path: &Path) -> Trace {
    load_trace(
        path,
        TraceOptions {
            continue_on_error: false,
            require_load_numbers: true,
        },
    )
    .unwrap()
}

/// The present list of a trace, worked out here by plain code that shares nothing with the library
/// function: for each minute up to `minutes`, apply the writes and deletes before it.
fn present_list_of(rows: &[Row], minutes: u64) -> String {
    let mut text = String::from("minute\tfile\tbytes\n");
    for m in 0..=minutes {
        let limit = m as i64 * 60 * SEC;
        let mut objects: BTreeMap<&str, u64> = BTreeMap::new();
        for (op, _, name, start, _, bytes) in rows {
            if *start >= limit {
                continue;
            }
            match *op {
                "PUT" => {
                    objects.insert(name, *bytes);
                }
                "DELETE" => {
                    objects.remove(name);
                }
                _ => {}
            }
        }
        for (name, bytes) in objects {
            text.push_str(&format!("{m}\t{name}\t{bytes}\n"));
        }
    }
    text
}

fn args(dir: &Path, list: &Path, target: &str, engines: u32) -> PrefillArgs {
    let _ = dir;
    PrefillArgs {
        present: list.to_path_buf(),
        target: target.to_string(),
        engines,
        start_from: Some(Duration::from_secs(60)),
        start_to: Some(Duration::from_secs(120)),
        clear: false,
        op_log: None,
        writes_at_once: 4,
        only: None,
        gpus_per_engine: None,
        store_ranks: None,
    }
}

fn rt() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(4)
        .enable_all()
        .build()
        .unwrap()
}

fn store() -> Arc<dyn EngineStore> {
    Arc::new(S3dlioStore::new())
}

/// Plenty of space.
struct Plenty;
impl FreeSpace for Plenty {
    fn available_bytes(&self, _: &Path) -> anyhow::Result<u64> {
        Ok(u64::MAX / 2)
    }
}

/// Little space until the watched file is gone.
struct SpaceAfterDelete(PathBuf);
impl FreeSpace for SpaceAfterDelete {
    fn available_bytes(&self, _: &Path) -> anyhow::Result<u64> {
        Ok(if self.0.exists() { 10 } else { u64::MAX / 2 })
    }
}

struct Little(u64);
impl FreeSpace for Little {
    fn available_bytes(&self, _: &Path) -> anyhow::Result<u64> {
        Ok(self.0)
    }
}

/// A target with a trace, a present list and two engines (minutes 1 and 2).
struct Fixture {
    dir: tempfile::TempDir,
    list: PathBuf,
    tracefile: PathBuf,
    root: PathBuf,
}

fn fixture(sizes: [u64; 3]) -> Fixture {
    let dir = scratch();
    let tracefile = dir.path().join("trace.tsv");
    write_trace(&tracefile, &rows(sizes));
    let list = dir.path().join("present.tsv");
    std::fs::write(&list, present_list_of(&rows(sizes), 3)).unwrap();
    let root = dir.path().join("data");
    Fixture {
        dir,
        list,
        tracefile,
        root,
    }
}

fn ls(folder: &Path) -> BTreeMap<String, u64> {
    std::fs::read_dir(folder)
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
        .unwrap_or_default()
}

#[test]
fn the_present_list_and_the_library_function_agree_at_every_minute() {
    let sizes = [8192, 4096, 100];
    let f = fixture(sizes);
    let list = PresentList::load(&f.list).unwrap();
    let t = trace(&f.tracefile);
    for minute in 0..=3u64 {
        let from_list = list.at(minute).unwrap();
        let from_trace: Vec<(String, u64)> = objects_present_at(&t, minute as i64 * 60 * SEC)
            .into_iter()
            .map(|o| (o.name, o.bytes))
            .collect();
        assert_eq!(from_list, from_trace, "minute {minute}");
    }
}

fn prefill_then_replay(scheme: &str, sizes: [u64; 3]) {
    let f = fixture(sizes);
    let target = format!("{scheme}://{}", f.root.display());
    let a = args(f.dir.path(), &f.list, &target, 2);
    let summary = rt()
        .block_on(prefill(&a, store(), &StatvfsFreeSpace))
        .unwrap();
    // engine 1 at minute 1: a, b, gone; engine 2 at minute 2: a, b, c (gone was deleted at 61 s)
    assert_eq!(summary.objects_written, 3 + 3);
    let e1 = ls(&f.root.join("engine-0001"));
    assert_eq!(
        e1,
        BTreeMap::from([
            ("a".into(), sizes[0]),
            ("b".into(), sizes[1]),
            ("gone".into(), sizes[2])
        ])
    );
    let e2 = ls(&f.root.join("engine-0002"));
    assert_eq!(
        e2,
        BTreeMap::from([
            ("a".into(), sizes[0]),
            ("b".into(), sizes[1]),
            ("c".into(), sizes[0])
        ])
    );
    // contents are fully written: not all one byte, and no long run of zeros
    for name in ["a", "b"] {
        let data = std::fs::read(f.root.join("engine-0001").join(name)).unwrap();
        if data.len() >= 4096 {
            assert!(data.windows(8).any(|w| w.iter().any(|b| *b != 0)));
            assert!(
                data[data.len() - 64..].iter().any(|b| *b != 0),
                "tail written"
            );
        }
    }
    // the replay checks the start state and runs without a failed operation
    let rargs = EngineReplayArgs {
        engines: Some(2),
        reads_per_engine: Some(4),
        writes_per_engine: Some(4),
        writes_ahead: None,
        engine_timing: Some(TimingArg::Paced),
        start_from: Some(Duration::from_secs(60)),
        start_to: Some(Duration::from_secs(120)),
        warmup: None,
        duration: Some(Duration::from_secs(3)),
        recorded_duration: None,
        max_slowdown: None,
        report: Some(f.dir.path().join("report.json")),
        replay_log: Some(f.dir.path().join("replay.tsv")),
        simulate: None,
        large_load_reads: Some(100),
        slow_load_secs: None,
        backlog_sample_secs: Some(10),
        ..Default::default()
    };
    let done = cli::run(f.tracefile.clone(), Some(target), false, false, &rargs);
    // On a busy machine a few operations can start late; that is not what this test is about.
    assert!(done.is_ok() || done.unwrap_err().is::<ClientLimited>());
    let report: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(f.dir.path().join("report.json")).unwrap())
            .unwrap();
    assert_eq!(report["overall"]["counts"]["failures"], 0);
    assert_eq!(report["engines"].as_array().unwrap().len(), 2);
    // engine 2 ends with b rewritten and c, without a
    let names: Vec<String> = ls(&f.root.join("engine-0002")).into_keys().collect();
    assert_eq!(names, vec!["b".to_string(), "c".to_string()]);
}

#[test]
fn prefill_then_replay_from_a_middle_minute_on_file() {
    prefill_then_replay("file", [8192, 4096, 100]);
}

#[test]
fn prefill_then_replay_from_a_middle_minute_on_direct() {
    prefill_then_replay("direct", [8192, 4096, 12289]);
}

#[test]
fn a_minute_beyond_the_end_of_the_list_is_an_error_and_nothing_is_written() {
    let f = fixture([4096, 4096, 4096]);
    let target = format!("file://{}", f.root.display());
    let mut a = args(f.dir.path(), &f.list, &target, 2);
    a.start_from = Some(Duration::from_secs(60 * 2));
    a.start_to = Some(Duration::from_secs(60 * 9)); // the list ends at minute 3
    let e = rt().block_on(prefill(&a, store(), &Plenty)).unwrap_err();
    // engines are spread over minutes 2..=9: engine 2 gets a minute beyond 3
    let text = format!("{e:#}");
    assert!(text.contains("after the end of the present list"), "{text}");
    assert!(!f.root.exists() || ls(&f.root.join("engine-0001")).is_empty());
}

#[test]
fn too_little_free_space_stops_before_anything_is_written_and_names_both_numbers() {
    let f = fixture([8192, 4096, 100]);
    let target = format!("file://{}", f.root.display());
    let a = args(f.dir.path(), &f.list, &target, 2);
    let e = rt()
        .block_on(prefill(&a, store(), &Little(1000)))
        .unwrap_err()
        .to_string();
    assert!(
        e.contains("1000 bytes available") && e.contains("bytes needed"),
        "{e}"
    );
    assert!(!f.root.join("engine-0001").exists() || ls(&f.root.join("engine-0001")).is_empty());
}

#[test]
fn a_folder_that_is_not_empty_is_refused() {
    let f = fixture([8192, 4096, 100]);
    let folder = f.root.join("engine-0002");
    std::fs::create_dir_all(&folder).unwrap();
    std::fs::write(folder.join("a"), b"old").unwrap();
    let target = format!("file://{}", f.root.display());
    let a = args(f.dir.path(), &f.list, &target, 2);
    let e = rt()
        .block_on(prefill(&a, store(), &Plenty))
        .unwrap_err()
        .to_string();
    assert!(e.contains("engine-0002") && e.contains("'a'"), "{e}");
    // nothing was written anywhere, nothing changed
    assert_eq!(std::fs::read(folder.join("a")).unwrap(), b"old");
    assert!(ls(&f.root.join("engine-0001")).is_empty());
}

fn clear_args(f: &Fixture) -> PrefillArgs {
    let target = format!("file://{}", f.root.display());
    let mut a = args(f.dir.path(), &f.list, &target, 2);
    a.clear = true;
    a.op_log = Some(f.tracefile.clone());
    a
}

#[test]
fn clear_deletes_files_named_in_the_trace_and_the_prefill_leaves_exactly_the_list() {
    let f = fixture([8192, 4096, 100]);
    let e1 = f.root.join("engine-0001");
    std::fs::create_dir_all(&e1).unwrap();
    std::fs::write(e1.join("gone"), b"leftover").unwrap();
    std::fs::write(e1.join("a"), b"wrong size").unwrap();
    let a = clear_args(&f);
    let s = rt().block_on(prefill(&a, store(), &Plenty)).unwrap();
    assert_eq!(s.entries_cleared, 2);
    assert_eq!(
        ls(&e1),
        BTreeMap::from([("a".into(), 8192), ("b".into(), 4096), ("gone".into(), 100)])
    );
}

#[test]
fn clear_needs_the_trace() {
    let f = fixture([8192, 4096, 100]);
    let mut a = clear_args(&f);
    a.op_log = None;
    let e = rt()
        .block_on(prefill(&a, store(), &Plenty))
        .unwrap_err()
        .to_string();
    assert!(e.contains("--op-log"), "{e}");
}

/// With ANY entry that does not qualify, nothing at all is deleted, in any folder.
fn clear_refuses(make_bad: impl Fn(&Path), what: &str) {
    let f = fixture([8192, 4096, 100]);
    let e1 = f.root.join("engine-0001");
    let e2 = f.root.join("engine-0002");
    std::fs::create_dir_all(&e1).unwrap();
    std::fs::create_dir_all(&e2).unwrap();
    std::fs::write(e1.join("a"), b"x").unwrap(); // qualifies
    std::fs::write(e2.join("b"), b"y").unwrap(); // qualifies
    make_bad(&e2);
    let a = clear_args(&f);
    let e = rt()
        .block_on(prefill(&a, store(), &Plenty))
        .unwrap_err()
        .to_string();
    assert!(
        e.contains("nothing was deleted") && e.contains("1 entries"),
        "{what}: {e}"
    );
    assert_eq!(std::fs::read(e1.join("a")).unwrap(), b"x", "{what}");
    assert_eq!(std::fs::read(e2.join("b")).unwrap(), b"y", "{what}");
}

#[test]
fn clear_deletes_nothing_when_a_file_is_not_in_the_trace() {
    clear_refuses(
        |e| std::fs::write(e.join("foreign.txt"), b"mine").unwrap(),
        "foreign file",
    );
}

#[test]
fn clear_deletes_nothing_when_there_is_a_sub_directory() {
    clear_refuses(
        |e| {
            std::fs::create_dir_all(e.join("c")).unwrap(); // a trace name, but a directory
            std::fs::write(e.join("c").join("inner"), b"z").unwrap();
        },
        "sub-directory",
    );
}

#[test]
fn clear_deletes_nothing_when_there_is_a_symbolic_link() {
    let outside = scratch();
    let target_file = outside.path().join("precious");
    std::fs::write(&target_file, b"keep").unwrap();
    let t2 = target_file.clone();
    clear_refuses(
        move |e| std::os::unix::fs::symlink(&t2, e.join("c")).unwrap(),
        "symbolic link",
    );
    assert_eq!(std::fs::read(&target_file).unwrap(), b"keep");
}

#[test]
fn space_freed_by_clearing_counts_only_once_it_is_really_free() {
    let f = fixture([8192, 4096, 100]);
    let e1 = f.root.join("engine-0001");
    std::fs::create_dir_all(&e1).unwrap();
    let old = e1.join("gone");
    std::fs::write(&old, b"old").unwrap();
    let a = clear_args(&f);
    // little space while the old file exists, plenty after it is deleted: succeeds
    let free = SpaceAfterDelete(old.clone());
    // the margin constant alone exceeds the fake "10", so only clearing can make it pass
    rt().block_on(prefill(&a, store(), &free)).unwrap();
    // if clearing frees nothing, it stops and names both numbers (after the clearing)
    let f = fixture([8192, 4096, 100]);
    let e1 = f.root.join("engine-0001");
    std::fs::create_dir_all(&e1).unwrap();
    std::fs::write(e1.join("gone"), b"old").unwrap();
    let a = clear_args(&f);
    let e = rt()
        .block_on(prefill(&a, store(), &Little(5)))
        .unwrap_err()
        .to_string();
    assert!(
        e.contains("5 bytes available") && e.contains("bytes needed"),
        "{e}"
    );
    assert!(
        !e1.join("gone").exists(),
        "the clearing had been done before the second look"
    );
}

// ---- the replay checks the start state before its first operation ----

fn replay_args(f: &Fixture) -> EngineReplayArgs {
    EngineReplayArgs {
        engines: Some(1),
        reads_per_engine: Some(4),
        writes_per_engine: Some(4),
        writes_ahead: None,
        engine_timing: Some(TimingArg::Recorded),
        start_from: Some(Duration::from_secs(60)),
        start_to: None,
        warmup: None,
        duration: Some(Duration::from_secs(3)),
        recorded_duration: None,
        max_slowdown: None,
        report: None,
        replay_log: None,
        simulate: None,
        large_load_reads: Some(100),
        slow_load_secs: None,
        backlog_sample_secs: Some(10),
        ..Default::default()
    }
    .with_report(f.dir.path().join("r.json"))
}

trait WithReport {
    fn with_report(self, p: PathBuf) -> Self;
}
impl WithReport for EngineReplayArgs {
    fn with_report(mut self, p: PathBuf) -> Self {
        self.report = Some(p);
        self
    }
}

fn replay_stops_before_its_first_operation(damage: impl Fn(&Path), expect: &str) {
    let f = fixture([8192, 4096, 100]);
    let target = format!("file://{}", f.root.display());
    let mut a = args(f.dir.path(), &f.list, &target, 1);
    a.start_to = None;
    rt().block_on(prefill(&a, store(), &Plenty)).unwrap();
    let folder = f.root.join("engine-0001");
    damage(&folder);
    let before = ls(&folder);
    let e = cli::run(
        f.tracefile.clone(),
        Some(target),
        false,
        false,
        &replay_args(&f),
    )
    .unwrap_err()
    .to_string();
    assert!(
        e.contains("engine 0001") && e.contains(expect) && e.contains("nothing was started"),
        "{e}"
    );
    // the replay would have written c and deleted gone: neither happened
    assert_eq!(ls(&folder), before);
    assert!(!f.dir.path().join("r.json").exists());
}

#[test]
fn the_replay_stops_before_its_first_operation_for_a_missing_object() {
    replay_stops_before_its_first_operation(|d| std::fs::remove_file(d.join("b")).unwrap(), "'b'");
}

#[test]
fn the_replay_stops_before_its_first_operation_for_a_short_object() {
    replay_stops_before_its_first_operation(
        |d| std::fs::write(d.join("a"), vec![1u8; 100]).unwrap(),
        "'a'",
    );
}

#[test]
fn the_replay_stops_before_its_first_operation_for_an_unexpected_object() {
    replay_stops_before_its_first_operation(
        |d| std::fs::write(d.join("extra"), b"x").unwrap(),
        "'extra'",
    );
}

#[test]
fn a_starting_point_that_is_not_a_whole_minute_is_refused_by_replay_and_prefill() {
    let f = fixture([8192, 4096, 100]);
    let target = format!("file://{}", f.root.display());
    let mut a = args(f.dir.path(), &f.list, &target, 1);
    a.start_from = Some(Duration::from_secs(90));
    a.start_to = None;
    let e = rt()
        .block_on(prefill(&a, store(), &Plenty))
        .unwrap_err()
        .to_string();
    assert!(e.contains("whole"), "{e}");
    let mut r = replay_args(&f);
    r.start_from = Some(Duration::from_secs(90));
    let e = cli::run(f.tracefile.clone(), Some(target), false, false, &r)
        .unwrap_err()
        .to_string();
    assert!(e.contains("whole"), "{e}");
}

/// Counts the writes in flight; each takes a while.
struct SlowWrites {
    inner: S3dlioStore,
    fail: bool,
    started: AtomicUsize,
    now: AtomicUsize,
    most: AtomicUsize,
}

#[async_trait::async_trait]
impl EngineStore for SlowWrites {
    async fn read_into(&self, uri: &str, dst: &mut [u8]) -> anyhow::Result<()> {
        self.inner.read_into(uri, dst).await
    }
    async fn write(&self, uri: &str, data: bytes::Bytes) -> anyhow::Result<()> {
        let now = self.now.fetch_add(1, SeqCst) + 1;
        self.most.fetch_max(now, SeqCst);
        self.started.fetch_add(1, SeqCst);
        tokio::time::sleep(Duration::from_millis(50)).await;
        let result = match self.fail {
            true => Err(anyhow::anyhow!("made-up failure")),
            false => self.inner.write(uri, data).await,
        };
        self.now.fetch_sub(1, SeqCst);
        result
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

/// Prefill 24 objects with 3 writes at once.
fn prefill_24(fail: bool) -> (anyhow::Result<u64>, Arc<SlowWrites>) {
    let dir = scratch();
    let list = dir.path().join("many.present.tsv");
    let mut text = String::from("minute\tfile\tbytes\n");
    for i in 0..24 {
        text.push_str(&format!("1\tobject{i}\t5000\n"));
    }
    std::fs::write(&list, text).unwrap();
    let target = format!("file://{}/", dir.path().join("data").display());
    let mut a = args(dir.path(), &list, &target, 1);
    a.start_to = a.start_from;
    a.writes_at_once = 3;
    let store = Arc::new(SlowWrites {
        inner: S3dlioStore::new(),
        fail,
        started: AtomicUsize::new(0),
        now: AtomicUsize::new(0),
        most: AtomicUsize::new(0),
    });
    let result = rt().block_on(prefill(&a, store.clone(), &Plenty));
    (result.map(|s| s.objects_written), store)
}

/// The data of further objects is made ahead, but no more writes than asked for are in flight, and never fewer while there
/// are objects left.
#[test]
fn as_many_writes_as_asked_for_are_in_flight() {
    let (written, store) = prefill_24(false);
    assert_eq!(written.unwrap(), 24);
    assert_eq!(store.most.load(SeqCst), 3);
}

/// Those under way end; those whose data is ready do not start.
#[test]
fn no_write_starts_after_one_has_failed() {
    let (written, store) = prefill_24(true);
    let error = format!("{:#}", written.unwrap_err());
    assert!(error.contains("made-up failure"), "{error}");
    assert_eq!(store.started.load(SeqCst), 3);
}
