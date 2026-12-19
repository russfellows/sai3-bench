//! How a distributed run ended (B-006). Every ending, also a refused build, an agent unreachable at the start, a failed
//! pre-flight, a startup failure or timeout, a signal at any point, a host lost in the middle and a panic, finishes the
//! results folder: `run_ending.json` and a section of `STATUS.txt` say how, when and why the run ended, which agents were
//! involved, and what results exist so far, marked incomplete unless the run finished.
//!
//! The ending is decided once (the first decision wins, atomically) and written once; the exit status of the controller
//! is the decided ending's.

use crate::constants::{
    ENDING_FILE, ENDING_SECTION, ENDING_WRITE_LIMIT, INCOMPLETE_TSV_MARK, METADATA_FILE,
    STATUS_COMPLETE_NOT_VALID, STATUS_FAILURE, STATUS_FILE, STATUS_LINE_PREFIX, STATUS_SUCCESS,
};
use anyhow::{Context, Result};
use serde::Serialize;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

/// Where the controller is in a run
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Phase {
    /// Before the agents are reached (SSH deploy, reading the configuration)
    Setup,
    /// Connecting to the agents
    Connect,
    /// Asking each agent for its version and build
    Ping,
    Preflight,
    /// From the opening of the agents' workload streams until all are READY: agents may run from here on
    Startup,
    Run,
    /// After the run: writing results, saying goodbye, cleaning up
    Post,
}

impl Phase {
    /// Agents may be running work of this run
    pub fn agents_may_run(self) -> bool {
        matches!(self, Phase::Startup | Phase::Run | Phase::Post)
    }
}

/// How a run ended
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    Complete,
    /// An agent reported an error
    AgentFailed,
    /// An agent's connection was lost, or it fell silent, or its work made no progress
    HostLost,
    /// An agent of another build than the controller's
    BuildRefused,
    /// An agent could not be reached at the start
    Unreachable,
    PreflightFailed,
    /// An agent did not start (no READY in time, an error, a lost stream)
    StartupFailed,
    /// Ctrl-C, SIGTERM or SIGHUP
    Interrupted,
    /// The controller panicked
    Crashed,
    /// Anything else
    Error,
}

impl Kind {
    /// The name in `run_ending.json`
    pub fn name(self) -> &'static str {
        match self {
            Kind::Complete => "complete",
            Kind::AgentFailed => "agent_failed",
            Kind::HostLost => "host_lost",
            Kind::BuildRefused => "build_refused",
            Kind::Unreachable => "unreachable",
            Kind::PreflightFailed => "preflight_failed",
            Kind::StartupFailed => "startup_failed",
            Kind::Interrupted => "interrupted",
            Kind::Crashed => "crashed",
            Kind::Error => "error",
        }
    }
}

/// An error that says how the run ends. Its kind is set where the error arises and is never read from its text.
#[derive(Debug)]
pub struct EndingError {
    pub kind: Kind,
    pub message: String,
}

impl std::fmt::Display for EndingError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for EndingError {}

/// An error that ends the run as `kind`
pub fn ending_error(kind: Kind, message: impl Into<String>) -> anyhow::Error {
    anyhow::Error::new(EndingError {
        kind,
        message: message.into(),
    })
}

/// The run's results, once written: the run's own verdict on them
#[derive(Debug, Clone, PartialEq)]
pub struct RunResults {
    /// Every agent completed (the run's own status) and nothing in the results says the run failed
    pub success: bool,
    /// The results are complete but not valid, and why (an engine replay that could not keep up, or was limited by
    /// its client)
    pub not_valid: Option<String>,
    /// The exit status the run ends with when nothing else happens
    pub exit_code: i32,
}

