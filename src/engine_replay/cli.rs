//! The command line side of engine replay: options, the run, and the printed report.

use super::buffers::{free_memory, limit_generator_threads};
use super::core::{CoreConfig, EnginePlan, Timing};
use super::direct::DirectCheck;
use super::multi::HostLink;
use super::real_driver::{run_real, verify_start_state, EngineSetup, RealParams};
use super::report::{
    build_report, render_text, write_json, write_log, Ending, ReplayLog, ReportSettings,
};
use super::start::StartRange;
use super::store::S3dlioStore;
use super::trace::Trace;
use super::trace::{load_trace, OpKind, TraceOptions};
use super::virtual_driver::{finish_stretch, run_virtual, stretch_ends, SimMode, StretchEnds};
use super::{check_complete, ClientLimited, EngineRun, Stretch};
use crate::constants::*;
use anyhow::{anyhow, bail, Context, Result};
use clap::{Args, ValueEnum};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tokio::signal::unix::{signal, SignalKind};

/// How loads and operations are timed.
#[derive(Debug, Clone, Copy, ValueEnum, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TimingArg {
    /// Each load starts when the one before has ended, plus the recorded gap (default)
    Paced,
    /// Every operation at its recorded time (for checking)
    Recorded,
}

/// Options of engine replay (`replay --engines N`). See "Engine replay" in docs/USAGE.md.
#[derive(Args, Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct EngineReplayArgs {
    /// Engine replay: number of engines. Each reads the same trace in its own folder
    /// `<target>/engine-0001/...` from its own starting point. Without this (and without
    /// --simulate) the old replay runs.
    #[arg(long, value_name = "N")]
    pub engines: Option<u32>,

    /// Engine replay: reads in flight at once per engine, shared by all its loads
    /// [default: 4]
    #[arg(long, value_name = "R")]
    pub reads_per_engine: Option<usize>,

    /// Engine replay: writes in flight at once per engine
    /// [default: 4]
    #[arg(long, value_name = "W")]
    pub writes_per_engine: Option<usize>,

    /// Engine replay: writes per engine whose data is ready before they are due. It should cover a burst of writes; each takes
    /// the memory of the largest object written [default: 64]
    #[arg(long, value_name = "N")]
    pub writes_ahead: Option<usize>,

    /// Engine replay timing: paced (loads follow each other as in the recording) or recorded
    /// (every operation at its recorded time) [default: paced]
    #[arg(long, value_enum)]
    pub engine_timing: Option<TimingArg>,

    /// Engine replay: first starting point, a whole number of minutes into the trace (e.g. 40m)
    #[arg(long, value_parser = humantime::parse_duration, value_name = "DURATION")]
    #[serde(with = "crate::config::humantime_serde_opt")]
    pub start_from: Option<Duration>,

    /// Engine replay: last starting point (whole minutes); engines spread over [from, to]
    #[arg(long, value_parser = humantime::parse_duration, value_name = "DURATION")]
    #[serde(with = "crate::config::humantime_serde_opt")]
    pub start_to: Option<Duration>,

    /// Engine replay: warm-up; the report starts after it
    #[arg(long, value_parser = humantime::parse_duration, value_name = "DURATION")]
    #[serde(with = "crate::config::humantime_serde_opt")]
    pub warmup: Option<Duration>,

    /// Engine replay: measured time after the warm-up; what is due before warmup + duration still
    /// runs to its end, nothing after that
    #[arg(long, value_parser = humantime::parse_duration, value_name = "DURATION")]
    #[serde(with = "crate::config::humantime_serde_opt")]
    pub duration: Option<Duration>,

    /// Engine replay: measure this much of the recording (e.g. 30m) instead of a fixed time. --warmup is recorded time too.
    /// Each engine replays the same recorded stretch, however long it takes, and goes on until all have finished theirs
    #[arg(long, value_parser = humantime::parse_duration, value_name = "DURATION")]
    #[serde(with = "crate::config::humantime_serde_opt")]
    pub recorded_duration: Option<Duration>,

    /// With --recorded-duration: give up when an engine takes more than F times the recorded time (warm-up included);
    /// the exit status is then 3 [default: 3]
    #[arg(long, value_name = "F")]
    pub max_slowdown: Option<f64>,

    /// Engine replay: write the report as JSON to this file
    #[arg(long, value_name = "FILE")]
    pub report: Option<PathBuf>,

    /// Engine replay: write one TSV row per operation to this file (zstd if it ends in .zst)
    #[arg(long, value_name = "FILE")]
    pub replay_log: Option<PathBuf>,

    /// Engine replay without storage, on a virtual clock: recorded, recorded-loads, scale:F or
    /// fixed:MS. No target is needed and nothing is touched.
    #[arg(long, value_name = "MODE")]
    pub simulate: Option<String>,

    /// Report: a load of more than this many reads is a large load [default: 100]
    #[arg(long, value_name = "READS")]
    pub large_load_reads: Option<usize>,

    /// Report: count load times above these many seconds
    #[arg(long, value_delimiter = ',', value_name = "SECS")]
    pub slow_load_secs: Option<Vec<f64>>,

    /// Report: interval of the write backlog samples, in seconds [default: 10]
    #[arg(long, value_name = "SECS")]
    pub backlog_sample_secs: Option<u64>,

    /// Returns that land on another node: this share of the loads (0 to 1) moves, chosen by --moved-seed
    #[arg(long, value_name = "F")]
    pub moved_share: Option<f64>,
    /// Seed of the choice of moved loads [default: 0]
    #[arg(long, value_name = "N")]
    pub moved_seed: Option<u64>,
    /// Where a moved load's data is: per-node (recomputed on the receiving node) or shared (read from shared storage)
    #[arg(long, value_enum)]
    pub moved_storage: Option<super::moved::MovedStorage>,
    /// Tokens per second the GPU recomputes (per-node moved returns, and the GPU time saved)
    #[arg(long, value_name = "T")]
    pub recompute_tokens_per_sec: Option<f64>,
    /// Where the recompute speed comes from, for the report
    #[arg(long, value_name = "TEXT")]
    pub recompute_source: Option<String>,
    /// Bytes of cached data per token
    #[arg(long, value_name = "B")]
    pub kv_bytes_per_token: Option<u64>,

    /// One engine on several GPUs: every object becomes this many parts `NAME.gpuK`, one per GPU, each GPU with its own
    /// reads and writes at once (1, 2, 4 or 8) [default: 1]
    #[arg(long, value_name = "G")]
    pub gpus_per_engine: Option<u32>,
    /// 1: the cache is stored once for all GPUs (a compressed cache, MLA): one object per chunk, whatever the GPUs
    #[arg(long, value_name = "N")]
    pub store_ranks: Option<u32>,
    /// Scores: output tokens per second one engine decodes, at the recording's number of sessions. With this the report
    /// gives the GPU time saved, output tokens per second and the estimated time to the first token; it needs
    /// --recompute-tokens-per-sec, --kv-bytes-per-token and the requests file.
    #[arg(long, value_name = "T")]
    pub decode_tokens_per_sec: Option<f64>,
    /// The number of sessions the decode speed was measured at
    #[arg(long, value_name = "N")]
    pub decode_sessions: Option<u32>,
    /// Where the decode speed comes from, for the report
    #[arg(long, value_name = "TEXT")]
    pub decode_source: Option<String>,
    /// The requests file of the trace [default: the trace's name with `.requests.tsv` for `.tsv.zst` or `.tsv`]
    #[arg(long, value_name = "FILE")]
    pub requests: Option<PathBuf>,
    /// Time limit of every storage operation, in seconds [default: 300, or the job's `op_timeout_secs`]
    #[arg(long, value_name = "SECS")]
    pub op_timeout_secs: Option<u64>,
    /// Print how far each engine has come every this many seconds (on several hosts, the controller prints each
    /// host's lines too); 0: never [default: 60]
    #[arg(long, value_name = "SECS")]
    pub progress_secs: Option<u64>,
    /// Take the output tokens from this requests file (a recording of the same sessions), matched by round, so that
    /// setups compare on the same output
    #[arg(long, value_name = "FILE")]
    pub output_tokens_from: Option<PathBuf>,
}

