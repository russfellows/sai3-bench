//! Scores of an engine replay: the GPU time saved, output tokens per second against two baselines, and an estimated
//! time to the first token. They come from measured speeds, not from a GPU:
//!
//! - An engine (one model instance, on one or more GPUs) spends GPU time on three things, each of which holds up every
//!   session on it: decoding the output tokens, recomputing the prompt tokens that nothing provided, and waiting for its
//!   loads. GPU time = output tokens / decode speed + tokens recomputed / recompute speed + load time.
//! - The requests come from a requests file next to the trace (one row per request of the recording: its loads, prompt
//!   tokens, tokens the engine and the cache had, output tokens and time to the first token). The output tokens are a
//!   fixed count from the recording, so that setups compare on the same work.
//! - **GPU time saved** = (recompute time the loads avoided − load time) / (recompute time a perfect storage would
//!   avoid): 0 is no better than recomputing everything, 1 is instant storage, below 0 is worse than no cache.
//! - **Output tokens per second** = output tokens / GPU time, with the same for no storage cache (every prompt token
//!   recomputed) and for perfect storage (every loaded token free), and where the result lies between them.
//! - **Estimated time to the first token** = the recorded one + the extra load time (or the recompute that replaced a
//!   load). It holds only while storage keeps up.

use super::report::{Dist, ReportSettings};
use super::{EngineRun, LoadRecord, OpRecord};
use anyhow::{bail, Context, Result};
use serde::Serialize;
use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::Arc;

/// Provisional pass mark of the GPU time saved
pub const PASS_MARK: f64 = 0.90;
/// Above this share of requests left out, the report warns; above the second, its scores are unreliable.
pub const UNMATCHED_WARNING_SHARE: f64 = 0.01;
pub const UNMATCHED_UNRELIABLE_SHARE: f64 = 0.05;
const NS_PER_SEC: f64 = 1e9;
/// A value the requests file does not have
const NOT_KNOWN: &str = "-";
/// The columns used, found by name; others are ignored.
const COLUMNS: [&str; 10] = [
    "request",
    "client_id",
    "first_op",
    "loads",
    "prompt_tokens",
    "engine_hit_tokens",
    "storage_hit_tokens",
    "output_tokens",
    "ttft_ns",
    "round",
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
    /// The same round in another recording of the same sessions (worker and round number)
    pub round: Option<String>,
}