/// What the run's ending says
#[derive(Debug, Clone, Serialize)]
pub struct RunEnding {
    pub kind: Kind,
    /// The results are complete: the run finished, its results are written, and its own status is success
    pub complete: bool,
    /// The results are complete and valid (an engine replay that could not keep up, or was limited by its client,
    /// is complete but not valid)
    pub valid: bool,
    pub phase: Phase,
    pub reason: Option<String>,
    pub started_at: String,
    pub ended_at: String,
    /// Each agent and what was last known of it
    pub agents: BTreeMap<String, String>,
    /// The files of the results folder when the run ended (agents' files as `agents/...`)
    pub results_so_far: Vec<String>,
    /// The exit status of the controller
    pub exit_code: i32,
}

/// What the controller knows about the run as it goes, for whichever ending comes
#[derive(Debug)]
pub struct RunState {
    pub dir: PathBuf,
    pub phase: Phase,
    pub agents: BTreeMap<String, String>,
    pub started_at: chrono::DateTime<chrono::Local>,
    /// The ending, once decided
    decided: Option<RunEnding>,
    /// The run's results, once written
    results: Option<RunResults>,
    /// What the ending's reason is to say besides (a post-processing step that went short)
    notes: Vec<String>,
}

pub type SharedRunState = Arc<Mutex<RunState>>;

impl RunState {
    pub fn new(dir: &Path, agents: &[String]) -> SharedRunState {
        Arc::new(Mutex::new(Self {
            dir: dir.to_path_buf(),
            phase: Phase::Setup,
            agents: agents
                .iter()
                .map(|a| (a.clone(), "not reached yet".to_string()))
                .collect(),
            started_at: chrono::Local::now(),
            decided: None,
            results: None,
            notes: Vec::new(),
        }))
    }
}

fn lock(state: &SharedRunState) -> std::sync::MutexGuard<'_, RunState> {
    state.lock().unwrap_or_else(|e| e.into_inner())
}

/// Set the phase of `state`
pub fn set_phase(state: &SharedRunState, phase: Phase) {
    lock(state).phase = phase;
}

/// The phase of `state`
pub fn phase(state: &SharedRunState) -> Phase {
    lock(state).phase
}

/// Note what is known of `agent`
pub fn set_agent(state: &SharedRunState, agent: &str, what: impl Into<String>) {
    lock(state).agents.insert(agent.to_string(), what.into());
}

/// The run's results are written: what it says of them
pub fn record_results(state: &SharedRunState, results: RunResults) {
    lock(state).results = Some(results);
}

/// The run's results, if they are written
pub fn results(state: &SharedRunState) -> Option<RunResults> {
    lock(state).results.clone()
}

/// A note for the ending's reason
pub fn add_note(state: &SharedRunState, note: impl Into<String>) {
    lock(state).notes.push(note.into());
}

/// The ending of the run, if it is decided
pub fn decided(state: &SharedRunState) -> Option<RunEnding> {
    lock(state).decided.clone()
}

/// How a run that failed with `error` in `phase` ended: the kind its error carries, else the phase's
pub fn classify(phase: Phase, error: &anyhow::Error) -> Kind {
    if let Some(e) = error.chain().find_map(|e| e.downcast_ref::<EndingError>()) {
        return e.kind;
    }
    match phase {
        Phase::Connect | Phase::Ping => Kind::Unreachable,
        Phase::Preflight => Kind::PreflightFailed,
        Phase::Startup => Kind::StartupFailed,
        Phase::Run => Kind::AgentFailed,
        Phase::Setup | Phase::Post => Kind::Error,
    }
}

/// Decide the ending, once: in one step under the lock, the first decision is taken and every later one refused (None).
fn decide(
    state: &SharedRunState,
    kind: Kind,
    reason: Option<String>,
    exit_code: i32,
) -> Option<RunEnding> {
    let mut s = lock(state);
    if s.decided.is_some() {
        return None;
    }
    let complete =
        kind == Kind::Complete && s.results.as_ref().map_or(exit_code == 0, |r| r.success);
    let not_valid = s.results.as_ref().and_then(|r| r.not_valid.clone());
    let mut said: Vec<String> = Vec::new();
    if complete {
        said.extend(not_valid.iter().map(|w| format!("not valid: {w}")));
    }
    said.extend(reason);
    said.extend(s.notes.iter().cloned());
    let ending = RunEnding {
        kind,
        complete,
        valid: complete && not_valid.is_none(),
        phase: s.phase,
        reason: (!said.is_empty()).then(|| said.join("; ")),
        started_at: s.started_at.to_rfc3339(),
        ended_at: chrono::Local::now().to_rfc3339(),
        agents: s.agents.clone(),
        results_so_far: Vec::new(),
        exit_code,
    };
    s.decided = Some(ending.clone());
    Some(ending)
}