/// The requests file next to a trace: `NAME.requests.tsv` for `NAME.tsv.zst` or `NAME.tsv`.
pub fn default_requests_path(trace: &std::path::Path) -> PathBuf {
    let name = trace
        .file_name()
        .map_or(String::new(), |n| n.to_string_lossy().into_owned());
    let stem = name
        .strip_suffix(".tsv.zst")
        .or_else(|| name.strip_suffix(".tsv"))
        .unwrap_or(&name);
    trace.with_file_name(format!("{stem}.requests.tsv"))
}

/// The settings of the scores, if `--decode-tokens-per-sec` is given.
fn score_settings(
    args: &EngineReplayArgs,
    trace: &std::path::Path,
) -> Result<Option<super::score::ScoreSettings>> {
    use super::score::{check_speeds, Requests, ScoreSettings};
    let Some(decode) = args.decode_tokens_per_sec else {
        if args.requests.is_some() || args.output_tokens_from.is_some() {
            bail!("a requests file is used for the scores only: give --decode-tokens-per-sec too");
        }
        return Ok(None);
    };
    let (recompute, bytes) = check_speeds(
        decode,
        args.recompute_tokens_per_sec,
        args.kv_bytes_per_token,
    )?;
    let path = args
        .requests
        .clone()
        .unwrap_or_else(|| default_requests_path(trace));
    let mut requests = Requests::read(&path)?;
    let mut output_match = None;
    if let Some(other) = &args.output_tokens_from {
        let (mixed, m) = requests.with_output_from(&Requests::read(other)?)?;
        requests = mixed;
        output_match = Some(m);
    }
    Ok(Some(ScoreSettings {
        requests: Arc::new(requests),
        output_from: args
            .output_tokens_from
            .as_ref()
            .map(|p| p.display().to_string()),
        output_match,
        decode_tokens_per_sec: decode,
        decode_sessions: args.decode_sessions,
        decode_source: args.decode_source.clone(),
        recompute_tokens_per_sec: recompute,
        recompute_source: args.recompute_source.clone(),
        kv_bytes_per_token: bytes,
    }))
}

