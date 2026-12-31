//! What `sai3-bench run` says and how it ends, with the real program. Needs a file system with O_DIRECT below the
//! target directory.

use std::path::Path;
use std::process::Command;
use tempfile::TempDir;

/// One operation on `target` for a second; `extra` is more top-level settings.
fn run(dir: &Path, target: &str, workload: &str, extra: &str) -> (bool, String) {
    let config = dir.join("job.yaml");
    std::fs::write(
        &config,
        format!(
            "target: \"{target}\"\nduration: 1s\nconcurrency: 2\n{extra}workload:\n  - {workload}\n    weight: 1\n"
        ),
    )
    .unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_sai3-bench"))
        .args(["run", "--config", "job.yaml"])
        .current_dir(dir)
        .output()
        .unwrap();
    let text =
        String::from_utf8_lossy(&out.stdout).to_string() + &String::from_utf8_lossy(&out.stderr);
    (out.status.success(), text)
}

fn scratch() -> TempDir {
    tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap()
}

/// The metadata file of the one run in `dir`.
fn metadata(dir: &Path) -> serde_json::Value {
    let results = std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .find(|p| p.join("metadata.json").is_file())
        .unwrap();
    serde_json::from_slice(&std::fs::read(results.join("metadata.json")).unwrap()).unwrap()
}

#[test]
fn a_direct_run_prints_its_writes_and_saves_them() {
    let dir = scratch();
    // Pre-flight asks for the target to exist.
    std::fs::create_dir(dir.path().join("data")).unwrap();
    let target = format!("direct://{}/data/", dir.path().display());
    let put = "op: put\n    path: \"o/\"\n    object_size: 65536";
    let (ok, text) = run(dir.path(), &target, put, "");
    assert!(ok, "{text}");
    let writes = metadata(dir.path())["direct_transfers"]["transfers"]
        .as_u64()
        .unwrap();
    assert!(writes > 0);
    let line =
        format!("direct:// writes copied because memory was not page aligned: 0 of {writes}");
    assert!(text.contains(&line), "{text}");
}

/// The ways a run can be spread over one machine.
const MODES: [&str; 3] = [
    "",
    "processes: 2\nprocessing_mode: multi_process\n",
    "processes: 2\nprocessing_mode: multi_runtime\n",
];

#[test]
fn a_run_in_which_nothing_succeeded_fails_and_says_why() {
    for mode in MODES {
        let dir = scratch();
        let target = format!("file://{}/", dir.path().display());
        let (ok, text) = run(dir.path(), &target, "op: get\n    path: \"missing\"", mode);
        assert!(!ok, "{mode:?}: {text}");
        assert!(
            text.contains("No operation succeeded") && text.contains("File not found"),
            "{mode:?}: {text}"
        );
    }
}

#[test]
fn the_reason_under_a_failed_write_is_printed() {
    let dir = scratch();
    std::fs::write(dir.path().join("a-file"), b"x").unwrap();
    let target = format!("file://{}/", dir.path().display());
    // The target is fine; the writes go below a regular file.
    let put = "op: put\n    path: \"a-file/\"\n    object_size: 1024";
    let (ok, text) = run(dir.path(), &target, put, "");
    assert!(!ok, "{text}");
    assert!(text.contains("os error 17"), "{text}");
    // Also on the line printed for each operation that failed, not only in the run's last word.
    let each = lines_with(&text, "Last error:");
    assert!(
        !each.is_empty() && each.iter().all(|l| l.contains("os error 17")),
        "{text}"
    );
}

fn lines_with<'a>(text: &'a str, part: &str) -> Vec<&'a str> {
    text.lines().filter(|l| l.contains(part)).collect()
}

/// The one results directory in `dir`.
fn results(dir: &Path) -> std::path::PathBuf {
    std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .find(|p| p.join("metadata.json").is_file() || p.join("console_log.txt").is_file())
        .unwrap()
}

