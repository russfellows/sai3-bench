//! The command line side of engine replay: options, the run, and the printed report.

use super::core::{CoreConfig, EnginePlan, Timing};
use super::real_driver::{run_real, verify_start_state, EngineSetup, RealParams};
use super::report::{build_report, render_text, write_json, write_log, ReportSettings};
use super::start::StartRange;
use super::store::S3dlioStore;
use super::trace::{load_trace, TraceOptions};
use super::virtual_driver::{run_virtual, SimMode};
use super::{check_complete, EngineRun};
use crate::constants::*;
use anyhow::{anyhow, bail, Result};
use clap::{Args, ValueEnum};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

/// How loads and operations are timed.
#[derive(Debug, Clone, Copy, ValueEnum, PartialEq, Eq)]
pub enum TimingArg {
    /// Each load starts when the one before has ended, plus the recorded gap (default)
    Paced,
    /// Every operation at its recorded time (for checking)
    Recorded,
}

/// Options of engine replay (`replay --engines N`). See "Engine replay" in docs/USAGE.md.
#[derive(Args, Debug, Clone)]
pub struct EngineReplayArgs {
    /// Engine replay: number of engines. Each reads the same trace in its own folder
    /// `<target>/engine-0001/...` from its own starting point. Without this (and without
    /// --simulate) the old replay runs.
    #[arg(long, value_name = "N")]
    pub engines: Option<u32>,

    /// Engine replay: reads in flight at once per engine, shared by all its loads
    #[arg(long, default_value_t = DEFAULT_ENGINE_READS, value_name = "R")]
    pub reads_per_engine: usize,

    /// Engine replay: writes in flight at once per engine
    #[arg(long, default_value_t = DEFAULT_ENGINE_WRITES, value_name = "W")]
    pub writes_per_engine: usize,

    /// Engine replay timing: paced (loads follow each other as in the recording) or recorded
    /// (every operation at its recorded time)
    #[arg(long, value_enum, default_value_t = TimingArg::Paced)]
    pub engine_timing: TimingArg,

    /// Engine replay: first starting point, a whole number of minutes into the trace (e.g. 40m)
    #[arg(long, value_parser = humantime::parse_duration, value_name = "DURATION")]
    pub start_from: Option<Duration>,

    /// Engine replay: last starting point (whole minutes); engines spread over [from, to]
    #[arg(long, value_parser = humantime::parse_duration, value_name = "DURATION")]
    pub start_to: Option<Duration>,

    /// Engine replay: warm-up; the report starts after it
    #[arg(long, value_parser = humantime::parse_duration, value_name = "DURATION")]
    pub warmup: Option<Duration>,

    /// Engine replay: measured time after the warm-up; what is due before warmup + duration still
    /// runs to its end, nothing after that
    #[arg(long, value_parser = humantime::parse_duration, value_name = "DURATION")]
    pub duration: Option<Duration>,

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

    /// Report: a load of more than this many reads is a large load
    #[arg(long, default_value_t = DEFAULT_REPORT_LARGE_LOAD_READS, value_name = "READS")]
    pub large_load_reads: usize,

    /// Report: count load times above these many seconds
    #[arg(long, value_delimiter = ',', value_name = "SECS")]
    pub slow_load_secs: Option<Vec<f64>>,

    /// Report: interval of the write backlog samples, in seconds
    #[arg(long, default_value_t = DEFAULT_REPORT_BACKLOG_SAMPLE_SECS, value_name = "SECS")]
    pub backlog_sample_secs: u64,
}

impl EngineReplayArgs {
    /// True if engine replay was asked for.
    pub fn is_engine_replay(&self) -> bool {
        self.engines.is_some() || self.simulate.is_some()
    }

    /// An option that only engine replay uses was given without engine replay.
    pub fn stray_option(&self) -> Option<&'static str> {
        [
            (self.start_from.is_some(), "--start-from"),
            (self.start_to.is_some(), "--start-to"),
            (self.warmup.is_some(), "--warmup"),
            (self.duration.is_some(), "--duration"),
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
        })
        .collect())
}

