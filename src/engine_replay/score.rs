//! Scores of an engine replay: the GPU time saved, output tokens per second against two baselines, and an estimated
//! time to the first token. They come from measured speeds, not from a GPU:
//!
//! - An engine (one model instance, on one or more GPUs) spends GPU time on three things, each of which holds up every
//!   session on it: decoding the output tokens, recomputing the prompt tokens that nothing provided, and waiting for its
//!   loads. GPU time = output tokens / decode speed + tokens recomputed / recompute speed + load time. The load time is
//!   the time the engine had any load under way (the union of its loads' intervals): it cannot be held twice in the
//!   same instant. Recompute is a sum: GPU compute is done one after the other.
//! - The requests come from a requests file next to the trace (one row per request of the recording: its loads, prompt
//!   tokens, tokens the engine and the cache had, output tokens and time to the first token). The output tokens are a
//!   fixed count from the recording, so that setups compare on the same work.
//! - **GPU time saved** = (recompute time the loads avoided − load time) / (recompute time a perfect storage would
//!   avoid): 0 is no better than recomputing everything, 1 is instant storage, below 0 is worse than no cache. Tokens a
//!   request loads count up to the prompt tokens the engine did not already have.
//! - **Output tokens per second** = output tokens / GPU time, with the same for no storage cache (every prompt token
//!   recomputed) and for perfect storage (every loaded token free), and where the result lies between them.
//! - **Estimated time to the first token** = the recorded one + the extra load time (or the recompute that replaced a
//!   load), never below 0. It holds only while the replay keeps the recording's schedule.
//! - A request whose load did not end counts: the tokens of that load are recomputed (it avoided nothing), and its load
//!   time is charged up to the stop.

use super::report::{Dist, ReportSettings};
use super::{EngineRun, LoadRecord, OpRecord};
use crate::constants::{
    ENGINE_LATE_START_NS, REQUESTS_FIRST_ROW_LINE, SCORE_LATE_SHARE, SCORE_NS_PER_MS,
    SCORE_NS_PER_SEC, SCORE_PASS_MARK, SCORE_PERCENT, SCORE_UNRELIABLE_SHARE, SCORE_WARNING_SHARE,
};
use anyhow::{bail, Context, Result};
use serde::Serialize;
use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::Arc;

/// A value the requests file does not have
const NOT_KNOWN: &str = "-";
/// The columns used, found by name; others are ignored.
const COL_REQUEST: &str = "request";
const COL_CLIENT: &str = "client_id";
const COL_FIRST_OP: &str = "first_op";
const COL_LOADS: &str = "loads";
const COL_PROMPT: &str = "prompt_tokens";
const COL_ENGINE_HITS: &str = "engine_hit_tokens";
const COL_STORAGE_HITS: &str = "storage_hit_tokens";
const COL_OUTPUT: &str = "output_tokens";
const COL_TTFT: &str = "ttft_ns";
const COL_ROUND: &str = "round";
const COLUMNS: [&str; 10] = [
    COL_REQUEST,
    COL_CLIENT,
    COL_FIRST_OP,
    COL_LOADS,
    COL_PROMPT,
    COL_ENGINE_HITS,
    COL_STORAGE_HITS,
    COL_OUTPUT,
    COL_TTFT,
    COL_ROUND,
];

/// One request of the recording.
#[derive(Debug, Clone, PartialEq)]
pub struct Request {
    pub number: u32,
    pub client: String,
    /// Trace row (`idx`) of its first operation, if it has any
    pub first_op: Option<u64>,
    /// Its load numbers
    pub loads: Vec<u32>,
    pub prompt_tokens: u64,
    /// Prompt tokens the engine had in its own memory: free in every setup
    pub engine_hit_tokens: u64,
    /// Prompt tokens the cache provided in the recording
    pub storage_hit_tokens: u64,
    /// None: no finished round (open when the recording stopped), or no match in the file of output tokens
    pub output_tokens: Option<u64>,
    pub ttft_ns: Option<i64>,
    /// The same round in another recording of the same sessions: the worker (the client across recordings) and its
    /// round number
    pub round: Option<String>,
}

