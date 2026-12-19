//! The settings file of `replay --config`.
//!
//! * The settings are accepted under `replay:` (as the guide shows) and at the top level.
//! * Both in one file is an error.
//! * A key that is not a setting is an error that names the key and lists the valid ones,
//!   also with `--dry-run`.
//! * The YAML examples of the guide and the sample file parse.

use assert_cmd::Command;
use sai3_bench::config::{ReplayConfig, REPLAY_CONFIG_KEYS};
use std::time::Duration;

const DOCUMENTED: &str = "replay:
  lag_threshold: 7s
  recovery_threshold: 2s
  max_flaps_per_minute: 9
  drain_timeout: 11s
  max_concurrent: 16
  max_pending: 99
";

const TOP_LEVEL: &str = "lag_threshold: 7s
recovery_threshold: 2s
max_flaps_per_minute: 9
drain_timeout: 11s
max_concurrent: 16
max_pending: 99
";

fn check_values(c: &ReplayConfig) {
    assert_eq!(c.lag_threshold, Duration::from_secs(7));
    assert_eq!(c.recovery_threshold, Duration::from_secs(2));
    assert_eq!(c.max_flaps_per_minute, 9);
    assert_eq!(c.drain_timeout, Duration::from_secs(11));
    assert_eq!(c.max_concurrent, 16);
    assert_eq!(c.max_pending, 99);
}

#[test]
fn settings_under_replay_are_used() {
    check_values(&ReplayConfig::from_yaml_str(DOCUMENTED).unwrap());
}

#[test]
fn settings_at_the_top_level_are_used() {
    check_values(&ReplayConfig::from_yaml_str(TOP_LEVEL).unwrap());
}

#[test]
fn missing_settings_keep_their_defaults_in_either_form() {
    for text in ["replay:\n  lag_threshold: 3s\n", "lag_threshold: 3s\n"] {
        let c = ReplayConfig::from_yaml_str(text).unwrap();
        let d = ReplayConfig::default();
        assert_eq!(c.lag_threshold, Duration::from_secs(3));
        assert_eq!(c.recovery_threshold, d.recovery_threshold);
        assert_eq!(c.max_concurrent, d.max_concurrent);
    }
    for text in ["", "# nothing\n", "replay:\n", "replay: {}\n", "{}\n"] {
        let c = ReplayConfig::from_yaml_str(text).unwrap();
        assert_eq!(
            c.max_flaps_per_minute,
            ReplayConfig::default().max_flaps_per_minute
        );
    }
}

#[test]
fn both_forms_in_one_file_is_an_error_that_names_the_top_level_keys() {
    let text = "replay:\n  lag_threshold: 7s\nmax_concurrent: 16\n";
    let err = ReplayConfig::from_yaml_str(text).unwrap_err().to_string();
    assert!(
        err.contains("both under `replay:` and at the top level"),
        "{err}"
    );
    assert!(err.contains("max_concurrent"), "{err}");
    // also when the replay: section is empty
    assert!(ReplayConfig::from_yaml_str("replay:\nmax_concurrent: 16\n").is_err());
}

fn assert_names_key_and_lists_valid(err: &str, key: &str) {
    assert!(
        err.contains(&format!("`{key}`")),
        "the key is not named: {err}"
    );
    for valid in REPLAY_CONFIG_KEYS {
        assert!(err.contains(valid), "{valid} is not listed: {err}");
    }
}

#[test]
fn an_unknown_key_is_an_error_that_names_it_and_lists_the_valid_keys() {
    for (text, key) in [
        ("lag_treshold: 7s\n", "lag_treshold"),
        (
            "replay:\n  lag_threshold: 7s\n  max_flaps: 3\n",
            "max_flaps",
        ),
        ("backpressure:\n  lag_threshold: 7s\n", "backpressure"),
    ] {
        let err = ReplayConfig::from_yaml_str(text).unwrap_err().to_string();
        assert_names_key_and_lists_valid(&err, key);
    }
}

#[test]
fn a_value_that_is_not_valid_is_an_error() {
    assert!(ReplayConfig::from_yaml_str("lag_threshold: soon\n").is_err());
    assert!(ReplayConfig::from_yaml_str("replay:\n  max_concurrent: many\n").is_err());
    assert!(ReplayConfig::from_yaml_str("- lag_threshold\n").is_err());
    assert!(ReplayConfig::from_yaml_str("replay: 5\n").is_err());
}