/// Parts of each object: the GPUs per engine, or 1 when the cache is stored once (`--store-ranks 1`).
pub fn parts_per_object(gpus: Option<u32>, store_ranks: Option<u32>) -> Result<u32> {
    let g = gpus.unwrap_or(1);
    if ![1, 2, 4, 8].contains(&g) {
        bail!("--gpus-per-engine must be 1, 2, 4 or 8, not {g}");
    }
    match store_ranks {
        None => Ok(g),
        Some(1) => Ok(1),
        Some(r) if r == g => Ok(g),
        Some(r) => {
            bail!("--store-ranks must be 1 (stored once) or the GPUs per engine ({g}), not {r}")
        }
    }
}

impl EngineReplayArgs {
    /// True if engine replay was asked for.
    pub fn is_engine_replay(&self) -> bool {
        self.engines.is_some() || self.simulate.is_some()
    }

    /// An option that only engine replay uses was given without engine replay.
    pub fn stray_option(&self) -> Option<&'static str> {
        [
            (self.reads_per_engine.is_some(), "--reads-per-engine"),
            (self.writes_per_engine.is_some(), "--writes-per-engine"),
            (self.writes_ahead.is_some(), "--writes-ahead"),
            (self.engine_timing.is_some(), "--engine-timing"),
            (self.large_load_reads.is_some(), "--large-load-reads"),
            (self.slow_load_secs.is_some(), "--slow-load-secs"),
            (self.backlog_sample_secs.is_some(), "--backlog-sample-secs"),
            (self.start_from.is_some(), "--start-from"),
            (self.start_to.is_some(), "--start-to"),
            (self.warmup.is_some(), "--warmup"),
            (self.duration.is_some(), "--duration"),
            (self.recorded_duration.is_some(), "--recorded-duration"),
            (self.max_slowdown.is_some(), "--max-slowdown"),
            (self.report.is_some(), "--report"),
            (self.replay_log.is_some(), "--replay-log"),
        ]
        .into_iter()
        .find(|(set, _)| *set)
        .map(|(_, name)| name)
    }
}