/// The requests of a trace.
#[derive(Debug, Clone, Default)]
pub struct Requests {
    pub rows: Vec<Request>,
}

/// How the output tokens of another recording matched (`Requests::with_output_from`).
#[derive(Debug, Clone, Default, Serialize, PartialEq)]
pub struct OutputMatch {
    /// Rounds found in both, with equal prompt tokens
    pub matched: u64,
    /// Rounds found in both with other prompt tokens: not the same request, so not used
    pub prompt_differs: u64,
    /// Rounds of this recording that the other has not (or has without output tokens)
    pub missing: u64,
    /// Rounds of the other recording that this one has not
    pub extra: u64,
}

fn known<T: std::str::FromStr>(text: &str, what: &str) -> Result<Option<T>> {
    if text == NOT_KNOWN {
        return Ok(None);
    }
    text.parse()
        .map(Some)
        .map_err(|_| anyhow::anyhow!("{what} is not a number: {text:?}"))
}

fn number<T: std::str::FromStr>(text: &str, what: &str) -> Result<T> {
    known(text, what)?.with_context(|| format!("{what} is missing"))
}

impl Requests {
    pub fn read(path: &Path) -> Result<Self> {
        let text = std::fs::read_to_string(path)
            .with_context(|| format!("cannot read the requests file {}", path.display()))?;
        Self::parse(&text).with_context(|| format!("requests file {}", path.display()))
    }

    /// A requests file: tab-separated with a header; `-` where a value is not known.
    pub fn parse(text: &str) -> Result<Self> {
        let mut lines = text.lines();
        let head: Vec<&str> = lines
            .next()
            .context("the file is empty")?
            .split('\t')
            .collect();
        let at: HashMap<&str, usize> = COLUMNS
            .iter()
            .map(|c| {
                head.iter()
                    .position(|h| h == c)
                    .map(|i| (*c, i))
                    .with_context(|| format!("it has no column {c}"))
            })
            .collect::<Result<_>>()?;
        let mut rows = Vec::new();
        for (n, line) in lines.enumerate().filter(|(_, l)| !l.is_empty()) {
            let fields: Vec<&str> = line.split('\t').collect();
            let row = || -> Result<Request> {
                let f = |name: &str| {
                    fields
                        .get(at[name])
                        .copied()
                        .with_context(|| format!("it has no {name}"))
                };
                let loads = match f(COL_LOADS)? {
                    NOT_KNOWN => Vec::new(),
                    list => list
                        .split(',')
                        .map(|l| number(l, "a load"))
                        .collect::<Result<_>>()?,
                };
                Ok(Request {
                    number: number(f(COL_REQUEST)?, "the request")?,
                    client: f(COL_CLIENT)?.to_string(),
                    first_op: known(f(COL_FIRST_OP)?, "the first operation")?,
                    loads,
                    prompt_tokens: number(f(COL_PROMPT)?, "the prompt tokens")?,
                    engine_hit_tokens: number(f(COL_ENGINE_HITS)?, "the engine's tokens")?,
                    storage_hit_tokens: number(f(COL_STORAGE_HITS)?, "the cache's tokens")?,
                    output_tokens: known(f(COL_OUTPUT)?, "the output tokens")?,
                    ttft_ns: known(f(COL_TTFT)?, "the time to the first token")?,
                    round: Some(f(COL_ROUND)?)
                        .filter(|r| *r != NOT_KNOWN)
                        .map(str::to_string),
                })
            };
            rows.push(row().with_context(|| format!("line {}", n + REQUESTS_FIRST_ROW_LINE))?);
        }
        Ok(Self { rows })
    }

    /// Clients (sessions running at once) of the recording
    pub fn clients(&self) -> usize {
        self.rows
            .iter()
            .map(|r| &r.client)
            .collect::<HashSet<_>>()
            .len()
    }