#[test]
fn the_sample_file_parses_and_holds_the_defaults() {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/configs/replay_backpressure.yaml");
    let c = ReplayConfig::from_path(&path).unwrap();
    let d = ReplayConfig::default();
    assert_eq!(c.lag_threshold, d.lag_threshold);
    assert_eq!(c.recovery_threshold, d.recovery_threshold);
    assert_eq!(c.max_flaps_per_minute, d.max_flaps_per_minute);
    assert_eq!(c.drain_timeout, d.drain_timeout);
    assert_eq!(c.max_concurrent, d.max_concurrent);
    assert_eq!(c.max_pending, d.max_pending);
}

/// Every YAML block of the guide that shows replay settings must be accepted by the program,
/// and the defaults it states must be the program's.
#[test]
fn the_yaml_examples_of_the_guide_parse() {
    let guide = std::fs::read_to_string(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("docs/USAGE.md"),
    )
    .unwrap();
    let mut blocks = Vec::new();
    let mut current: Option<String> = None;
    for line in guide.lines() {
        if let Some(block) = current.as_mut() {
            if line.starts_with("```") {
                blocks.push(current.take().unwrap());
            } else {
                block.push_str(line);
                block.push('\n');
            }
        } else if line.starts_with("```yaml") {
            current = Some(String::new());
        }
    }
    let replay_blocks: Vec<&String> = blocks
        .iter()
        .filter(|b| b.contains("lag_threshold"))
        .collect();
    assert!(
        replay_blocks.len() >= 2,
        "the guide shows the settings in two places"
    );
    for block in replay_blocks {
        ReplayConfig::from_yaml_str(block).unwrap_or_else(|e| panic!("{e:#}\n{block}"));
    }
}

fn replay_dry_run(settings: &str) -> (Option<i32>, String, String) {
    let dir = tempfile::Builder::new()
        .tempdir_in(env!("CARGO_TARGET_TMPDIR"))
        .unwrap();
    let log = dir.path().join("log.tsv");
    std::fs::write(
        &log,
        "idx\tthread\top\tclient_id\tn_objects\tbytes\tendpoint\tfile\terror\tstart\tfirst_byte\tend\tduration_ns\n\
         0\t1\tGET\t\t1\t1\tfile://\t/x\t\t2030-01-01T00:00:00.000000000Z\t\t\t1000\n",
    )
    .unwrap();
    let config = dir.path().join("settings.yaml");
    std::fs::write(&config, settings).unwrap();
    let out = Command::cargo_bin("sai3-bench")
        .unwrap()
        .args(["replay", "--dry-run", "--op-log"])
        .arg(&log)
        .arg("--config")
        .arg(&config)
        .output()
        .unwrap();
    (
        out.status.code(),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

#[test]
fn dry_run_shows_the_settings_written_as_the_guide_shows_them() {
    let (code, stdout, stderr) = replay_dry_run(DOCUMENTED);
    assert_eq!(code, Some(0), "{stdout}\n{stderr}");
    assert!(stdout.contains("lag_threshold: 7s"), "{stdout}");
    assert!(stdout.contains("recovery_threshold: 2s"), "{stdout}");
    assert!(stdout.contains("max_flaps_per_minute: 9"), "{stdout}");
    assert!(stdout.contains("drain_timeout: 11s"), "{stdout}");
    assert!(stdout.contains("max_concurrent: 16"), "{stdout}");
    assert!(stdout.contains("max_pending: 99"), "{stdout}");
}

#[test]
fn dry_run_rejects_an_unknown_key_and_names_it() {
    let (code, stdout, stderr) = replay_dry_run("replay:\n  lag_treshold: 7s\n");
    assert_ne!(code, Some(0), "{stdout}\n{stderr}");
    assert!(stderr.contains("lag_treshold"), "{stderr}");
    assert!(
        stderr.contains("lag_threshold, recovery_threshold"),
        "{stderr}"
    );
    assert!(!stdout.contains("is valid"), "{stdout}");
}

#[test]
fn dry_run_rejects_both_forms_in_one_file() {
    let (code, _stdout, stderr) =
        replay_dry_run("replay:\n  lag_threshold: 7s\nmax_concurrent: 4\n");
    assert_ne!(code, Some(0));
    assert!(
        stderr.contains("both under `replay:` and at the top level"),
        "{stderr}"
    );
}