/// The starting range from `--start-from` and `--start-to`.
pub fn start_range(from: Option<Duration>, to: Option<Duration>) -> Result<StartRange> {
    match (from, to) {
        (None, None) => StartRange::fixed(Duration::ZERO),
        (Some(f), None) => StartRange::fixed(f),
        (None, Some(_)) => bail!("--start-to needs --start-from"),
        (Some(f), Some(t)) => StartRange::new(f, t),
    }
}

/// The engines and their starting points, from `--engines`, `--start-from` and `--start-to`.
/// Replay and prefill both use this function, so that they cannot disagree.
pub fn engine_setups(
    engines: u32,
    from: Option<Duration>,
    to: Option<Duration>,
) -> Result<Vec<EngineSetup>> {
    if engines == 0 {
        bail!("--engines must be at least 1");
    }
    let range = start_range(from, to)?;
    Ok((1..=engines)
        .map(|n| EngineSetup {
            number: n,
            start_point_ns: range.start_ns_of(u64::from(n - 1)),
            delay_ns: range.delay_ns_of(u64::from(n - 1)),
            guest_of: None,
        })
        .collect())
}

/// A signal that becomes true at the first Ctrl-C or SIGTERM. The replay then stops, closes its log and reports.
/// A second one ends the command at once.
fn on_interrupt() -> Result<tokio::sync::watch::Receiver<bool>> {
    let (tx, rx) = tokio::sync::watch::channel(false);
    let mut int = signal(SignalKind::interrupt())?;
    let mut term = signal(SignalKind::terminate())?;
    tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = int.recv() => {}
                _ = term.recv() => {}
            }
            if *tx.borrow() {
                std::process::exit(EXIT_INTERRUPTED);
            }
            eprintln!("Interrupted: stopping and writing the log and report (again: stop at once)");
            tx.send_replace(true);
        }
    });
    Ok(rx)
}

/// The stretch of the recording to measure, from `--recorded-duration`, `--warmup` and `--max-slowdown`.
fn the_stretch(args: &EngineReplayArgs, warmup: Duration) -> Result<Option<Stretch>> {
    let Some(length) = args.recorded_duration else {
        if args.max_slowdown.is_some() {
            bail!("--max-slowdown needs --recorded-duration");
        }
        return Ok(None);
    };
    if args.duration.is_some() {
        bail!("--duration (a fixed time) and --recorded-duration (a fixed part of the recording) exclude each other");
    }
    if length.is_zero() {
        bail!("--recorded-duration must be more than 0");
    }
    let max_slowdown = args.max_slowdown.unwrap_or(DEFAULT_ENGINE_MAX_SLOWDOWN);
    if !(max_slowdown.is_finite() && max_slowdown >= 1.0) {
        bail!("--max-slowdown must be 1 or more");
    }
    Ok(Some(Stretch {
        warmup_ns: warmup.as_nanos() as i64,
        length_ns: length.as_nanos() as i64,
        max_slowdown,
    }))
}

/// Everything that is wrong with a replay in one text, or None. Any of them makes the result invalid.
fn what_went_wrong<const N: usize>(found: [Option<String>; N]) -> Option<String> {
    let found: Vec<String> = found.into_iter().flatten().collect();
    (!found.is_empty()).then(|| found.join("; also: "))
}

fn incomplete(runs: &[EngineRun]) -> Option<String> {
    check_complete(runs).err().map(|e| e.to_string())
}

/// The replay log and the report file, opened before anything is replayed: a file that cannot be written is found then and
/// not at the end.
fn open_outputs(args: &EngineReplayArgs) -> Result<(Option<ReplayLog>, Option<std::fs::File>)> {
    let log = args
        .replay_log
        .as_deref()
        .map(ReplayLog::create)
        .transpose()?;
    let report = args
        .report
        .as_deref()
        .map(|p| {
            std::fs::File::create(p)
                .with_context(|| format!("cannot write the report {}", p.display()))
        })
        .transpose()?;
    Ok((log, report))
}