    /// The rows by round; a round twice is refused.
    fn by_round(&self, which: &str) -> Result<HashMap<&str, &Request>> {
        let mut out = HashMap::new();
        for r in &self.rows {
            if let Some(k) = r.round.as_deref() {
                if out.insert(k, r).is_some() {
                    bail!("round {k} is in {which} requests file twice");
                }
            }
        }
        Ok(out)
    }

    /// The same requests with the output tokens of `other`, a recording of the same sessions. A request matches the
    /// row of `other` with its round (the worker, which is the client across recordings, and the round number) and the
    /// same prompt tokens; otherwise it has none. A round twice in either file is refused.
    pub fn with_output_from(&self, other: &Requests) -> Result<(Requests, OutputMatch)> {
        let mine = self.by_round("this")?;
        let theirs = other.by_round("the other")?;
        let mut m = OutputMatch {
            extra: theirs.keys().filter(|k| !mine.contains_key(*k)).count() as u64,
            ..OutputMatch::default()
        };
        let rows = self
            .rows
            .iter()
            .map(|r| {
                let output = r.round.as_deref().and_then(|k| match theirs.get(k) {
                    Some(t) if t.prompt_tokens != r.prompt_tokens => {
                        m.prompt_differs += 1;
                        None
                    }
                    Some(t) if t.output_tokens.is_some() => {
                        m.matched += 1;
                        t.output_tokens
                    }
                    _ => {
                        m.missing += 1;
                        None
                    }
                });
                Request {
                    output_tokens: output,
                    ..r.clone()
                }
            })
            .collect();
        Ok((Requests { rows }, m))
    }

    /// Requests without any operation: they cannot be placed in time, so they are counted apart
    fn without_operations(&self) -> u64 {
        self.rows.iter().filter(|r| r.first_op.is_none()).count() as u64
    }
}

/// The settings of the scores.
#[derive(Debug, Clone)]
pub struct ScoreSettings {
    pub requests: Arc<Requests>,
    /// The requests file whose output tokens were used, if not the trace's own, and how its rounds matched
    pub output_from: Option<String>,
    pub output_match: Option<OutputMatch>,
    /// Output tokens per second of one engine at the recorded number of sessions
    pub decode_tokens_per_sec: f64,
    pub decode_sessions: Option<u32>,
    pub decode_source: Option<String>,
    pub recompute_tokens_per_sec: f64,
    pub recompute_source: Option<String>,
    pub kv_bytes_per_token: u64,
}

/// The scores of some engines, over their measured requests.
#[derive(Debug, Clone, Default, Serialize, PartialEq)]
pub struct Score {
    pub requests: u64,
    pub output_tokens: u64,
    /// GPU time and its parts
    pub gpu_time_ns: i64,
    pub decode_ns: i64,
    pub recompute_ns: i64,
    /// The time each engine had any load under way, summed over the engines
    pub load_ns: i64,
    pub tokens_per_sec: Option<f64>,
    /// The same divided by the GPUs of an engine
    pub tokens_per_sec_per_gpu: Option<f64>,
    pub no_cache_tokens_per_sec: Option<f64>,
    pub perfect_tokens_per_sec: Option<f64>,
    /// Where `tokens_per_sec` lies from no cache (0) to perfect storage (1)
    pub between: Option<f64>,
    pub gpu_time_saved: Option<f64>,
    /// Tokens the cache provided in the recording, and tokens the replay's loads provided (up to each prompt)
    pub recorded_storage_hit_tokens: u64,
    pub loaded_tokens: u64,
    pub ttft_estimated: Dist,
    pub ttft_recorded: Dist,
}

#[derive(Debug, Clone, Default, Serialize, PartialEq)]
pub struct EngineScore {
    pub engine: u32,
    pub score: Score,
}

#[derive(Debug, Clone, Default, Serialize, PartialEq)]
pub struct HostScore {
    pub agent: String,
    pub score: Score,
}