/// What [`end`] did
#[derive(Debug, Clone)]
pub struct Ended {
    /// The ending that holds: this call's, or the one decided before it
    pub kind: Kind,
    /// The exit status of the controller, the decided ending's
    pub exit_code: i32,
    /// This call decided the ending and its report is written
    pub written: bool,
}

/// End the run of `state` as `kind`, unless its ending is decided already: decide it (once), then write its report
/// outside the lock and within [`ENDING_WRITE_LIMIT`]. A failed or late report is said on stderr, with the ending's kind.
/// Returns the ending that holds, whose exit status is the controller's.
pub fn end(state: &SharedRunState, kind: Kind, reason: Option<String>, exit_code: i32) -> Ended {
    end_within(state, kind, reason, exit_code, ENDING_WRITE_LIMIT)
}

fn end_within(
    state: &SharedRunState,
    kind: Kind,
    reason: Option<String>,
    exit_code: i32,
    limit: std::time::Duration,
) -> Ended {
    let Some(ending) = decide(state, kind, reason, exit_code) else {
        let held = decided(state).expect("decided");
        return Ended {
            kind: held.kind,
            exit_code: held.exit_code,
            written: false,
        };
    };
    let dir = lock(state).dir.clone();
    let (tx, rx) = std::sync::mpsc::channel();
    let report = ending.clone();
    std::thread::spawn(move || {
        let _ = tx.send(write_report(&dir, report));
    });
    let written = match rx.recv_timeout(limit) {
        Ok(Ok(())) => true,
        Ok(Err(e)) => {
            eprintln!(
                "Failed to write the report of the run's ending ({}): {e:#}",
                kind.name()
            );
            false
        }
        Err(_) => {
            eprintln!(
                "The report of the run's ending ({}) was not written within {} s",
                kind.name(),
                limit.as_secs_f64()
            );
            false
        }
    };
    Ended {
        kind,
        exit_code: ending.exit_code,
        written,
    }
}

/// Every file under `dir`, relative to it, in order (the ending's own file left out)
fn files_under(dir: &Path) -> Vec<String> {
    let mut files = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&d) else {
            continue;
        };
        for e in entries.flatten() {
            let p = e.path();
            if p.is_dir() {
                stack.push(p);
            } else if let Ok(rel) = p.strip_prefix(dir) {
                let rel = rel.to_string_lossy().into_owned();
                if rel != ENDING_FILE {
                    files.push(rel);
                }
            }
        }
    }
    files.sort();
    files
}

/// The first line of STATUS for `e`
fn status_line(e: &RunEnding) -> String {
    if e.complete && e.valid {
        format!("{STATUS_LINE_PREFIX}{STATUS_SUCCESS}")
    } else if e.complete {
        let why = e
            .reason
            .as_deref()
            .and_then(|r| r.strip_prefix("not valid: "))
            .map(|r| r.split("; ").next().unwrap_or(r))
            .unwrap_or("see the report");
        format!("{STATUS_LINE_PREFIX}{STATUS_COMPLETE_NOT_VALID}: {why}")
    } else {
        format!(
            "{STATUS_LINE_PREFIX}{STATUS_FAILURE} ({}, results incomplete)",
            e.kind.name()
        )
    }
}