/// An engine replay that has been checked and whose trace is loaded: what every host of it needs.
pub struct Prepared {
    pub trace: Arc<Trace>,
    /// All engines of the replay, on every host
    pub setups: Vec<EngineSetup>,
    pub settings: ReportSettings,
    pub reads: usize,
    pub writes: usize,
    pub writes_ahead: usize,
    pub timing: Timing,
    pub stop: Option<Duration>,
    pub stretch: Option<Stretch>,
    pub sim: Option<SimMode>,
    pub continue_on_error: bool,
}

/// How the engines of this host stand to the others.
pub enum Hosts<'a> {
    /// The only host: it decides for itself, and an interrupt is Ctrl-C
    Alone,
    /// One of several, see [`super::multi`]. `combine` gives the first pass of a simulated stretch on this host to the
    /// others and returns all of them together. The replay stops when `interrupt` becomes true, and does not return
    /// before every operation it began has ended.
    Several {
        link: HostLink,
        combine: &'a dyn Fn(StretchEnds) -> Result<StretchEnds>,
        interrupt: tokio::sync::watch::Receiver<bool>,
        /// See `RealParams::start`
        start: Box<dyn FnOnce() -> Result<i64> + Send>,
    },
}

/// Run an engine replay from the command line: print the report, write the files.
pub fn run(
    op_log: PathBuf,
    target: Option<String>,
    continue_on_error: bool,
    dry_run: bool,
    args: &EngineReplayArgs,
) -> Result<()> {
    let Some(p) = prepare(&op_log, target.is_some(), continue_on_error, dry_run, args)? else {
        println!("Dry run: nothing was replayed.");
        return Ok(());
    };
    let all = 1..=p.setups.len() as u32;
    let (runs, ending, mut report_file) = run_engines(&p, all, target, args, Hosts::Alone)?;
    let too_slow = match &ending.error {
        None => ending.cannot_keep_up.clone(),
        Some(_) => None, // something worse
    };
    let report = build_report(&runs, &p.settings, p.trace.skipped_rows, ending);
    println!("{}", render_text(&report));
    if let (Some(file), Some(path)) = (report_file.as_mut(), &args.report) {
        write_json(&report, file)
            .with_context(|| format!("cannot write the report {}", path.display()))?;
        println!("Report written to {}", path.display());
    }
    if let Some(e) = too_slow {
        return Err(e.into());
    }
    match (report.error, report.client_limited) {
        (Some(e), _) => bail!("{e}"),
        (None, Some(why)) => Err(ClientLimited(why).into()),
        (None, None) => Ok(()),
    }
}