/// The scores of a replay.
#[derive(Debug, Clone, Default, Serialize, PartialEq)]
pub struct ScoreReport {
    pub decode_tokens_per_sec: f64,
    pub decode_sessions: Option<u32>,
    pub decode_source: Option<String>,
    pub recompute_tokens_per_sec: f64,
    pub recompute_source: Option<String>,
    pub kv_bytes_per_token: u64,
    pub output_from: Option<String>,
    pub output_match: Option<OutputMatch>,
    /// Clients of the recording: the sessions running at once
    pub trace_clients: u64,
    /// Requests of the measured stretch (summed over the engines), those without output tokens, and those with a
    /// load that did not end
    pub measured_requests: u64,
    pub unmatched: u64,
    pub unmatched_share: f64,
    pub unfinished: u64,
    pub unfinished_share: f64,
    /// Requests of the file without any operation, which cannot be placed in time
    pub without_operations: u64,
    pub warnings: Vec<String>,
    pub unreliable: bool,
    pub pass_mark: f64,
    /// None when the scores are unreliable (`no_verdict` says why)
    pub passes: Option<bool>,
    pub no_verdict: Option<String>,
    /// The estimated time to the first token holds only while the replay keeps the recording's schedule; if not, why
    pub ttft_holds: bool,
    pub ttft_not_valid: Option<String>,
    /// Measured operations, and those that started more than `ENGINE_LATE_START_NS` after they could
    pub measured_ops: u64,
    pub late_starts: u64,
    pub overall: Score,
    pub engines: Vec<EngineScore>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub hosts: Vec<HostScore>,
}

/// What `n` of `total` requests being `what` means: a warning, and whether the scores are unreliable.
pub fn share_verdict(what: &str, n: u64, total: u64) -> (Option<String>, bool) {
    if total == 0 {
        return (None, false);
    }
    let share = n as f64 / total as f64;
    let text = || {
        format!(
            "{n} of {total} measured requests ({:.1} %) {what}",
            share * SCORE_PERCENT
        )
    };
    if share > SCORE_UNRELIABLE_SHARE {
        (Some(text()), true)
    } else if share > SCORE_WARNING_SHARE {
        (Some(text()), false)
    } else {
        (None, false)
    }
}

/// The length of the union of intervals.
fn union_length(mut intervals: Vec<(i64, i64)>) -> i64 {
    intervals.sort_unstable();
    let (mut total, mut end) = (0, i64::MIN);
    for (a, b) in intervals {
        if b > end {
            total += b - a.max(end);
            end = b;
        }
    }
    total
}

/// Sums over requests, before they become a score.
#[derive(Debug, Clone, Default)]
struct Sums {
    measured: u64,
    unmatched: u64,
    unfinished: u64,
    requests: u64,
    output_tokens: u64,
    /// Prompt tokens to recompute: as replayed, without a cache, and with perfect storage
    recompute_tokens: f64,
    no_cache_tokens: f64,
    perfect_tokens: f64,
    load_ns: i64,
    loaded_tokens: f64,
    loadable_tokens: f64,
    hits: u64,
    ttft_estimated: Vec<i64>,
    ttft_recorded: Vec<i64>,
}

impl Sums {
    fn add(&mut self, o: Sums) {
        self.measured += o.measured;
        self.unmatched += o.unmatched;
        self.unfinished += o.unfinished;
        self.requests += o.requests;
        self.output_tokens += o.output_tokens;
        self.recompute_tokens += o.recompute_tokens;
        self.no_cache_tokens += o.no_cache_tokens;
        self.perfect_tokens += o.perfect_tokens;
        self.load_ns += o.load_ns;
        self.loaded_tokens += o.loaded_tokens;
        self.loadable_tokens += o.loadable_tokens;
        self.hits += o.hits;
        self.ttft_estimated.extend(o.ttft_estimated);
        self.ttft_recorded.extend(o.ttft_recorded);
    }