/// The requests of a trace.
#[derive(Debug, Clone, Default)]
pub struct Requests {
    pub rows: Vec<Request>,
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
        let at: Vec<usize> = COLUMNS
            .iter()
            .map(|c| {
                head.iter()
                    .position(|h| h == c)
                    .with_context(|| format!("it has no column {c}"))
            })
            .collect::<Result<_>>()?;
        let mut rows = Vec::new();
        for (n, line) in lines.enumerate().filter(|(_, l)| !l.is_empty()) {
            let fields: Vec<&str> = line.split('\t').collect();
            let row = || -> Result<Request> {
                let f = |i: usize| {
                    fields
                        .get(at[i])
                        .copied()
                        .with_context(|| format!("it has no {}", COLUMNS[i]))
                };
                let loads = match f(3)? {
                    NOT_KNOWN => Vec::new(),
                    list => list
                        .split(',')
                        .map(|l| number(l, "a load"))
                        .collect::<Result<_>>()?,
                };
                Ok(Request {
                    number: number(f(0)?, "the request")?,
                    client: f(1)?.to_string(),
                    first_op: known(f(2)?, "the first operation")?,
                    loads,
                    prompt_tokens: number(f(4)?, "the prompt tokens")?,
                    engine_hit_tokens: number(f(5)?, "the engine's tokens")?,
                    storage_hit_tokens: number(f(6)?, "the cache's tokens")?,
                    output_tokens: known(f(7)?, "the output tokens")?,
                    ttft_ns: known(f(8)?, "the time to the first token")?,
                    round: Some(f(9)?).filter(|r| *r != NOT_KNOWN).map(str::to_string),
                })
            };
            rows.push(row().with_context(|| format!("row {}", n + 2))?);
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

    /// The same requests with the output tokens of `other`, a recording of the same sessions, matched by round. A
    /// request whose round `other` does not have has none.
    pub fn with_output_from(&self, other: &Requests) -> Requests {
        let by_round: HashMap<&str, u64> = other
            .rows
            .iter()
            .filter_map(|r| Some((r.round.as_deref()?, r.output_tokens?)))
            .collect();
        Requests {
            rows: self
                .rows
                .iter()
                .map(|r| Request {
                    output_tokens: r.round.as_deref().and_then(|k| by_round.get(k).copied()),
                    ..r.clone()
                })
                .collect(),
        }
    }

    /// Requests that cannot be scored: no first operation, or no output tokens
    fn unmatched(&self) -> u64 {
        self.rows
            .iter()
            .filter(|r| r.first_op.is_none() || r.output_tokens.is_none())
            .count() as u64
    }
}

/// The settings of the scores.
#[derive(Debug, Clone)]
pub struct ScoreSettings {
    pub requests: Arc<Requests>,
    /// The requests file whose output tokens were used, if not the trace's own
    pub output_from: Option<String>,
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
    pub load_ns: i64,
    pub tokens_per_sec: Option<f64>,
    /// The same divided by the GPUs of an engine
    pub tokens_per_sec_per_gpu: Option<f64>,
    pub no_cache_tokens_per_sec: Option<f64>,
    pub perfect_tokens_per_sec: Option<f64>,
    /// Where `tokens_per_sec` lies from no cache (0) to perfect storage (1)
    pub between: Option<f64>,
    pub gpu_time_saved: Option<f64>,
    /// Tokens the cache provided in the recording, and tokens the replay's loads read
    pub recorded_storage_hit_tokens: u64,
    pub loaded_tokens: u64,
    /// Measured requests left out because a load of theirs did not end
    pub incomplete: u64,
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
    /// Clients of the recording: the sessions running at once
    pub trace_clients: u64,
    /// Requests of the requests file, and those that cannot be scored
    pub requests_total: u64,
    pub unmatched: u64,
    pub unmatched_share: f64,
    pub warning: Option<String>,
    pub unreliable: bool,
    pub pass_mark: f64,
    pub passes: Option<bool>,
    /// The estimated time to the first token holds only while storage keeps up
    pub ttft_holds: bool,
    pub overall: Score,
    pub engines: Vec<EngineScore>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub hosts: Vec<HostScore>,
}

/// What `unmatched` of `total` requests left out means: a warning, and whether the scores are unreliable.
pub fn unmatched_verdict(unmatched: u64, total: u64) -> (Option<String>, bool) {
    if total == 0 {
        return (None, false);
    }
    let share = unmatched as f64 / total as f64;
    let what = || {
        format!(
            "{unmatched} of {total} requests ({:.1} %) have no finished round or no output tokens and are left out",
            share * 100.0
        )
    };
    if share > UNMATCHED_UNRELIABLE_SHARE {
        (Some(what()), true)
    } else if share > UNMATCHED_WARNING_SHARE {
        (Some(what()), false)
    } else {
        (None, false)
    }
}

/// Sums over requests, before they become a score.
#[derive(Debug, Clone, Default)]
struct Sums {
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
    incomplete: u64,
    ttft_estimated: Vec<i64>,
    ttft_recorded: Vec<i64>,
}

impl Sums {
    fn add(&mut self, o: Sums) {
        self.requests += o.requests;
        self.output_tokens += o.output_tokens;
        self.recompute_tokens += o.recompute_tokens;
        self.no_cache_tokens += o.no_cache_tokens;
        self.perfect_tokens += o.perfect_tokens;
        self.load_ns += o.load_ns;
        self.loaded_tokens += o.loaded_tokens;
        self.loadable_tokens += o.loadable_tokens;
        self.hits += o.hits;
        self.incomplete += o.incomplete;
        self.ttft_estimated.extend(o.ttft_estimated);
        self.ttft_recorded.extend(o.ttft_recorded);
    }