/// Check the options, load the trace and work out every engine. None for a dry run, after the checks.
pub fn prepare(
    op_log: &std::path::Path,
    has_target: bool,
    continue_on_error: bool,
    dry_run: bool,
    args: &EngineReplayArgs,
) -> Result<Option<Prepared>> {
    let n_engines = args.engines.unwrap_or(1);
    if n_engines == 0 {
        bail!("--engines must be at least 1");
    }
    let reads = args.reads_per_engine.unwrap_or(DEFAULT_ENGINE_READS);
    let writes = args.writes_per_engine.unwrap_or(DEFAULT_ENGINE_WRITES);
    if reads == 0 || writes == 0 {
        bail!("--reads-per-engine and --writes-per-engine must be at least 1");
    }
    let writes_ahead = args.writes_ahead.unwrap_or(DEFAULT_ENGINE_WRITES_AHEAD);
    if writes_ahead == 0 {
        bail!("--writes-ahead must be at least 1");
    }
    let timing = match args.engine_timing.unwrap_or(TimingArg::Paced) {
        TimingArg::Paced => Timing::Paced,
        TimingArg::Recorded => Timing::Recorded,
    };
    let sim: Option<SimMode> = args.simulate.as_deref().map(str::parse).transpose()?;
    match (&sim, has_target) {
        (None, false) if !dry_run => bail!("engine replay needs --target (or --simulate)"),
        (Some(_), true) => {
            bail!("--simulate touches no storage: --target has no effect with it, leave it out")
        }
        (Some(_), false) if args.writes_ahead.is_some() => {
            bail!("--simulate writes no data: --writes-ahead has no effect with it, leave it out")
        }
        _ => {}
    }
    let warmup = args.warmup.unwrap_or(Duration::ZERO);
    let stop = args.duration.map(|d| warmup + d);
    let stretch = the_stretch(args, warmup)?;

    let parts = parts_per_object(args.gpus_per_engine, args.store_ranks)?;
    let trace = load_trace(
        op_log,
        TraceOptions {
            continue_on_error,
            require_load_numbers: timing == Timing::Paced,
        },
    )?;
    let trace = Arc::new(trace.split_for_gpus(parts)?);
    if parts > 1 {
        println!(
            "  {} GPUs per engine: every object in {parts} parts NAME.gpuK of the recorded size / {parts}, rounded up to 4 KiB (the same on every target)",
            args.gpus_per_engine.unwrap_or(1)
        );
    }
    let setups = engine_setups(n_engines, args.start_from, args.start_to)?;
    println!(
        "Engine replay: {} rows, {} objects, {} engines, {} reads and {} writes at once per engine, timing {:?}",
        trace.rows.len(),
        trace.objects.len(),
        n_engines,
        reads,
        writes,
        timing
    );
    if trace.skipped_rows > 0 {
        println!(
            "  {} rows were not GET, PUT or DELETE and are skipped",
            trace.skipped_rows
        );
    }
    println!(
        "  starting points: {}",
        setups
            .iter()
            .map(|s| {
                let at = format!(
                    "engine {:04} at {} min",
                    s.number,
                    s.start_point_ns / 60_000_000_000
                );
                if s.delay_ns == 0 {
                    at
                } else {
                    format!("{at} (clock {:.1} s later)", s.delay_ns as f64 / 1e9)
                }
            })
            .collect::<Vec<_>>()
            .join(", ")
    );
    if let Some(s) = setups
        .iter()
        .find(|s| s.start_point_ns > trace.last_start())
    {
        bail!(
            "engine {:04} starts at minute {}, after the last operation of the trace: it would do nothing",
            s.number,
            s.start_point_ns / 60_000_000_000
        );
    }
    if let Some(s) = &stretch {
        // Every engine must be able to finish its stretch.
        let needs = |e: &EngineSetup| e.start_point_ns + s.warmup_ns + s.length_ns;
        if let Some(e) = setups.iter().find(|e| needs(e) > trace.last_start()) {
            bail!(
                "engine {:04} starts at minute {} and needs {:.1} minutes of the recording, but the trace ends at minute {:.1}",
                e.number,
                e.start_point_ns / 60_000_000_000,
                (s.warmup_ns + s.length_ns) as f64 / 6e10,
                trace.last_start() as f64 / 6e10
            );
        }
    }
    if dry_run {
        return Ok(None);
    }
    let settings = report_settings(args, op_log)?;
    Ok(Some(Prepared {
        trace,
        setups,
        settings,
        reads,
        writes,
        writes_ahead,
        timing,
        stop,
        stretch,
        sim,
        continue_on_error,
    }))
}

/// The settings of the report, from the options and the requests file (the controller of a replay on several hosts has
/// no trace; `trace` only names the default requests file, which it must have).
pub fn report_settings(args: &EngineReplayArgs, trace: &std::path::Path) -> Result<ReportSettings> {
    let warmup = args.warmup.unwrap_or(Duration::ZERO);
    let stretch = the_stretch(args, warmup)?;
    Ok(ReportSettings {
        warmup_ns: warmup.as_nanos() as i64,
        duration_ns: args.duration.map(|d| d.as_nanos() as i64),
        large_load_reads: args
            .large_load_reads
            .unwrap_or(DEFAULT_REPORT_LARGE_LOAD_READS),
        slow_load_secs: args
            .slow_load_secs
            .clone()
            .unwrap_or_else(|| DEFAULT_REPORT_SLOW_LOAD_SECS.to_vec()),
        backlog_sample_ns: args
            .backlog_sample_secs
            .unwrap_or(DEFAULT_REPORT_BACKLOG_SAMPLE_SECS) as i64
            * 1_000_000_000,
        stretch,
        gpus_per_engine: args.gpus_per_engine.unwrap_or(1),
        store_ranks: args.store_ranks,
        parts_per_object: parts_per_object(args.gpus_per_engine, args.store_ranks)?,
        moved: super::moved::MovedSettings::from_options(
            args.moved_share,
            args.moved_seed,
            args.moved_storage,
            args.recompute_tokens_per_sec,
            args.kv_bytes_per_token,
            args.recompute_source.clone(),
            args.engine_timing.unwrap_or(TimingArg::Paced) == TimingArg::Paced,
        )?,
        score: score_settings(args, trace)?,
    })
}