    fn score(self, s: &ScoreSettings, gpus: u32) -> Score {
        let ns = |tokens: f64, per_sec: f64| tokens / per_sec * SCORE_NS_PER_SEC;
        let out = self.output_tokens as f64;
        let decode = ns(out, s.decode_tokens_per_sec);
        let recompute = ns(self.recompute_tokens, s.recompute_tokens_per_sec);
        let gpu = decode + recompute + self.load_ns as f64;
        let rate = |time: f64| (time > 0.0).then(|| out / time * SCORE_NS_PER_SEC);
        let tps = rate(gpu);
        let none = rate(decode + ns(self.no_cache_tokens, s.recompute_tokens_per_sec));
        let perfect = rate(decode + ns(self.perfect_tokens, s.recompute_tokens_per_sec));
        let possible = ns(self.loadable_tokens, s.recompute_tokens_per_sec);
        Score {
            requests: self.requests,
            output_tokens: self.output_tokens,
            gpu_time_ns: gpu.round() as i64,
            decode_ns: decode.round() as i64,
            recompute_ns: recompute.round() as i64,
            load_ns: self.load_ns,
            tokens_per_sec: tps,
            tokens_per_sec_per_gpu: tps.map(|t| t / f64::from(gpus.max(1))),
            no_cache_tokens_per_sec: none,
            perfect_tokens_per_sec: perfect,
            between: match (tps, none, perfect) {
                (Some(t), Some(n), Some(p)) if p > n => Some((t - n) / (p - n)),
                _ => None,
            },
            gpu_time_saved: (possible > 0.0).then(|| {
                (ns(self.loaded_tokens, s.recompute_tokens_per_sec) - self.load_ns as f64)
                    / possible
            }),
            recorded_storage_hit_tokens: self.hits,
            loaded_tokens: self.loaded_tokens.round() as u64,
            ttft_estimated: Dist::of(self.ttft_estimated),
            ttft_recorded: Dist::of(self.ttft_recorded),
        }
    }
}

/// Which operations are measured: the report's rule (`super::report::engine_report`).
pub(crate) struct OpWindow {
    pub stretch: Option<(i64, i64)>,
    pub from: i64,
    pub to: i64,
}

impl OpWindow {
    fn counts(&self, o: &OpRecord) -> bool {
        match self.stretch {
            Some((from, to)) => o.recorded_ns >= from && o.recorded_ns < to,
            None => o.start_ns >= self.from && o.start_ns < self.to,
        }
    }
}

/// The sums of one engine's measured requests.
fn sums_of(
    run: &EngineRun,
    s: &ScoreSettings,
    measured: &HashSet<(u32, u32)>,
    window: &OpWindow,
) -> Sums {
    let bytes_per_token = s.kv_bytes_per_token as f64;
    let stop = run.stopped_at_ns.unwrap_or(run.end_ns);
    let loads: HashMap<u32, &LoadRecord> = run.loads.iter().map(|l| (l.number, l)).collect();
    let firsts: HashSet<u64> = s.requests.rows.iter().filter_map(|r| r.first_op).collect();
    let ops: HashMap<u64, &OpRecord> = run
        .ops
        .iter()
        .filter(|o| firsts.contains(&o.idx))
        .map(|o| (o.idx, o))
        .collect();
    let mut sums = Sums::default();
    let mut intervals = Vec::new();
    for r in &s.requests.rows {
        let Some(first) = r.first_op else {
            continue;
        };
        let counts = match r.loads.iter().min() {
            Some(&k) => measured.contains(&(run.engine, k)),
            None => ops.get(&first).is_some_and(|o| window.counts(o)),
        };
        if !counts {
            continue;
        }
        sums.measured += 1;
        let Some(output) = r.output_tokens else {
            sums.unmatched += 1;
            continue;
        };
        // Its loads: read (the engine waits; the tokens they provide), recomputed on another node, or not ended (the
        // engine waits up to the stop, and the tokens are recomputed)
        let (mut loaded, mut loadable, mut extra) = (0.0, 0.0, 0i64);
        let mut unfinished = false;
        for k in &r.loads {
            let Some(l) = loads.get(k) else {
                unfinished = true;
                continue;
            };
            let recorded = l.recorded_end_ns - l.recorded_start_ns;
            let tokens = l.bytes as f64 / bytes_per_token;
            loadable += tokens;
            if l.recompute_ns > 0 {
                extra += l.recompute_ns - recorded;
                continue;
            }
            let end = match l.end_ns {
                Some(end) => {
                    loaded += tokens;
                    end
                }
                None => {
                    unfinished = true;
                    stop.max(l.start_ns)
                }
            };
            intervals.push((l.start_ns, end));
            extra += end - l.start_ns - recorded;
        }
        let prompt = r.prompt_tokens.saturating_sub(r.engine_hit_tokens) as f64;
        let (loaded, loadable) = (loaded.min(prompt), loadable.min(prompt));
        sums.unfinished += u64::from(unfinished);
        sums.requests += 1;
        sums.output_tokens += output;
        sums.recompute_tokens += prompt - loaded;
        sums.no_cache_tokens += prompt;
        sums.perfect_tokens += prompt - loadable;
        sums.loaded_tokens += loaded;
        sums.loadable_tokens += loadable;
        sums.hits += r.storage_hit_tokens;
        if let Some(t) = r.ttft_ns {
            sums.ttft_recorded.push(t);
            sums.ttft_estimated.push((t + extra).max(0));
        }
    }
    sums.load_ns = union_length(intervals);
    sums
}