#[test]
fn a_run_that_fails_for_want_of_success_is_finished_like_any_other() {
    for mode in MODES {
        let dir = scratch();
        let data = dir.path().join("data");
        std::fs::create_dir(&data).unwrap();
        // The writes of the workload go below a regular file; the prepared objects do not.
        std::fs::write(data.join("a-file"), b"x").unwrap();
        let uri = format!("file://{}/", data.display());
        std::fs::write(
            dir.path().join("job.yaml"),
            format!(
                "target: \"{uri}\"\nduration: 1s\nconcurrency: 2\n{mode}enable_metadata_cache: false\n\
                 perf_log:\n  interval: 100ms\nprepare:\n  ensure_objects:\n    - base_uri: \"{uri}p/\"\n      \
                 count: 4\n      size_spec: 1024\n  cleanup: true\nworkload:\n  - op: put\n    \
                 path: \"a-file/\"\n    object_size: 1024\n    weight: 1\n"
            ),
        )
        .unwrap();
        let out = Command::new(env!("CARGO_BIN_EXE_sai3-bench"))
            .args(["--op-log", "ops.tsv.zst", "run", "--config", "job.yaml"])
            .current_dir(dir.path())
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&out.stdout).to_string()
            + &String::from_utf8_lossy(&out.stderr);
        assert!(!out.status.success(), "{mode:?}: {text}");
        assert!(text.contains("No operation succeeded"), "{mode:?}: {text}");

        let results = results(dir.path());
        assert!(results.join("metadata.json").is_file(), "{mode:?}: {text}");
        assert!(
            results.join("workload_results.tsv").is_file(),
            "{mode:?}: {text}"
        );
        let console = std::fs::read_to_string(results.join("console_log.txt")).unwrap();
        assert!(
            console.contains("RUN FAILED: No operation succeeded"),
            "{mode:?}: {console}"
        );
        if mode.is_empty() {
            let perf = std::fs::read_to_string(results.join("perf_log.tsv")).unwrap();
            assert!(perf.lines().count() > 1, "{perf:?}");
        }
        // The op-log is one complete stream, with the failed writes in it.
        let log = zstd::decode_all(std::fs::File::open(dir.path().join("ops.tsv.zst")).unwrap())
            .unwrap_or_else(|e| panic!("{mode:?}: op-log: {e}"));
        let log = String::from_utf8(log).unwrap();
        assert!(
            log.lines()
                .any(|l| l.contains("PUT") && l.contains("a-file")),
            "{mode:?}: {log}"
        );
        let left: Vec<_> = std::fs::read_dir(data.join("p"))
            .map(|d| d.map(|e| e.unwrap().file_name()).collect())
            .unwrap_or_default();
        assert!(left.is_empty(), "{mode:?}: prepared objects stay: {left:?}");
    }
}

/// A prepare whose writes all fail with an error that has a cause below it: a file may not grow beyond the shell's
/// limit, so a direct write of more says "O_DIRECT write failed" and under that the system's reason.
#[test]
fn a_prepare_in_which_nothing_succeeded_fails_and_says_why() {
    for strategy in ["sequential", "parallel"] {
        // Few failures leave the prepare to finish; many make it stop on the way.
        for (prepare_only, count) in [(true, 3), (false, 3), (true, 20)] {
            let dir = scratch();
            std::fs::create_dir(dir.path().join("data")).unwrap();
            let uri = format!("direct://{}/data/", dir.path().display());
            std::fs::write(
                dir.path().join("job.yaml"),
                format!(
                    "target: \"{uri}\"\nduration: 1s\nconcurrency: 2\nenable_metadata_cache: false\nprepare:\n  \
                     prepare_strategy: {strategy}\n  ensure_objects:\n    - base_uri: \"{uri}p/\"\n      count: {count}\n      \
                     size_spec: 1048576\nworkload:\n  - op: get\n    path: \"p/*\"\n    weight: 1\n"
                ),
            )
            .unwrap();
            // 256 blocks of 512 bytes. The signal for going past it is ignored, so the write returns the error.
            let script = format!(
                "trap '' XFSZ; ulimit -f 256; exec {} run --config job.yaml{}",
                env!("CARGO_BIN_EXE_sai3-bench"),
                if prepare_only { " --prepare-only" } else { "" }
            );
            let out = Command::new("sh")
                .args(["-c", &script])
                .current_dir(dir.path())
                .output()
                .unwrap();
            let text = String::from_utf8_lossy(&out.stdout).to_string()
                + &String::from_utf8_lossy(&out.stderr);
            let what = format!("{strategy}, prepare_only {prepare_only}, {count} objects");
            assert!(!out.status.success(), "{what}: {text}");
            assert!(text.contains("No object was prepared: "), "{what}: {text}");
            let last = lines_with(&text, "No object was prepared: ");
            assert!(
                last.iter().any(|l| l.contains("os error")),
                "{what}: {text}"
            );
            assert!(!text.contains("=== Test Phase ==="), "{what}: {text}");
            if count > 3 {
                continue;
            }
            assert!(
                text.contains("No object was prepared: 3 errors"),
                "{what}: {text}"
            );
            let each = lines_with(&text, "Skipped retry");
            assert!(
                !each.is_empty() && each.iter().all(|l| l.contains("os error")),
                "{what}: {text}"
            );
            assert!(
                results(dir.path()).join("metadata.json").is_file(),
                "{what}: {text}"
            );
        }
    }
}
