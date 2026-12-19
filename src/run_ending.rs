//! How a distributed run ended (B-006). Every ending, also a refused build, an agent unreachable at the start, a failed
//! pre-flight, a startup failure or timeout, Ctrl-C at any point and a host lost in the middle, finishes the results
//! folder: `run_ending.json` and a section of `STATUS.txt` say how, when and why the run ended, which agents were
//! involved, and what results exist so far, marked incomplete unless the run finished.

use anyhow::{Context, Result};
use serde::Serialize;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

/// The file of the ending in the results folder
pub const ENDING_FILE: &str = "run_ending.json";
const STATUS_FILE: &str = "STATUS.txt";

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
    /// Streams open, waiting for READY
    Startup,
    Run,
    /// After the run: writing results
    Post,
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
    /// Ctrl-C or SIGTERM
    Interrupted,
    /// Anything else
    Error,
}

/// What the run's ending says
#[derive(Debug, Clone, Serialize)]
pub struct RunEnding {
    pub kind: Kind,
    /// The results are complete only after a complete run
    pub complete: bool,
    pub phase: Phase,
    pub reason: Option<String>,
    pub started_at: String,
    pub ended_at: String,
    /// Each agent and what was last known of it
    pub agents: BTreeMap<String, String>,
    /// The files of the results folder when the run ended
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
    /// The ending is written
    pub ended: bool,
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
            ended: false,
        }))
    }
}

/// Set the phase of `state`
pub fn set_phase(state: &SharedRunState, phase: Phase) {
    state.lock().unwrap_or_else(|e| e.into_inner()).phase = phase;
}

/// Note what is known of `agent`
pub fn set_agent(state: &SharedRunState, agent: &str, what: impl Into<String>) {
    state
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .agents
        .insert(agent.to_string(), what.into());
}

/// How a run that failed with `error` in `phase` ended
pub fn classify(phase: Phase, error: &str) -> Kind {
    let e = error.to_lowercase();
    if e.contains("interrupted") {
        return Kind::Interrupted;
    }
    if e.contains("another build") {
        return Kind::BuildRefused;
    }
    match phase {
        Phase::Connect | Phase::Ping => Kind::Unreachable,
        Phase::Preflight => Kind::PreflightFailed,
        Phase::Startup => Kind::StartupFailed,
        Phase::Run
            if e.contains("stream error")
                || e.contains("connection")
                || e.contains("sent no update")
                || e.contains("no progress")
                || e.contains("closed its stream") =>
        {
            Kind::HostLost
        }
        Phase::Run => Kind::AgentFailed,
        Phase::Setup | Phase::Post => Kind::Error,
    }
}

/// Write the ending of the run of `state`: `run_ending.json`, and its section of `STATUS.txt` (written whole if the run
/// left none). Once only.
pub fn write(
    state: &SharedRunState,
    kind: Kind,
    reason: Option<String>,
    exit_code: i32,
) -> Result<RunEnding> {
    let mut s = state.lock().unwrap_or_else(|e| e.into_inner());
    s.ended = true;
    let mut files: Vec<String> = std::fs::read_dir(&s.dir)
        .map(|d| {
            d.flatten()
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .filter(|n| n != ENDING_FILE)
                .collect()
        })
        .unwrap_or_default();
    files.sort();
    let ending = RunEnding {
        kind,
        complete: kind == Kind::Complete,
        phase: s.phase,
        reason,
        started_at: s.started_at.to_rfc3339(),
        ended_at: chrono::Local::now().to_rfc3339(),
        agents: s.agents.clone(),
        results_so_far: files,
        exit_code,
    };
    std::fs::write(
        s.dir.join(ENDING_FILE),
        serde_json::to_string_pretty(&ending).context("the run's ending")? + "\n",
    )
    .with_context(|| format!("cannot write {}", s.dir.join(ENDING_FILE).display()))?;
    let status = s.dir.join(STATUS_FILE);
    let mut text = std::fs::read_to_string(&status).unwrap_or_else(|_| {
        format!(
            "TEST STATUS: {}\nTimestamp: {}\n",
            if ending.complete {
                "SUCCESS"
            } else {
                "FAILURE"
            },
            chrono::Local::now().format("%Y-%m-%d %H:%M:%S")
        )
    });
    text.push_str(&section(&ending));
    std::fs::write(&status, text).with_context(|| format!("cannot write {}", status.display()))?;
    Ok(ending)
}

fn section(e: &RunEnding) -> String {
    let mut t = String::from("\n=== How the run ended ===\n");
    t.push_str(&format!("Ending: {:?} (in phase {:?})\n", e.kind, e.phase));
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

    #[test]
    fn an_ending_says_how_when_why_and_who() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("config.yaml"), "x").unwrap();
        let state = RunState::new(dir.path(), &["a".to_string(), "b".to_string()]);
        set_phase(&state, Phase::Ping);
        set_agent(&state, "b", "runs build src-1, not the controller's");
        let e = write(
            &state,
            Kind::BuildRefused,
            Some("agents of another build".into()),
            1,
        )
        .unwrap();
        assert!(!e.complete && state.lock().unwrap().ended);
        let json: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(dir.path().join(ENDING_FILE)).unwrap())
                .unwrap();
        assert_eq!(
            (json["kind"].as_str(), json["phase"].as_str()),
            (Some("build_refused"), Some("ping"))
        );
        assert_eq!(json["agents"]["a"], "not reached yet");
        assert_eq!(json["results_so_far"][0], "config.yaml");
        let status = std::fs::read_to_string(dir.path().join(STATUS_FILE)).unwrap();
        assert!(status.starts_with("TEST STATUS: FAILURE"), "{status}");
        assert!(
            status.contains("Ending: BuildRefused (in phase Ping)")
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
        write(&state, Kind::Complete, None, 0).unwrap();
        let status = std::fs::read_to_string(dir.path().join(STATUS_FILE)).unwrap();
        assert!(
            status.starts_with("TEST STATUS: SUCCESS\nmore\n")
                && status.contains("Results: complete"),
            "{status}"
        );
    }

    #[test]
    fn errors_are_named_by_their_phase_and_text() {
        assert_eq!(
            classify(Phase::Ping, "Cannot reach agent a"),
            Kind::Unreachable
        );
        assert_eq!(
            classify(Phase::Ping, "agents of another build than the controller's"),
            Kind::BuildRefused
        );
        assert_eq!(
            classify(Phase::Preflight, "pre-flight failed"),
            Kind::PreflightFailed
        );
        assert_eq!(
            classify(Phase::Startup, "did not send READY"),
            Kind::StartupFailed
        );
        assert_eq!(
            classify(Phase::Startup, "Interrupted by SIGINT"),
            Kind::Interrupted
        );
        assert_eq!(
            classify(Phase::Run, "Agent a stream error: lost"),
            Kind::HostLost
        );
        assert_eq!(
            classify(Phase::Run, "Execute stage failed"),
            Kind::AgentFailed
        );
    }
}