fn sums_of_all(
    runs: &[EngineRun],
    s: &ScoreSettings,
    measured: &HashSet<(u32, u32)>,
    window: &OpWindow,
) -> Sums {
    let mut all = Sums::default();
    for r in runs {
        all.add(sums_of(r, s, measured, window));
    }
    all
}

/// The score of `runs` (the engines of a host, say) taken together.
pub(crate) fn score_of(
    runs: &[EngineRun],
    s: &ScoreSettings,
    settings: &ReportSettings,
    measured: &HashSet<(u32, u32)>,
    window: &OpWindow,
) -> Score {
    sums_of_all(runs, s, measured, window).score(s, settings.gpus_per_engine)
}

/// How the replay kept the recording's schedule, from the rest of the report.
pub(crate) struct Schedule {
    /// Why the replay could not keep up, or ended in error, if it did
    pub broken: Option<String>,
    /// Why the client and not the storage was the limit, if it was
    pub client_limited: Option<String>,
}

/// The scores of a replay: of each engine and of all. `homes` are the engines (no guests).
pub(crate) fn score_report(
    s: &ScoreSettings,
    homes: &[EngineRun],
    settings: &ReportSettings,
    measured: &HashSet<(u32, u32)>,
    window: &OpWindow,
    schedule: Schedule,
) -> ScoreReport {
    let mut engines: Vec<EngineScore> = homes
        .iter()
        .map(|r| EngineScore {
            engine: r.engine,
            score: score_of(std::slice::from_ref(r), s, settings, measured, window),
        })
        .collect();
    engines.sort_by_key(|e| e.engine);
    let all = sums_of_all(homes, s, measured, window);
    let (measured_requests, unmatched, unfinished) = (all.measured, all.unmatched, all.unfinished);
    let overall = all.score(s, settings.gpus_per_engine);
    let (w1, u1) = share_verdict(
        "have no output tokens and are left out",
        unmatched,
        measured_requests,
    );
    let (w2, u2) = share_verdict(
        "had a load that did not end (counted as recomputed)",
        unfinished,
        measured_requests,
    );
    let unreliable = u1 || u2;
    let warnings: Vec<String> = [w1, w2].into_iter().flatten().collect();
    // Did the replay keep the schedule? Late starts, not slow loads, say it did not: an operation that started later
    // than it could (due, its object free, a slot free). Waiting for a slot is the engine behaving as recorded.
    let ops: Vec<&OpRecord> = homes
        .iter()
        .flat_map(|r| &r.ops)
        .filter(|o| window.counts(o))
        .collect();
    let late = ops
        .iter()
        .filter(|o| o.start_ns - o.could_start_ns > ENGINE_LATE_START_NS)
        .count() as u64;
    let late_share = if ops.is_empty() {
        0.0
    } else {
        late as f64 / ops.len() as f64
    };
    let ttft_not_valid = schedule
        .broken
        .or(schedule
            .client_limited
            .map(|c| format!("the client was the limit ({c})")))
        .or((late_share > SCORE_LATE_SHARE).then(|| {
            format!(
                "{late} of {} measured operations ({:.1} %) started more than {:.0} ms later than they could (at most {:.0} %)",
                ops.len(),
                late_share * SCORE_PERCENT,
                ENGINE_LATE_START_NS as f64 / SCORE_NS_PER_MS,
                SCORE_LATE_SHARE * SCORE_PERCENT
            )
        }));
    let share = |n: u64| {
        if measured_requests == 0 {
            0.0
        } else {
            n as f64 / measured_requests as f64
        }
    };
    ScoreReport {
        decode_tokens_per_sec: s.decode_tokens_per_sec,
        decode_sessions: s.decode_sessions,
        decode_source: s.decode_source.clone(),
        recompute_tokens_per_sec: s.recompute_tokens_per_sec,
        recompute_source: s.recompute_source.clone(),
        kv_bytes_per_token: s.kv_bytes_per_token,
        output_from: s.output_from.clone(),
        output_match: s.output_match.clone(),
        trace_clients: s.requests.clients() as u64,
        measured_requests,
        unmatched,
        unmatched_share: share(unmatched),
        unfinished,
        unfinished_share: share(unfinished),
        without_operations: s.requests.without_operations(),
        no_verdict: unreliable.then(|| {
            format!(
                "no verdict: the scores are unreliable ({})",
                warnings.join("; ")
            )
        }),
        warnings,
        unreliable,
        pass_mark: SCORE_PASS_MARK,
        passes: if unreliable {
            None
        } else {
            overall.gpu_time_saved.map(|g| g >= SCORE_PASS_MARK)
        },
        ttft_holds: ttft_not_valid.is_none(),
        ttft_not_valid,
        measured_ops: ops.len() as u64,
        late_starts: late,
        overall,
        engines,
        hosts: Vec::new(),
    }
}

