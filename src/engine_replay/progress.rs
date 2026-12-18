//! Progress of an engine replay while it runs: every so often (`--progress-secs`), a line for each engine with the share
//! of its operations done and how far it is behind the recording, and a warning as soon as an engine is projected to
//! miss the limit of its stretch. Samples are taken on a timer from what the engines last published, so an engine that
//! waits for an operation that never ends is shown falling further behind. On several hosts each host sends its
//! reports to the controller, which prints them.

use crate::constants::{ENGINE_PROGRESS_TREND_INTERVALS, SCORE_PERCENT};
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;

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

/// What an engine last published about itself (on its own clock, ns since the replay started).
#[derive(Debug, Clone, Default)]
pub struct EngineState {
    pub engine: u32,
    pub done: u64,
    pub planned: u64,
    pub delay_ns: i64,
    /// The delay of its last load whose start is known, and the recorded start of the next load if its start is not
    /// known (see `EngineCore::schedule_state`)
    pub last_delay_ns: i64,
    pub next_load_rec_start_ns: Option<i64>,
    /// The earliest recorded end of an operation still under way (its due time plus its recorded length)
    pub oldest_running_end_ns: Option<i64>,
    pub finished: bool,
    pub limit: Option<Limit>,
}

impl EngineState {
    /// How far the engine is behind the recording at `now`: the delay of its last load, or how long the next load or
    /// the oldest operation under way is overdue.
    pub fn behind_ns(&self, now: i64) -> i64 {
        let overdue = |t: Option<i64>| t.map_or(0, |t| now - t);
        self.last_delay_ns
            .max(overdue(self.next_load_rec_start_ns))
            .max(overdue(self.oldest_running_end_ns))
            .max(0)
    }
}

/// When an engine will come to the end of its stretch.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq)]
pub enum Projection {
    /// No stretch, or the engine has finished
    Unknown,
    /// It has come to the end of the stretch in the recording
    Reached,
    /// At the pace of the last samples, at this time on its own clock
    Ends(i64),
    /// It has not moved in the recording over the last samples
    NoProgress,
}

/// The projection from the last samples (`elapsed`, `behind`) on the engine's own clock, oldest first. With one sample,
/// the pace since the start.
pub fn project(samples: &[(i64, i64)], limit: &Limit) -> Projection {
    let Some(&(elapsed, behind)) = samples.last() else {
        return Projection::Unknown;
    };
    let reached = elapsed - behind;
    if reached >= limit.stretch_end_ns {
        return Projection::Reached;
    }
    let (from_elapsed, from_reached) = match samples.first() {
        Some(&(e, b)) if samples.len() > 1 => (e, e - b),
        _ => (0, 0),
    };
    let (de, dr) = (elapsed - from_elapsed, reached - from_reached);
    if de <= 0 || dr <= 0 {
        return Projection::NoProgress;
    }
    let left = (limit.stretch_end_ns - reached) as f64;
    Projection::Ends(elapsed + (left * de as f64 / dr as f64).round() as i64)
}

/// How far one engine has come.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct EngineProgress {
    pub engine: u32,
    pub done: u64,
    pub planned: u64,
    pub behind_ns: i64,
    /// Time since its clock started
    pub elapsed_ns: i64,
    pub finished: bool,
    /// With a stretch
    pub limit: Option<Limit>,
    pub projection: Projection,
}

/// How far the engines of a host have come at `at_ns` (ns since the replay started).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Progress {
    pub at_ns: i64,
    pub engines: Vec<EngineProgress>,
}

/// Samples over time, for the projections: the last `ENGINE_PROGRESS_TREND_INTERVALS` intervals of each engine.
#[derive(Debug, Default)]
pub struct Trend {
    samples: std::collections::HashMap<u32, VecDeque<(i64, i64)>>,
}

impl Trend {
    /// A report from what the engines published, at `now`.
    pub fn report(&mut self, states: &[EngineState], now: i64) -> Progress {
        let engines = states
            .iter()
            .map(|s| {
                let behind = s.behind_ns(now);
                let elapsed = now - s.delay_ns;
                let window = self.samples.entry(s.engine).or_default();
                window.push_back((elapsed, behind));
                while window.len() > ENGINE_PROGRESS_TREND_INTERVALS + 1 {
                    window.pop_front();
                }
                let projection = match (&s.limit, s.finished) {
                    (Some(limit), false) => project(window.make_contiguous(), limit),
                    _ => Projection::Unknown,
                };
                EngineProgress {
                    engine: s.engine,
                    done: s.done,
                    planned: s.planned,
                    behind_ns: behind,
                    elapsed_ns: elapsed,
                    finished: s.finished,
                    limit: s.limit,
                    projection,
                }
            })
            .collect();
        Progress {
            at_ns: now,
            engines,
        }
    }
}

fn minutes(ns: i64) -> f64 {
    ns as f64 / NS_PER_SEC / SECS_PER_MIN
}

/// The lines of a progress report: one for the time, one for each engine, each followed by its warning if it is
/// projected to miss its limit.
pub fn lines(p: &Progress) -> Vec<String> {
    let mut out = vec![format!("progress after {:.1} min", minutes(p.at_ns))];
    for e in &p.engines {
        if e.finished {
            out.push(format!("  engine {:04}: done", e.engine));
            continue;
        }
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
        match e.projection {
            Projection::Ends(end) if end > limit.limit_ns => out.push(format!(
                "  WARNING: engine {:04} is projected to come to the end of its stretch after {:.1} min, past {allowed}",
                e.engine,
                minutes(end)
            )),
            Projection::NoProgress => out.push(format!(
                "  WARNING: engine {:04} has made no progress in the recording over the last {} reports; it cannot reach {allowed}",
                e.engine, ENGINE_PROGRESS_TREND_INTERVALS
            )),
            _ => {}
        }
    }
    out
}
