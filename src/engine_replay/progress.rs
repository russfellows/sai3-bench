//! Progress of an engine replay while it runs: every so often (`--progress-secs`), a line for each engine with the share
//! of its operations done and how far it is behind the recording, and a warning as soon as an engine is projected to
//! miss the limit of its stretch. On several hosts each host sends its lines to the controller, which prints them too.

use crate::constants::SCORE_PERCENT;
use serde::{Deserialize, Serialize};

const NS_PER_SEC: f64 = 1e9;
const SECS_PER_MIN: f64 = 60.0;

/// The limit of an engine's stretch, on its own clock (ns since its clock started).
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq)]
pub struct Limit {
    /// Where the stretch ends in the recording
    pub stretch_end_ns: i64,
    /// When it must have ended, at the latest: `stretch_end_ns` times `max_slowdown`
    pub limit_ns: i64,
    pub max_slowdown: f64,
}

/// How far one engine has come.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct EngineProgress {
    pub engine: u32,
    pub done: u64,
    pub planned: u64,
    /// How far it is behind the recording (see `EngineCore::behind_ns`)
    pub behind_ns: i64,
    /// Time since its clock started
    pub elapsed_ns: i64,
    /// With a stretch
    pub limit: Option<Limit>,
}

impl EngineProgress {
    /// When the engine will come to the end of its stretch, at the pace it has gone so far: it has come
    /// `elapsed - behind` of the recording in `elapsed`. None if it has made no progress.
    pub fn projected_end_ns(&self) -> Option<i64> {
        let limit = self.limit?;
        let reached = self.elapsed_ns - self.behind_ns;
        (reached > 0).then(|| {
            (limit.stretch_end_ns as f64 * self.elapsed_ns as f64 / reached as f64).round() as i64
        })
    }
}

/// How far the engines of a host have come at `at_ns` (ns since the replay started).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Progress {
    pub at_ns: i64,
    pub engines: Vec<EngineProgress>,
}

fn minutes(ns: i64) -> f64 {
    ns as f64 / NS_PER_SEC / SECS_PER_MIN
}

/// The lines of a progress report: one for the time, one for each engine, and a warning for each engine projected to
/// miss its limit.
pub fn lines(p: &Progress) -> Vec<String> {
    let mut out = vec![format!("progress after {:.1} min", minutes(p.at_ns))];
    let mut warnings = Vec::new();
    for e in &p.engines {
        let share = if e.planned == 0 {
            SCORE_PERCENT
        } else {
            e.done as f64 / e.planned as f64 * SCORE_PERCENT
        };
        out.push(format!(
            "  engine {:04}: {share:.1} % of its operations done, {:.1} s behind the recording",
            e.engine,
            e.behind_ns as f64 / NS_PER_SEC
        ));
        let Some(limit) = e.limit else {
            continue;
        };
        let allowed = format!(
            "its limit of {:.1} min ({} x the recorded {:.1} min): the replay will stop as cannot keep up",
            minutes(limit.limit_ns),
            limit.max_slowdown,
            minutes(limit.stretch_end_ns)
        );
        match e.projected_end_ns() {
            Some(end) if end > limit.limit_ns => warnings.push(format!(
                "WARNING: engine {:04} is projected to come to the end of its stretch after {:.1} min, past {allowed}",
                e.engine,
                minutes(end)
            )),
            Some(_) => {}
            None => warnings.push(format!(
                "WARNING: engine {:04} has made no progress in the recording; it cannot reach {allowed}",
                e.engine
            )),
        }
    }
    out.extend(warnings);
    out
}
