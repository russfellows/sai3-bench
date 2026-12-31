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
}