/// Write the report of a decided ending: `run_ending.json` (never a second one) and its section of `STATUS.txt` (whose
/// first line then states the outcome) first; then, as a step whose failure is noted but stops nothing, the marks of the
/// results (the metadata, and the TSVs of a run that did not complete).
fn write_report(dir: &Path, mut ending: RunEnding) -> Result<()> {
    ending.results_so_far = files_under(dir);
    let path = dir.join(ENDING_FILE);
    let text = serde_json::to_string_pretty(&ending).context("the run's ending")? + "\n";
    {
        use std::io::Write;
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
            .with_context(|| format!("cannot write {} (once only)", path.display()))?;
        f.write_all(text.as_bytes())
            .with_context(|| format!("cannot write {}", path.display()))?;
    }
    let status = dir.join(STATUS_FILE);
    let old = std::fs::read_to_string(&status).unwrap_or_else(|_| {
        format!(
            "{}\nTimestamp: {}\n",
            status_line(&ending),
            chrono::Local::now().format("%Y-%m-%d %H:%M:%S")
        )
    });
    // The first line states the final outcome, whatever the run wrote there.
    let rest = match old.split_once('\n') {
        Some((first, rest)) if first.starts_with(STATUS_LINE_PREFIX) => rest.to_string(),
        _ => old,
    };
    let text = format!("{}\n{rest}{}", status_line(&ending), section(&ending));
    std::fs::write(&status, text).with_context(|| format!("cannot write {}", status.display()))?;
    let marked = if ending.complete {
        mark_metadata(dir, &ending)
    } else {
        mark_incomplete(dir, &ending)
    };
    if let Err(e) = marked {
        let note = format!("The results could not all be marked: {e:#}");
        eprintln!("{note}");
        use std::io::Write;
        let _ = std::fs::OpenOptions::new()
            .append(true)
            .open(&status)
            .and_then(|mut f| f.write_all(format!("Note: {note}\n").as_bytes()));
    }
    Ok(())
}

/// `metadata.json`, if there, says whether the run completed and how it ended.
fn mark_metadata(dir: &Path, e: &RunEnding) -> Result<()> {
    let path = dir.join(METADATA_FILE);
    let Ok(text) = std::fs::read_to_string(&path) else {
        return Ok(());
    };
    let mut meta: serde_json::Value =
        serde_json::from_str(&text).with_context(|| format!("cannot read {}", path.display()))?;
    if let Some(o) = meta.as_object_mut() {
        o.insert("complete".into(), e.complete.into());
        o.insert("ending".into(), e.kind.name().into());
    }
    std::fs::write(&path, serde_json::to_string_pretty(&meta)? + "\n")
        .with_context(|| format!("cannot write {}", path.display()))
}

/// The results of a run that did not complete say so: the metadata, and a last line of every results TSV of the folder.
fn mark_incomplete(dir: &Path, e: &RunEnding) -> Result<()> {
    mark_metadata(dir, e)?;
    let mark = format!(
        "{INCOMPLETE_TSV_MARK}: the run ended as {} in phase {:?}; these results do not cover the whole run\n",
        e.kind.name(),
        e.phase
    );
    for name in files_under(dir) {
        if !name.ends_with(".tsv") || name.contains('/') {
            continue;
        }
        let path = dir.join(&name);
        let text = std::fs::read_to_string(&path).unwrap_or_default();
        if text.contains(INCOMPLETE_TSV_MARK) {
            continue;
        }
        let sep = if text.is_empty() || text.ends_with('\n') {
            ""
        } else {
            "\n"
        };
        use std::io::Write;
        std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .and_then(|mut f| f.write_all(format!("{sep}{mark}").as_bytes()))
            .with_context(|| format!("cannot mark {} incomplete", path.display()))?;
    }
    Ok(())
}