/// Check the settings of the scores.
pub fn check_speeds(
    decode: f64,
    recompute: Option<f64>,
    kv_bytes_per_token: Option<u64>,
) -> Result<(f64, u64)> {
    if !(decode.is_finite() && decode > 0.0) {
        bail!("the decode speed must be more than 0 tokens per second");
    }
    let (Some(recompute), Some(bytes)) = (recompute, kv_bytes_per_token) else {
        bail!("the scores need the recompute speed (tokens per second) and the bytes per token as well");
    };
    if !(recompute.is_finite() && recompute > 0.0) || bytes == 0 {
        bail!("the recompute speed and the bytes per token must be more than 0");
    }
    Ok((recompute, bytes))
}

/// The text of the scores.
pub fn render(out: &mut String, sc: &ScoreReport, gpus: u32) {
    use std::fmt::Write as _;
    let src = |s: &Option<String>| s.as_deref().map_or(String::new(), |s| format!(" ({s})"));
    let pct = |v: f64| format!("{:.1} %", v * SCORE_PERCENT);
    let _ = writeln!(
        out,
        "Scores: decode {} tokens/s at {} sessions{}; recompute {} tokens/s{}; {} bytes per token",
        sc.decode_tokens_per_sec,
        sc.decode_sessions
            .map_or("an unknown number of".to_string(), |n| n.to_string()),
        src(&sc.decode_source),
        sc.recompute_tokens_per_sec,
        src(&sc.recompute_source),
        sc.kv_bytes_per_token
    );
    let _ = writeln!(
        out,
        "  the recording has {} clients (sessions at once); the decode speed holds for the sessions it was measured at: another number of sessions needs its own decode speed",
        sc.trace_clients
    );
    if let (Some(f), Some(m)) = (&sc.output_from, &sc.output_match) {
        let _ = writeln!(
            out,
            "  output tokens from {f}, matched by round and prompt tokens: {} matched, {} with other prompt tokens, {} missing there, {} extra there",
            m.matched, m.prompt_differs, m.missing, m.extra
        );
    }
    let _ = writeln!(
        out,
        "  measured requests {}: {} ({}) without output tokens, left out; {} ({}) with a load that did not end, counted as recomputed; {} requests of the file have no operation and are not placed",
        sc.measured_requests,
        sc.unmatched,
        pct(sc.unmatched_share),
        sc.unfinished,
        pct(sc.unfinished_share),
        sc.without_operations
    );
    for w in &sc.warnings {
        let what = if sc.unreliable {
            "UNRELIABLE SCORES"
        } else {
            "WARNING"
        };
        let _ = writeln!(out, "  {what}: {w}");
    }
    let line = |out: &mut String, title: &str, s: &Score| {
        let f = |v: Option<f64>| v.map_or("-".to_string(), |v| format!("{v:.1}"));
        let p = |v: Option<f64>| v.map_or("-".to_string(), pct);
        let _ = writeln!(
            out,
            "  {title}: {} requests, {} output tokens; output tokens per second {} ({} per GPU of {gpus}); no storage cache {}, perfect storage {}: {} of the way; GPU time saved {}",
            s.requests,
            s.output_tokens,
            f(s.tokens_per_sec),
            f(s.tokens_per_sec_per_gpu),
            f(s.no_cache_tokens_per_sec),
            f(s.perfect_tokens_per_sec),
            p(s.between),
            p(s.gpu_time_saved)
        );
    };
    line(out, "all engines", &sc.overall);
    let o = &sc.overall;
    let secs = |ns: i64| ns as f64 / SCORE_NS_PER_SEC;
    let _ = writeln!(
        out,
        "  GPU time {:.1} s: decode {:.1} s, recompute {:.1} s, loads under way {:.1} s; tokens loaded {} (the cache provided {} in the recording)",
        secs(o.gpu_time_ns),
        secs(o.decode_ns),
        secs(o.recompute_ns),
        secs(o.load_ns),
        o.loaded_tokens,
        o.recorded_storage_hit_tokens
    );
    let _ = writeln!(
        out,
        "  GPU time saved {}: provisional pass mark {:.0} %{}",
        o.gpu_time_saved.map_or("-".to_string(), pct),
        sc.pass_mark * SCORE_PERCENT,
        match (sc.passes, &sc.no_verdict) {
            (Some(true), _) => ": passes".to_string(),
            (Some(false), _) => ": BELOW THE PASS MARK".to_string(),
            (None, Some(why)) => format!(": {why}"),
            (None, None) => String::new(),
        }
    );
    let ms = |v: Option<i64>| {
        v.map_or("-".to_string(), |v| {
            format!("{:.1} ms", v as f64 / SCORE_NS_PER_MS)
        })
    };
    let _ = writeln!(
        out,
        "  estimated time to the first token (recorded, plus the extra load or recompute time): p50 {}, p99 {}, max {} (recorded p50 {}, p99 {}){}",
        ms(o.ttft_estimated.p50_ns),
        ms(o.ttft_estimated.p99_ns),
        ms(o.ttft_estimated.max_ns),
        ms(o.ttft_recorded.p50_ns),
        ms(o.ttft_recorded.p99_ns),
        sc.ttft_not_valid
            .as_ref()
            .map_or(String::new(), |why| format!(": NOT VALID, {why}"))
    );
    let _ = writeln!(
        out,
        "    it holds only while the replay keeps the recording's schedule ({} of {} measured operations started late), shows no queueing or batching that slower loads would change, and is no measurement of a live server",
        sc.late_starts, sc.measured_ops
    );
    for h in &sc.hosts {
        line(out, &format!("host {}", h.agent), &h.score);
    }
    if sc.engines.len() > 1 {
        for e in &sc.engines {
            line(out, &format!("engine {:04}", e.engine), &e.score);
        }
    }
}