/// Run the engines numbered `only` of a prepared replay on this host. Returns what they did, how it ended, and the
/// report file if one was asked for (opened before anything was replayed).
pub fn run_engines(
    p: &Prepared,
    only: std::ops::RangeInclusive<u32>,
    target: Option<String>,
    args: &EngineReplayArgs,
    hosts: Hosts<'_>,
) -> Result<(Vec<EngineRun>, Ending, Option<std::fs::File>)> {
    // A replay of its own sets the limit of every storage operation here (else the default); in a job the agent has
    // set the job's limit when the job began (`Config::op_limit_secs`), and the same value is the controller's.
    if matches!(hosts, Hosts::Alone) {
        crate::job_gate::set_op_limit_for_job(args.op_timeout_secs);
    }
    let Prepared {
        trace,
        setups,
        reads,
        writes,
        writes_ahead,
        timing,
        stop,
        stretch,
        sim,
        continue_on_error,
        ..
    } = p;
    let (reads, writes, writes_ahead, timing, stop, stretch, continue_on_error) = (
        *reads,
        *writes,
        *writes_ahead,
        *timing,
        *stop,
        *stretch,
        *continue_on_error,
    );
    let mut setups: Vec<EngineSetup> = setups
        .iter()
        .filter(|s| only.contains(&s.number))
        .copied()
        .collect();
    // The receiving node keeps what a moved request computed: a guest engine on the receiving engine's host
    // replays those writes on the home engine's timeline.
    if let Some(m) = &p.settings.moved {
        let total = p.setups.len() as u32;
        for (receiver, home) in m.guests(total, &only) {
            let h = p.setups[home as usize - 1];
            setups.push(EngineSetup {
                number: receiver,
                guest_of: Some(home),
                ..h
            });
        }
    }
    let moved = p.settings.moved.clone();
    let (link, combine, interrupt, start) = match hosts {
        Hosts::Alone => (None, None, None, None),
        Hosts::Several {
            link,
            combine,
            interrupt,
            start,
        } => (Some(link), Some(combine), Some(interrupt), Some(start)),
    };
    let several = link.is_some();
    let mut report_file = None;
    let (runs, ending): (Vec<EngineRun>, Ending) = if let Some(mode) = *sim {
        println!("  simulation ({:?}): no storage is touched", mode);
        let (log, file) = open_outputs(args)?;
        report_file = file;
        let configs: Vec<(u32, CoreConfig)> = setups
            .iter()
            .map(|s| {
                let cfg = super::real_driver::core_config(
                    s,
                    reads,
                    writes,
                    timing,
                    stop,
                    stretch,
                    moved.as_ref(),
                );
                (s.number, cfg)
            })
            .collect();
        let (runs, cannot_keep_up) = match &stretch {
            Some(s) => {
                let mine = stretch_ends(trace, &configs, s, mode)?;
                let ends = match combine {
                    Some(combine) => combine(mine)?,
                    None => mine,
                };
                let out = finish_stretch(trace, &configs, s, mode, ends)?;
                (out.runs, out.cannot_keep_up)
            }
            None => {
                let mut runs = Vec::new();
                for (number, cfg) in configs {
                    let plan = Arc::new(EnginePlan::build(Arc::clone(trace), cfg)?);
                    runs.push(run_virtual(number, plan, &mut mode.clone())?);
                }
                (runs, None)
            }
        };
        let log_error = log
            .and_then(|l| write_log(&runs, l).err())
            .map(|e| format!("the replay log could not be written: {e:#}"));
        let unfinished = if cannot_keep_up.is_some() {
            None
        } else {
            incomplete(&runs)
        };
        let ending = Ending {
            error: what_went_wrong([log_error, unfinished]),
            direct_io: None,
            cannot_keep_up,
            started_at_ns: None,
        };
        (runs, ending)
    } else {
        limit_generator_threads();
        let target = target.ok_or_else(|| anyhow!("engine replay needs --target"))?;
        let mut params = RealParams {
            trace: Arc::clone(trace),
            engines: setups.clone(),
            timing,
            reads,
            writes,
            writes_ahead,
            stop_issuing_at: stop,
            stretch,
            target: target.clone(),
            continue_on_error,
            log: None,
            interrupt: None,
            link,
            start,
            moved: moved.clone(),
            progress_every: Some(
                args.progress_secs
                    .unwrap_or(crate::constants::ENGINE_PROGRESS_INTERVAL_SECS),
            )
            .filter(|s| *s > 0)
            .map(Duration::from_secs),
            op_limit: None,
        };
        let m = params.memory();
        println!(
            "  memory: {:.2} GiB: {} read buffers of {} bytes, {} write buffers of {} bytes ({} reads and {} writes at once on each of {} GPUs of each engine, the data of {} writes ahead for each engine)",
            (m.read_bytes() + m.write_bytes()) as f64 / (1u64 << 30) as f64,
            m.read_buffers,
            m.read_buffer_bytes,
            m.write_buffers,
            m.write_buffer_bytes,
            reads,
            writes,
            params.trace.gpus(),
            writes_ahead
        );
        if let Some(available) = free_memory() {
            m.check_fits(available)?;
        }
        let threads = params.threads();
        println!(
            "  threads: {} workers (one for each CPU and each read), at most {} for blocking work",
            threads.workers, threads.blocking
        );
        let rt = threads.runtime()?;
        let direct = DirectCheck::start(&target);
        let store = Arc::new(S3dlioStore::new());
        let outcome = rt.block_on(async {
            verify_start_state(store.as_ref(), trace, &target, &setups).await?;
            (params.log, report_file) = open_outputs(args)?;
            params.interrupt = Some(match interrupt {
                Some(given) => given,
                None => on_interrupt()?,
            });
            run_real(
                params,
                Arc::clone(&store) as Arc<dyn super::store::EngineStore>,
            )
            .await
        })?;
        if store.fallback_reads() > 0 {
            println!(
                "  note: {} reads used get() because get_into is unsupported by the store",
                store.fallback_reads()
            );
        }
        if several {
            // Every operation that was begun has ended when the replay of this host is over: the next job may follow.
            drop(rt);
        } else {
            // An operation that the storage still holds must not keep the command from ending.
            rt.shutdown_background();
        }
        let done = |kind| {
            let ops = outcome.runs.iter().flat_map(|r| &r.ops);
            ops.filter(|o| o.kind == kind && o.error.is_none() && o.bytes > 0)
                .count() as u64
        };
        let (direct_io, not_direct) = match &direct {
            Some(d) => {
                let (counts, ok) = d.finish(done(OpKind::Read), done(OpKind::Write));
                (Some(counts), ok.err().map(|e| e.to_string()))
            }
            None => (None, None),
        };
        let stopped = outcome.error.map(|e| format!("replay stopped: {e}"));
        let unfinished = if stopped.is_some() || outcome.cannot_keep_up.is_some() {
            None // says the same less clearly
        } else {
            incomplete(&outcome.runs)
        };
        let ending = Ending {
            error: what_went_wrong([stopped, unfinished, not_direct, outcome.log_error]),
            direct_io,
            cannot_keep_up: outcome.cannot_keep_up,
            started_at_ns: Some(outcome.started_at_ns),
        };
        (outcome.runs, ending)
    };
    Ok((runs, ending, report_file))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn buffered_io_on_a_direct_target_is_an_error_also_when_nothing_else_is_wrong() {
        let direct = || Some("not direct".to_string());
        assert_eq!(what_went_wrong([None, None]), None);
        assert_eq!(what_went_wrong([None, direct()]).unwrap(), "not direct");
        let both = what_went_wrong([Some("interrupted".into()), None, direct()]).unwrap();
        assert_eq!(both, "interrupted; also: not direct");
    }
}
