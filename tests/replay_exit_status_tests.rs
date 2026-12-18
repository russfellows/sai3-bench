//! Exit status and summary of the `replay` command.
//!
//! * A replay that ran to the end with no failed operation exits 0.
//! * A replay that ended early (an error without --continue-on-error, an unreadable row)
//!   exits non-zero, prints the summary and says how many operations were not attempted.
//! * With --continue-on-error a failed operation does not stop the replay, but the command
//!   exits non-zero after the summary. Rows that are skipped because the replay does not
//!   support their operation are reported and leave the exit status 0.
//! * The summary always has the lag statistics and the replay time next to the time the log
//!   spans.

use assert_cmd::Command;
use std::path::Path;

const HEADER: &str =
    "idx\tthread\top\tclient_id\tn_objects\tbytes\tendpoint\tfile\terror\tstart\tfirst_byte\tend\tduration_ns";

/// A scratch directory under the build's target directory.
fn scratch() -> tempfile::TempDir {
    tempfile::Builder::new()
        .tempdir_in(env!("CARGO_TARGET_TMPDIR"))
        .unwrap()
}

/// One row: `op` on `file` `ms` milliseconds after the first row.
fn row(idx: usize, op: &str, file: &Path, ms: u32) -> String {
    let ts = format!("2030-01-01T00:00:00.{:03}000000Z", ms);
    format!(
        "{idx}\t1\t{op}\t\t1\t1024\tfile://\t{}\t\t{ts}\t\t{ts}\t1000",
        file.display()
    )
}

fn write_log(dir: &Path, rows: &[String]) -> std::path::PathBuf {
    let path = dir.join("trace.tsv");
    let mut text = format!("{HEADER}\n");
    for r in rows {
        text.push_str(r);
        text.push('\n');
    }
    std::fs::write(&path, text).unwrap();
    path
}

struct Run {
    code: Option<i32>,
    stdout: String,
    stderr: String,
}

fn replay(log: &Path, extra: &[&str]) -> Run {
    let out = Command::cargo_bin("sai3-bench")
        .unwrap()
        .arg("replay")
        .arg("--op-log")
        .arg(log)
        .args(extra)
        .output()
        .unwrap();
    Run {
        code: out.status.code(),
        stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
    }
}

#[test]
fn a_replay_that_runs_to_the_end_exits_zero_and_always_prints_the_lag_statistics() {
    let dir = scratch();
    let log = write_log(
        dir.path(),
        &[
            row(0, "PUT", &dir.path().join("a.dat"), 0),
            row(1, "GET", &dir.path().join("a.dat"), 50),
        ],
    );
    let run = replay(&log, &[]);
    assert_eq!(run.code, Some(0), "{}\n{}", run.stdout, run.stderr);
    assert!(run.stdout.contains("Completed: 2"), "{}", run.stdout);
    assert!(run.stdout.contains("Replay time: "), "{}", run.stdout);
    assert!(run.stdout.contains("vs original"), "{}", run.stdout);
    assert!(run.stdout.contains("Peak lag: "), "{}", run.stdout);
    assert!(run.stdout.contains("Mean lag at start: "), "{}", run.stdout);
    assert!(run.stdout.contains("Mode transitions: 0"), "{}", run.stdout);
}

#[test]
fn an_early_end_exits_non_zero_prints_the_summary_and_the_operations_not_attempted() {
    let dir = scratch();
    // the read of a file nobody wrote fails; the writes after it are due 3 s later
    let mut rows = vec![
        row(0, "PUT", &dir.path().join("a.dat"), 0),
        row(1, "GET", &dir.path().join("missing.dat"), 10),
    ];
    for i in 0..4 {
        rows.push(row(
            2 + i,
            "PUT",
            &dir.path().join(format!("later{i}.dat")),
            3000,
        ));
    }
    let log = write_log(dir.path(), &rows);
    let run = replay(&log, &[]);
    assert_ne!(run.code, Some(0), "{}\n{}", run.stdout, run.stderr);
    assert!(run.stdout.contains("Replay Summary:"), "{}", run.stdout);
    assert!(run.stdout.contains("Not attempted: 4"), "{}", run.stdout);
    assert!(
        run.stderr
            .contains("4 of 6 operations in the log were not attempted"),
        "{}",
        run.stderr
    );
    assert!(!dir.path().join("later0.dat").exists());
}

#[test]
fn an_unreadable_row_exits_non_zero_and_counts_the_rest_of_the_log() {
    let dir = scratch();
    let log = write_log(
        dir.path(),
        &[
            row(0, "PUT", &dir.path().join("a.dat"), 0),
            row(1, "DELETE_PREFIX", dir.path(), 10),
            row(2, "PUT", &dir.path().join("b.dat"), 3000),
            row(3, "PUT", &dir.path().join("c.dat"), 3010),
        ],
    );
    let run = replay(&log, &[]);
    assert_ne!(run.code, Some(0), "{}\n{}", run.stdout, run.stderr);
    assert!(run.stderr.contains("DELETE_PREFIX"), "{}", run.stderr);
    assert!(run.stderr.contains("not attempted"), "{}", run.stderr);
    assert!(!dir.path().join("b.dat").exists());
}

#[test]
fn failed_operations_with_continue_on_error_exit_non_zero_after_the_summary() {
    let dir = scratch();
    let log = write_log(
        dir.path(),
        &[
            row(0, "GET", &dir.path().join("missing.dat"), 0),
            row(1, "PUT", &dir.path().join("a.dat"), 10),
        ],
    );
    let run = replay(&log, &["--continue-on-error"]);
    assert_ne!(run.code, Some(0), "{}\n{}", run.stdout, run.stderr);
    // the replay ran to the end and printed its summary
    assert!(run.stdout.contains("Failed: 1"), "{}", run.stdout);
    assert!(run.stdout.contains("Completed: 1"), "{}", run.stdout);
    assert!(dir.path().join("a.dat").exists());
    assert!(
        run.stderr.contains("1 of 2 operations failed"),
        "{}",
        run.stderr
    );
}

#[test]
fn skipped_unsupported_rows_with_continue_on_error_exit_zero_and_are_reported() {
    let dir = scratch();
    let log = write_log(
        dir.path(),
        &[
            row(0, "PUT", &dir.path().join("a.dat"), 0),
            row(1, "DELETE_PREFIX", dir.path(), 10),
            row(2, "PUT", &dir.path().join("b.dat"), 20),
        ],
    );
    let run = replay(&log, &["--continue-on-error"]);
    assert_eq!(run.code, Some(0), "{}\n{}", run.stdout, run.stderr);
    assert!(run.stdout.contains("Skipped: 1"), "{}", run.stdout);
    assert!(run.stdout.contains("Completed: 2"), "{}", run.stdout);
}