/// Run an engine replay from the command line: print the report, write the files.
pub fn run(
    op_log: PathBuf,
    target: Option<String>,
    continue_on_error: bool,
    dry_run: bool,
    args: &EngineReplayArgs,
) -> Result<()> {
    let n_engines = args.engines.unwrap_or(1);
    if n_engines == 0 {
        bail!("--engines must be at least 1");
    }
    if args.reads_per_engine == 0 || args.writes_per_engine == 0 {
        bail!("--reads-per-engine and --writes-per-engine must be at least 1");
    }
    let timing = match args.engine_timing {
        TimingArg::Paced => Timing::Paced,
        TimingArg::Recorded => Timing::Recorded,
    };
    let sim: Option<SimMode> = args.simulate.as_deref().map(str::parse).transpose()?;
    if sim.is_none() && target.is_none() && !dry_run {
        bail!("engine replay needs --target (or --simulate)");
    }
    let warmup = args.warmup.unwrap_or(Duration::ZERO);
    let stop = args.duration.map(|d| warmup + d);

    let trace = Arc::new(load_trace(
        &op_log,
        TraceOptions {
            continue_on_error,
            require_load_numbers: timing == Timing::Paced,
        },
    )?);
    let setups = engine_setups(n_engines, args.start_from, args.start_to)?;
    println!(
        "Engine replay: {} rows, {} objects, {} engines, {} reads and {} writes at once per engine, timing {:?}",
        trace.rows.len(),
        trace.objects.len(),
        n_engines,
        args.reads_per_engine,
        args.writes_per_engine,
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
            .map(|s| format!(
                "engine {:04} at {} min",
                s.number,
                s.start_point_ns / 60_000_000_000
            ))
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
    if dry_run {
        println!("Dry run: nothing was replayed.");
        return Ok(());
    }

    let settings = ReportSettings {
        warmup_ns: warmup.as_nanos() as i64,
        duration_ns: args.duration.map(|d| d.as_nanos() as i64),
        large_load_reads: args.large_load_reads,
        slow_load_secs: args
            .slow_load_secs
            .clone()
            .unwrap_or_else(|| DEFAULT_REPORT_SLOW_LOAD_SECS.to_vec()),
        backlog_sample_ns: args.backlog_sample_secs as i64 * 1_000_000_000,
    };

    let (runs, error): (Vec<EngineRun>, Option<String>) = if let Some(mode) = sim {
        println!("  simulation ({:?}): no storage is touched", mode);
        let mut runs = Vec::new();
        for s in &setups {
            let cfg = CoreConfig {
                reads: args.reads_per_engine,
                writes: args.writes_per_engine,
                timing,
                start_point: s.start_point_ns,
                stop_issuing_at: stop.map(|d| d.as_nanos() as i64),
            };
            let plan = Arc::new(EnginePlan::build(Arc::clone(&trace), cfg)?);
            let mut model = mode;
            runs.push(run_virtual(s.number, plan, &mut model)?);
        }
        if let Some(path) = &args.replay_log {
            write_log(&runs, path)?;
        }
        (runs, None)
    } else {
        let target = target.ok_or_else(|| anyhow!("engine replay needs --target"))?;
        let params = RealParams {
            trace: Arc::clone(&trace),
            engines: setups.clone(),
            timing,
            reads: args.reads_per_engine,
            writes: args.writes_per_engine,
            stop_issuing_at: stop,
            target: target.clone(),
            continue_on_error,
            log_path: args.replay_log.clone(),
        };
        let m = params.memory();
        println!(
            "  memory: {} read buffers of {} bytes, at most {} write buffers of {} bytes, {:.2} GiB in all; {} threads prepare write data",
            m.read_buffers,
            m.read_buffer_bytes,
            m.write_buffers,
            m.write_buffer_bytes,
            (m.read_bytes() + m.write_bytes()) as f64 / (1u64 << 30) as f64,
            m.prep_threads
        );
        let rt = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()?;
        let store = Arc::new(S3dlioStore::new());
        let outcome = rt.block_on(async {
            verify_start_state(store.as_ref(), &trace, &target, &setups).await?;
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
        (outcome.runs, outcome.error)
    };

    let report = build_report(&runs, &settings, trace.skipped_rows);
    println!("{}", render_text(&report));
    if let Some(path) = &args.report {
        write_json(&report, path)?;
        println!("Report written to {}", path.display());
    }
    if let Some(e) = error {
        bail!("replay stopped: {e}");
    }
    check_complete(&runs)
}