fn section(e: &RunEnding) -> String {
    let mut t = format!("\n{ENDING_SECTION}\n");
    t.push_str(&format!(
        "Ending: {} (in phase {:?})\n",
        e.kind.name(),
        e.phase
    ));
    t.push_str(&format!(
        "Started: {}\nEnded: {}\n",
        e.started_at, e.ended_at
    ));
    if let Some(r) = &e.reason {
        t.push_str(&format!("Why: {r}\n"));
    }
    t.push_str("Agents:\n");
    for (a, what) in &e.agents {
        t.push_str(&format!("  {a}: {what}\n"));
    }
    t.push_str(&format!(
        "Results: {} ({})\n",
        if e.complete {
            "complete"
        } else {
            "INCOMPLETE, the run did not finish"
        },
        e.results_so_far.join(", ")
    ));
    t.push_str(&format!("Exit status: {}\n", e.exit_code));
    t
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read_json(dir: &Path) -> serde_json::Value {
        serde_json::from_str(&std::fs::read_to_string(dir.join(ENDING_FILE)).unwrap()).unwrap()
    }

    fn status(dir: &Path) -> String {
        std::fs::read_to_string(dir.join(STATUS_FILE)).unwrap()
    }

    #[test]
    fn an_ending_says_how_when_why_and_who() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("config.yaml"), "x").unwrap();
        let state = RunState::new(dir.path(), &["a".to_string(), "b".to_string()]);
        set_phase(&state, Phase::Ping);
        set_agent(&state, "b", "runs build src-1, not the controller's");
        let e = end(
            &state,
            Kind::BuildRefused,
            Some("agents of another build".into()),
            1,
        );
        assert!(e.written && e.exit_code == 1);
        assert!(!decided(&state).unwrap().complete);
        let json = read_json(dir.path());
        assert_eq!(
            (json["kind"].as_str(), json["phase"].as_str()),
            (Some("build_refused"), Some("ping"))
        );
        assert_eq!(json["agents"]["a"], "not reached yet");
        assert_eq!(json["results_so_far"][0], "config.yaml");
        let status = status(dir.path());
        assert!(
            status.starts_with("TEST STATUS: FAILURE (build_refused"),
            "{status}"
        );
        assert!(
            status.contains("Ending: build_refused (in phase Ping)")
                && status.contains("INCOMPLETE"),
            "{status}"
        );
    }

    /// A STATUS the run wrote itself is kept, and the ending added to it.
    #[test]
    fn the_ending_is_added_to_a_status() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(STATUS_FILE), "TEST STATUS: SUCCESS\nmore\n").unwrap();
        let state = RunState::new(dir.path(), &[]);
        set_phase(&state, Phase::Post);
        end(&state, Kind::Complete, None, 0);
        let status = status(dir.path());
        assert!(
            status.starts_with("TEST STATUS: SUCCESS\nmore\n")
                && status.contains("Results: complete"),
            "{status}"
        );
    }

    /// Review of B-006, point 5: never SUCCESS above an ending that is not complete.
    #[test]
    fn the_first_line_of_status_states_the_final_outcome() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(STATUS_FILE), "TEST STATUS: SUCCESS\nmore\n").unwrap();
        let state = RunState::new(dir.path(), &[]);
        set_phase(&state, Phase::Post);
        end(&state, Kind::Interrupted, Some("SIGINT".into()), 130);
        let status = status(dir.path());
        assert!(
            status.starts_with("TEST STATUS: FAILURE (interrupted, results incomplete)\nmore\n"),
            "{status}"
        );
    }

    /// Review of B-006, point 1: of endings that race, one is decided, written once, and its exit status is everyone's.
    #[test]
    fn endings_that_race_make_one() {
        for _ in 0..20 {
            let dir = tempfile::tempdir().unwrap();
            let state = RunState::new(dir.path(), &[]);
            let handles: Vec<_> = (0..8)
                .map(|i| {
                    let state = Arc::clone(&state);
                    std::thread::spawn(move || {
                        if i % 2 == 0 {
                            end(&state, Kind::Complete, None, 0)
                        } else {
                            end(&state, Kind::Interrupted, Some("SIGINT".into()), 130)
                        }
                    })
                })
                .collect();
            let ends: Vec<Ended> = handles.into_iter().map(|h| h.join().unwrap()).collect();
            assert_eq!(ends.iter().filter(|e| e.written).count(), 1);
            let code = ends[0].exit_code;
            assert!(ends.iter().all(|e| e.exit_code == code));
            let json = read_json(dir.path());
            assert_eq!(json["exit_code"].as_i64(), Some(i64::from(code)));
            assert_eq!(status(dir.path()).matches(ENDING_SECTION).count(), 1);
        }
    }

    /// A second ending is refused: the first holds.
    #[test]
    fn a_second_ending_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let state = RunState::new(dir.path(), &[]);
        set_phase(&state, Phase::Post);
        end(&state, Kind::Complete, None, 0);
        let second = end(&state, Kind::Interrupted, None, 130);
        assert_eq!(
            (second.kind, second.exit_code, second.written),
            (Kind::Complete, 0, false)
        );
        assert_eq!(read_json(dir.path())["kind"], "complete");
        assert_eq!(status(dir.path()).matches(ENDING_SECTION).count(), 1);
    }

    /// Review of B-006, point 4: a report that cannot be written does not change the exit status.
    #[test]
    fn a_report_that_cannot_be_written_keeps_the_exit_status() {
        let dir = tempfile::tempdir().unwrap();
        let state = RunState::new(&dir.path().join("gone"), &[]);
        let e = end(&state, Kind::Interrupted, None, 130);
        assert_eq!((e.exit_code, e.written), (130, false));
    }

    /// A report that takes too long does not hold up the ending.
    #[test]
    fn a_late_report_does_not_hold_up_the_ending() {
        let dir = tempfile::tempdir().unwrap();
        let state = RunState::new(dir.path(), &[]);
        let e = end_within(&state, Kind::Error, None, 1, std::time::Duration::ZERO);
        assert_eq!(e.exit_code, 1);
    }

    /// Review of B-006, point 5: a complete ending whose exit status is not 0 (an engine replay's verdict) is not
    /// complete results.
    #[test]
    fn a_complete_run_with_a_failing_exit_status_is_not_complete() {
        let dir = tempfile::tempdir().unwrap();
        let state = RunState::new(dir.path(), &[]);
        set_phase(&state, Phase::Post);
        end(&state, Kind::Complete, None, 3);
        assert_eq!(read_json(dir.path())["complete"], false);
    }

    /// Review of B-006, point 5: the agents' files are among the results so far, and an incomplete run marks its
    /// results and its metadata.
    #[test]
    fn an_incomplete_run_marks_its_results() {
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path();
        std::fs::create_dir_all(d.join("agents/a1")).unwrap();
        std::fs::write(d.join("agents/a1/results.tsv"), "h\n1\n").unwrap();
        std::fs::write(d.join("results.tsv"), "h\n1\n").unwrap();
        std::fs::write(d.join("01_x_results.tsv"), "h\n1").unwrap();
        std::fs::write(d.join("metadata.json"), "{\"end_time\": \"t\"}").unwrap();
        let state = RunState::new(d, &[]);
        set_phase(&state, Phase::Run);
        end(&state, Kind::HostLost, None, 1);
        let json = read_json(d);
        assert!(
            json["results_so_far"]
                .as_array()
                .unwrap()
                .iter()
                .any(|f| f == "agents/a1/results.tsv"),
            "{json}"
        );
        for f in ["results.tsv", "01_x_results.tsv"] {
            let text = std::fs::read_to_string(d.join(f)).unwrap();
            assert!(
                text.ends_with("these results do not cover the whole run\n")
                    && text.contains("\n# INCOMPLETE: the run ended as host_lost"),
                "{f}: {text}"
            );
        }
        assert!(!std::fs::read_to_string(d.join("agents/a1/results.tsv"))
            .unwrap()
            .contains(INCOMPLETE_TSV_MARK));
        let meta: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(d.join("metadata.json")).unwrap())
                .unwrap();
        assert_eq!(
            (meta["complete"].as_bool(), meta["ending"].as_str()),
            (Some(false), Some("host_lost"))
        );
    }

    /// Review of B-006, point 6: an error is named by the kind it carries, else by its phase; never by its text.
    #[test]
    fn errors_are_named_by_their_kind_and_phase() {
        let plain = |t: &str| anyhow::anyhow!(t.to_string());
        assert_eq!(
            classify(Phase::Ping, &plain("Cannot reach agent a")),
            Kind::Unreachable
        );
        assert_eq!(
            classify(
                Phase::Ping,
                &ending_error(Kind::BuildRefused, "another build")
            ),
            Kind::BuildRefused
        );
        assert_eq!(
            classify(Phase::Preflight, &plain("pre-flight failed")),
            Kind::PreflightFailed
        );
        assert_eq!(
            classify(Phase::Startup, &plain("did not send READY")),
            Kind::StartupFailed
        );
        assert_eq!(
            classify(Phase::Startup, &ending_error(Kind::Interrupted, "SIGINT")),
            Kind::Interrupted
        );
        assert_eq!(
            classify(
                Phase::Run,
                &ending_error(Kind::HostLost, "a: stream error").context("more")
            ),
            Kind::HostLost
        );
        // Words in an error's text decide nothing
        assert_eq!(
            classify(Phase::Run, &plain("S3 GET: connection reset by peer")),
            Kind::AgentFailed
        );
        assert_eq!(
            classify(Phase::Setup, &plain("read: interrupted system call")),
            Kind::Error
        );
    }

    /// Verification of 6529178, point 5: an engine replay that could not keep up is complete but not valid.
    #[test]
    fn a_complete_run_that_is_not_valid_says_so() {
        let dir = tempfile::tempdir().unwrap();
        let state = RunState::new(dir.path(), &[]);
        set_phase(&state, Phase::Post);
        record_results(
            &state,
            RunResults {
                success: true,
                not_valid: Some("cannot keep up: 3.1 times slower".into()),
                exit_code: 3,
            },
        );
        let e = end(&state, Kind::Complete, None, 3);
        assert_eq!(e.exit_code, 3);
        let json = read_json(dir.path());
        assert_eq!(
            (json["complete"].as_bool(), json["valid"].as_bool()),
            (Some(true), Some(false)),
            "{json}"
        );
        let status = status(dir.path());
        assert!(
            status.starts_with(
                "TEST STATUS: COMPLETE, NOT VALID: cannot keep up: 3.1 times slower\n"
            ),
            "{status}"
        );
    }

    /// Verification of 6529178, point 4: SUCCESS only when the run's own status is success too.
    #[test]
    fn a_complete_ending_of_a_failed_run_is_no_success() {
        let dir = tempfile::tempdir().unwrap();
        let state = RunState::new(dir.path(), &[]);
        set_phase(&state, Phase::Post);
        record_results(
            &state,
            RunResults {
                success: false,
                not_valid: None,
                exit_code: 0,
            },
        );
        end(&state, Kind::Complete, None, 0);
        assert_eq!(read_json(dir.path())["complete"], false);
        assert!(status(dir.path()).starts_with("TEST STATUS: FAILURE"));
    }

    /// Verification of 6529178, point 6: marks that cannot be made do not keep the ending from being written; the
    /// failure is noted.
    #[test]
    fn marks_that_fail_do_not_stop_the_ending() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let tsv = dir.path().join("results.tsv");
        std::fs::write(&tsv, "h\n1\n").unwrap();
        std::fs::set_permissions(&tsv, std::fs::Permissions::from_mode(0o444)).unwrap();
        let state = RunState::new(dir.path(), &[]);
        set_phase(&state, Phase::Run);
        let e = end(&state, Kind::AgentFailed, None, 1);
        assert!(e.written);
        assert_eq!(read_json(dir.path())["kind"], "agent_failed");
        let status = status(dir.path());
        assert!(
            status.contains(ENDING_SECTION)
                && status.contains("Note: The results could not all be marked"),
            "{status}"
        );
    }

    /// Notes of the run are part of the reason.
    #[test]
    fn notes_are_part_of_the_reason() {
        let dir = tempfile::tempdir().unwrap();
        let state = RunState::new(dir.path(), &[]);
        add_note(&state, "post-processing skipped after SIGINT");
        end(&state, Kind::Complete, None, 0);
        assert_eq!(
            read_json(dir.path())["reason"],
            "post-processing skipped after SIGINT"
        );
    }
}