    fn score(self, s: &ScoreSettings, gpus: u32) -> Score {
        let ns = |tokens: f64, per_sec: f64| tokens / per_sec * NS_PER_SEC;
        let out = self.output_tokens as f64;
        let decode = ns(out, s.decode_tokens_per_sec);
        let recompute = ns(self.recompute_tokens, s.recompute_tokens_per_sec);
        let gpu = decode + recompute + self.load_ns as f64;
        let rate = |time: f64| (time > 0.0).then(|| out / time * NS_PER_SEC);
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
            incomplete: self.incomplete,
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
    let loads: HashMap<u32, &LoadRecord> = run.loads.iter().map(|l| (l.number, l)).collect();
    let firsts: HashSet<u64> = s.requests.rows.iter().filter_map(|r| r.first_op).collect();
    let ops: HashMap<u64, &OpRecord> = run
        .ops
        .iter()
        .filter(|o| firsts.contains(&o.idx))
        .map(|o| (o.idx, o))
        .collect();
    let mut sums = Sums::default();
    for r in &s.requests.rows {
        let (Some(first), Some(output)) = (r.first_op, r.output_tokens) else {
            continue;
        };
        let counts = match r.loads.iter().min() {
            Some(&k) => measured.contains(&(run.engine, k)),
            None => ops.get(&first).is_some_and(|o| window.counts(o)),
        };
        if !counts {
            continue;
        }
        // Its loads: read (load time, and the tokens they provide) or recomputed on another node
        let (mut load_ns, mut loaded, mut loadable, mut extra) = (0i64, 0.0, 0.0, 0i64);
        let mut complete = true;
        for k in &r.loads {
            let Some((l, end)) = loads.get(k).and_then(|l| Some((*l, l.end_ns?))) else {
                complete = false;
                break;
            };
            let recorded = l.recorded_end_ns - l.recorded_start_ns;
            let tokens = l.bytes as f64 / bytes_per_token;
            loadable += tokens;
            if l.recompute_ns > 0 {
                extra += l.recompute_ns - recorded;
            } else {
                load_ns += end - l.start_ns;
                loaded += tokens;
                extra += end - l.start_ns - recorded;
            }
        }
        if !complete {
            sums.incomplete += 1;
            continue;
        }
        let prompt = r.prompt_tokens.saturating_sub(r.engine_hit_tokens) as f64;
        sums.requests += 1;
        sums.output_tokens += output;
        sums.recompute_tokens += (prompt - loaded).max(0.0);
        sums.no_cache_tokens += prompt;
        sums.perfect_tokens += (prompt - loadable).max(0.0);
        sums.load_ns += load_ns;
        sums.loaded_tokens += loaded;
        sums.loadable_tokens += loadable;
        sums.hits += r.storage_hit_tokens;
        if let Some(t) = r.ttft_ns {
            sums.ttft_recorded.push(t);
            sums.ttft_estimated.push(t + extra);
        }
    }
    sums
}

/// The score of `runs` (the engines of a host, say) taken together.
pub(crate) fn score_of(
    runs: &[EngineRun],
    s: &ScoreSettings,
    settings: &ReportSettings,
    measured: &HashSet<(u32, u32)>,
    window: &OpWindow,
) -> Score {
    let mut all = Sums::default();
    for r in runs {
        all.add(sums_of(r, s, measured, window));
    }
    all.score(s, settings.gpus_per_engine)
}

/// The scores of a replay: of each engine and of all. `homes` are the engines (no guests); `keeps_up` whether the
/// replay kept up with the recording.
pub(crate) fn score_report(
    s: &ScoreSettings,
    homes: &[EngineRun],
    settings: &ReportSettings,
    measured: &HashSet<(u32, u32)>,
    window: &OpWindow,
    keeps_up: bool,
) -> ScoreReport {
    let mut engines: Vec<EngineScore> = homes
        .iter()
        .map(|r| EngineScore {
            engine: r.engine,
            score: score_of(std::slice::from_ref(r), s, settings, measured, window),
        })
        .collect();
    engines.sort_by_key(|e| e.engine);
    let overall = score_of(homes, s, settings, measured, window);
    let total = s.requests.rows.len() as u64;
    let unmatched = s.requests.unmatched();
    let (warning, unreliable) = unmatched_verdict(unmatched, total);
    ScoreReport {
        decode_tokens_per_sec: s.decode_tokens_per_sec,
        decode_sessions: s.decode_sessions,
        decode_source: s.decode_source.clone(),
        recompute_tokens_per_sec: s.recompute_tokens_per_sec,
        recompute_source: s.recompute_source.clone(),
        kv_bytes_per_token: s.kv_bytes_per_token,
        output_from: s.output_from.clone(),
        trace_clients: s.requests.clients() as u64,
        requests_total: total,
        unmatched,
        unmatched_share: if total == 0 {
            0.0
        } else {
            unmatched as f64 / total as f64
        },
        warning,
        unreliable,
        pass_mark: PASS_MARK,
        passes: overall.gpu_time_saved.map(|g| g >= PASS_MARK),
        ttft_holds: keeps_up,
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
    if let Some(f) = &sc.output_from {
        let _ = writeln!(out, "  output tokens from {f}, matched by round");
    }
    if let Some(w) = &sc.warning {
        let what = if sc.unreliable {
            "UNRELIABLE SCORES"
        } else {
            "WARNING"
        };
        let _ = writeln!(out, "  {what}: {w}");
    }
    let line = |out: &mut String, title: &str, s: &Score| {
        let f = |v: Option<f64>| v.map_or("-".to_string(), |v| format!("{v:.1}"));
        let pct = |v: Option<f64>| v.map_or("-".to_string(), |v| format!("{:.1} %", v * 100.0));
        let _ = writeln!(
            out,
            "  {title}: {} requests, {} output tokens; output tokens per second {} ({} per GPU of {gpus}); no storage cache {}, perfect storage {}: {} of the way; GPU time saved {}",
            s.requests,
            s.output_tokens,
            f(s.tokens_per_sec),
            f(s.tokens_per_sec_per_gpu),
            f(s.no_cache_tokens_per_sec),
            f(s.perfect_tokens_per_sec),
            pct(s.between),
            pct(s.gpu_time_saved)
        );
    };
    line(out, "all engines", &sc.overall);
    let o = &sc.overall;
    let secs = |ns: i64| ns as f64 / NS_PER_SEC;
    let _ = writeln!(
        out,
        "  GPU time {:.1} s: decode {:.1} s, recompute {:.1} s, loads {:.1} s; tokens loaded {} (the cache provided {} in the recording){}",
        secs(o.gpu_time_ns),
        secs(o.decode_ns),
        secs(o.recompute_ns),
        secs(o.load_ns),
        o.loaded_tokens,
        o.recorded_storage_hit_tokens,
        if o.incomplete > 0 {
            format!("; {} requests left out because a load did not end", o.incomplete)
        } else {
            String::new()
        }
    );
    let _ = writeln!(
        out,
        "  GPU time saved {}: provisional pass mark {:.0} %{}",
        o.gpu_time_saved
            .map_or("-".to_string(), |g| format!("{:.1} %", g * 100.0)),
        sc.pass_mark * 100.0,
        match sc.passes {
            Some(true) => ": passes",
            Some(false) => ": BELOW THE PASS MARK",
            None => "",
        }
    );
    let ms = |v: Option<i64>| v.map_or("-".to_string(), |v| format!("{:.1} ms", v as f64 / 1e6));
    let _ = writeln!(
        out,
        "  estimated time to the first token (recorded, plus the extra load or recompute time): p50 {}, p99 {}, max {} (recorded p50 {}, p99 {}){}",
        ms(o.ttft_estimated.p50_ns),
        ms(o.ttft_estimated.p99_ns),
        ms(o.ttft_estimated.max_ns),
        ms(o.ttft_recorded.p50_ns),
        ms(o.ttft_recorded.p99_ns),
        if sc.ttft_holds { "" } else { ": NOT VALID, storage did not keep up" }
    );
    let _ = writeln!(
        out,
        "    it holds only while storage keeps up, shows no queueing or batching that slower loads would change, and is no measurement of a live server"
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
