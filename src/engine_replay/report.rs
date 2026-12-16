//! The report of an engine replay and the replay log.
//!
//! The report covers the loads and operations that *start in the measured window*: from the
//! end of the warm-up (`--warmup`) for `--duration` (to the end of the replay without it). It is
//! given for each engine and for all engines together, as text and as JSON (`--report FILE`).
//!
//! Percentiles are exact (nearest rank: the value at rank `ceil(p/100 * n)` of the `n` sorted
//! values), never estimates. Times are nanoseconds since the engine started replaying.
//!
//! | field | meaning |
//! |---|---|
//! | load time | from when the load's reads are due (the load's start) until its last read ends |
//! | share loading | the union of the load intervals, over the measured time |
//! | schedule slip | the actual load start minus the recorded start (relative to the starting point), at the last load of the window and the largest |
//! | write backlog | bytes of writes that are due and not finished: largest, at the end of the window, and a sample series |
//! | start delay | the actual start minus the moment the operation could start (the latest of due, object ready, slot free), by kind; also the part of the writes' delay spent waiting for their data to be generated |

use super::trace::OpKind;
use super::{EngineRun, OpRecord};
use anyhow::{Context, Result};
use serde::Serialize;
use std::io::Write;
use std::path::Path;

/// Settings of the report.
#[derive(Debug, Clone)]
pub struct ReportSettings {
    /// Warm-up: operations and loads that start before it are not in the report
    pub warmup_ns: i64,
    /// Measured time after the warm-up (None: to the end)
    pub duration_ns: Option<i64>,
    /// A load of more than this many reads is a large load
    pub large_load_reads: usize,
    /// Load times above these (seconds) are counted
    pub slow_load_secs: Vec<f64>,
    /// Interval of the write backlog samples
    pub backlog_sample_ns: i64,
}

impl ReportSettings {
    /// End of the window as configured (`i64::MAX` when open).
    fn nominal_end(&self) -> i64 {
        self.duration_ns
            .map_or(i64::MAX, |d| self.warmup_ns.saturating_add(d))
    }
}

/// A distribution of times, exact.
#[derive(Debug, Clone, Default, Serialize, PartialEq)]
pub struct Dist {
    pub count: u64,
    pub mean_ns: Option<f64>,
    pub p50_ns: Option<i64>,
    pub p90_ns: Option<i64>,
    pub p99_ns: Option<i64>,
    pub max_ns: Option<i64>,
}

/// The value at nearest rank `ceil(p/100 * n)` of the sorted values.
pub fn percentile(sorted: &[i64], p: u32) -> Option<i64> {
    if sorted.is_empty() {
        return None;
    }
    let n = sorted.len() as u64;
    let rank = (u64::from(p) * n).div_ceil(100).max(1);
    Some(sorted[(rank - 1) as usize])
}

impl Dist {
    pub fn of(mut values: Vec<i64>) -> Self {
        if values.is_empty() {
            return Self::default();
        }
        values.sort_unstable();
        let sum: i128 = values.iter().map(|&v| i128::from(v)).sum();
        Self {
            count: values.len() as u64,
            mean_ns: Some(sum as f64 / values.len() as f64),
            p50_ns: percentile(&values, 50),
            p90_ns: percentile(&values, 90),
            p99_ns: percentile(&values, 99),
            max_ns: values.last().copied(),
        }
    }
}

/// Number of loads above a time, and their share of all loads.
#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct Over {
    pub secs: f64,
    pub count: u64,
    pub share: f64,
}

#[derive(Debug, Clone, Default, Serialize, PartialEq)]
pub struct LoadSection {
    /// Loads that started in the window and ended
    pub all: Dist,
    /// The same for loads of more than `large_load_reads` reads
    pub large: Dist,
    pub over_all: Vec<Over>,
    pub over_large: Vec<Over>,
    /// Loads that started in the window and had not ended when the replay stopped
    pub incomplete: u64,
}

#[derive(Debug, Clone, Default, Serialize, PartialEq)]
pub struct Slip {
    /// Slip of the last load that started in the window
    pub at_end_ns: Option<i64>,
    /// Largest slip of a load that started in the window
    pub largest_ns: Option<i64>,
}

#[derive(Debug, Clone, Default, Serialize, PartialEq)]
pub struct Backlog {
    pub largest_bytes: u64,
    /// At the end of the measured window
    pub at_end_bytes: u64,
    /// (time ns, bytes) at every sample interval from the start of the window
    pub samples: Vec<(i64, u64)>,
}

#[derive(Debug, Clone, Default, Serialize, PartialEq)]
pub struct StartDelay {
    pub read: Dist,
    pub write: Dist,
    pub delete: Dist,
    /// The part of the writes' delay spent waiting for their data to be generated
    pub write_data: Dist,
}

#[derive(Debug, Clone, Default, Serialize, PartialEq)]
pub struct Counts {
    pub reads: u64,
    pub read_bytes: u64,
    pub writes: u64,
    pub write_bytes: u64,
    pub deletes: u64,
    pub failures: u64,
}

/// The report of one engine, or of all together.
#[derive(Debug, Clone, Default, Serialize, PartialEq)]
pub struct EngineReport {
    /// Engine number (1-based); None for all engines together
    pub engine: Option<u32>,
    /// Starting point in the trace, ns (None for all engines together)
    pub start_point_ns: Option<i64>,
    pub window_start_ns: i64,
    pub window_end_ns: i64,
    pub measured_ns: i64,
    pub loads: LoadSection,
    /// Union of the load intervals over the measured time
    pub share_loading: Option<f64>,
    pub slip: Slip,
    pub backlog: Backlog,
    pub start_delay: StartDelay,
    pub counts: Counts,
}

/// The whole report.
#[derive(Debug, Clone, Default, Serialize, PartialEq)]
pub struct Report {
    pub engines: Vec<EngineReport>,
    pub overall: EngineReport,
    /// Rows of the trace that were not GET, PUT or DELETE and were skipped
    pub skipped_rows: u64,
    /// Operations planned for all engines
    pub planned_ops: u64,
    /// Operations that were never started (issuing stopped, or the replay failed)
    pub not_started_ops: u64,
}

/// Compute the report from what the engines did.
pub fn build_report(runs: &[EngineRun], settings: &ReportSettings, skipped_rows: u64) -> Report {
    let mut engines: Vec<EngineReport> = runs
        .iter()
        .map(|r| engine_report(std::slice::from_ref(r), settings, Some(r)))
        .collect();
    engines.sort_by_key(|e| e.engine);
    let overall = engine_report(runs, settings, None);
    let planned: u64 = runs.iter().map(|r| r.planned_ops).sum();
    let started: u64 = runs.iter().map(|r| r.ops.len() as u64).sum();
    Report {
        engines,
        overall,
        skipped_rows,
        planned_ops: planned,
        not_started_ops: planned.saturating_sub(started),
    }
}

/// The report of `runs` taken together (one engine, or all).
fn engine_report(
    runs: &[EngineRun],
    settings: &ReportSettings,
    single: Option<&EngineRun>,
) -> EngineReport {
    let ws = settings.warmup_ns;
    let nominal_end = settings.nominal_end();
    let in_window = |t: i64| t >= ws && t < nominal_end;

    // The measured window ends at the configured end, also when the last operation before it ended
    // earlier. Only if every engine came to the end of the trace before that does it end there.
    let last_end = runs.iter().map(|r| r.end_ns).max().unwrap_or(0);
    let trace_ended = runs.iter().all(|r| r.ops.len() as u64 == r.planned_ops);
    let we = if trace_ended || settings.duration_ns.is_none() {
        nominal_end.min(last_end)
    } else {
        nominal_end
    }
    .max(ws);
    let measured = we - ws;

    // Loads
    let mut all_times = Vec::new();
    let mut large_times = Vec::new();
    let mut incomplete = 0u64;
    let mut slip_largest: Option<i64> = None;
    let mut slip_last: Option<(i64, i64)> = None; // (actual start, slip)
    for run in runs {
        for l in &run.loads {
            if !in_window(l.start_ns) {
                continue;
            }
            let slip = l.start_ns - l.recorded_start_ns;
            slip_largest = Some(slip_largest.map_or(slip, |m| m.max(slip)));
            if slip_last.is_none_or(|(s, _)| l.start_ns >= s) {
                slip_last = Some((l.start_ns, slip));
            }
            match l.end_ns {
                Some(e) => {
                    let t = e - l.start_ns;
                    all_times.push(t);
                    if l.reads as usize > settings.large_load_reads {
                        large_times.push(t);
                    }
                }
                None => incomplete += 1,
            }
        }
    }
    let over = |times: &[i64]| -> Vec<Over> {
        settings
            .slow_load_secs
            .iter()
            .map(|&secs| {
                let limit = (secs * 1e9).round() as i64;
                let count = times.iter().filter(|&&t| t > limit).count() as u64;
                Over {
                    secs,
                    count,
                    share: if times.is_empty() {
                        0.0
                    } else {
                        count as f64 / times.len() as f64
                    },
                }
            })
            .collect()
    };
    let loads = LoadSection {
        over_all: over(&all_times),
        over_large: over(&large_times),
        all: Dist::of(all_times),
        large: Dist::of(large_times),
        incomplete,
    };

    // Share of time loading: union of the load intervals of each engine over the measured time.
    let share_loading = if measured > 0 {
        let mut total = 0i64;
        for run in runs {
            let mut iv: Vec<(i64, i64)> = run
                .loads
                .iter()
                .map(|l| (l.start_ns.max(ws), l.end_ns.unwrap_or(run.end_ns).min(we)))
                .filter(|(a, b)| b > a)
                .collect();
            iv.sort_unstable();
            let mut covered = 0i64;
            let mut cur: Option<(i64, i64)> = None;
            for (a, b) in iv {
                match cur {
                    Some((ca, cb)) if a <= cb => cur = Some((ca, cb.max(b))),
                    Some((ca, cb)) => {
                        covered += cb - ca;
                        cur = Some((a, b));
                    }
                    None => cur = Some((a, b)),
                }
            }
            if let Some((ca, cb)) = cur {
                covered += cb - ca;
            }
            total += covered;
        }
        Some(total as f64 / (measured as f64 * runs.len() as f64))
    } else {
        None
    };

    // Operations that started in the window
    let mut counts = Counts::default();
    let (mut d_read, mut d_write, mut d_delete) = (Vec::new(), Vec::new(), Vec::new());
    let mut d_data = Vec::new();
    for run in runs {
        for o in run.ops.iter().filter(|o| in_window(o.start_ns)) {
            let delay = o.start_ns - o.could_start_ns;
            match o.kind {
                OpKind::Read => {
                    counts.reads += 1;
                    counts.read_bytes += o.bytes;
                    d_read.push(delay);
                }
                OpKind::Write => {
                    counts.writes += 1;
                    counts.write_bytes += o.bytes;
                    d_write.push(delay);
                    d_data.push(o.data_wait_ns);
                }
                OpKind::Delete => {
                    counts.deletes += 1;
                    d_delete.push(delay);
                }
            }
            if o.error.is_some() {
                counts.failures += 1;
            }
        }
    }

    EngineReport {
        engine: single.map(|r| r.engine),
        start_point_ns: single.map(|r| r.start_point_ns),
        window_start_ns: ws,
        window_end_ns: we,
        measured_ns: measured,
        loads,
        share_loading,
        slip: Slip {
            at_end_ns: slip_last.map(|(_, s)| s),
            largest_ns: slip_largest,
        },
        backlog: backlog(runs, ws, we, settings.backlog_sample_ns),
        start_delay: StartDelay {
            read: Dist::of(d_read),
            write: Dist::of(d_write),
            delete: Dist::of(d_delete),
            write_data: Dist::of(d_data),
        },
        counts,
    }
}

/// Bytes of writes that are due and not finished, over the window `[ws, we]`.
fn backlog(runs: &[EngineRun], ws: i64, we: i64, sample_ns: i64) -> Backlog {
    // (time, change in bytes): +bytes when due, -bytes when ended; writes never started stay.
    let mut events: Vec<(i64, i128)> = Vec::new();
    for run in runs {
        for o in run.ops.iter().filter(|o| o.kind == OpKind::Write) {
            events.push((o.due_ns, i128::from(o.bytes)));
            events.push((o.end_ns, -i128::from(o.bytes)));
        }
        for w in &run.unstarted_writes {
            events.push((w.due_ns, i128::from(w.bytes)));
        }
    }
    // At equal times a write that ends is taken off before one that is due is added
    // (a write that is due and ends at once is never backlog).
    events.sort_by_key(|e| (e.0, e.1 > 0));
    // The level at time t is the sum of the events at times <= t.
    let mut level: i128 = 0;
    let mut i = 0;
    let advance_to = |t: i64, level: &mut i128, i: &mut usize| {
        while *i < events.len() && events[*i].0 <= t {
            *level += events[*i].1;
            *i += 1;
        }
    };
    advance_to(ws, &mut level, &mut i);
    let mut largest = level;
    let mut samples = Vec::new();
    let mut next_sample = ws;
    loop {
        // the next time something changes or a sample is due, inside the window
        let next_event = events.get(i).map_or(i64::MAX, |e| e.0);
        let sample_t = if sample_ns > 0 { next_sample } else { i64::MAX };
        let t = next_event.min(sample_t);
        if t > we {
            break;
        }
        advance_to(t, &mut level, &mut i);
        largest = largest.max(level);
        if sample_t == t {
            samples.push((t, level.max(0) as u64));
            next_sample += sample_ns;
        }
    }
    advance_to(we, &mut level, &mut i);
    Backlog {
        largest_bytes: largest.max(0) as u64,
        at_end_bytes: level.max(0) as u64,
        samples,
    }
}

// -------------------------------------------------------------------------------------------
// Text
// -------------------------------------------------------------------------------------------

fn ms(ns: i64) -> String {
    format!("{:.3} ms", ns as f64 / 1e6)
}

fn opt_ms(v: Option<i64>) -> String {
    v.map_or("-".to_string(), ms)
}

fn dist_line(d: &Dist) -> String {
    if d.count == 0 {
        return "none".to_string();
    }
    format!(
        "count {}, mean {}, p50 {}, p90 {}, p99 {}, max {}",
        d.count,
        ms(d.mean_ns.unwrap_or(0.0).round() as i64),
        opt_ms(d.p50_ns),
        opt_ms(d.p90_ns),
        opt_ms(d.p99_ns),
        opt_ms(d.max_ns)
    )
}

fn mib(bytes: u64) -> String {
    format!("{:.2} MiB", bytes as f64 / (1024.0 * 1024.0))
}

fn overs_line(overs: &[Over]) -> String {
    overs
        .iter()
        .map(|o| format!("> {} s: {} ({:.1}%)", o.secs, o.count, o.share * 100.0))
        .collect::<Vec<_>>()
        .join(", ")
}

fn write_section(out: &mut String, title: &str, e: &EngineReport) {
    use std::fmt::Write as _;
    let _ = writeln!(out, "{title}");
    let _ = writeln!(
        out,
        "  measured window: {} to {} ({})",
        ms(e.window_start_ns),
        ms(e.window_end_ns),
        ms(e.measured_ns)
    );
    let _ = writeln!(out, "  load time:       {}", dist_line(&e.loads.all));
    let _ = writeln!(out, "                   {}", overs_line(&e.loads.over_all));
    let _ = writeln!(out, "  large loads:     {}", dist_line(&e.loads.large));
    let _ = writeln!(
        out,
        "                   {}",
        overs_line(&e.loads.over_large)
    );
    if e.loads.incomplete > 0 {
        let _ = writeln!(
            out,
            "  loads not finished at the end: {}",
            e.loads.incomplete
        );
    }
    let _ = writeln!(
        out,
        "  share loading:   {}",
        e.share_loading
            .map_or("-".to_string(), |s| format!("{:.1}%", s * 100.0))
    );
    let _ = writeln!(
        out,
        "  schedule slip:   at the end {}, largest {}",
        opt_ms(e.slip.at_end_ns),
        opt_ms(e.slip.largest_ns)
    );
    let _ = writeln!(
        out,
        "  write backlog:   largest {}, at the end {}, {} samples",
        mib(e.backlog.largest_bytes),
        mib(e.backlog.at_end_bytes),
        e.backlog.samples.len()
    );
    for (name, d) in [
        ("reads", &e.start_delay.read),
        ("writes", &e.start_delay.write),
        ("deletes", &e.start_delay.delete),
        ("writes, waiting for data", &e.start_delay.write_data),
    ] {
        let _ = writeln!(
            out,
            "  start delay {name}: count {}, p50 {}, p99 {}, max {}",
            d.count,
            opt_ms(d.p50_ns),
            opt_ms(d.p99_ns),
            opt_ms(d.max_ns)
        );
    }
    let c = &e.counts;
    let _ = writeln!(
        out,
        "  operations:      reads {} ({}), writes {} ({}), deletes {}, failures {}",
        c.reads,
        mib(c.read_bytes),
        c.writes,
        mib(c.write_bytes),
        c.deletes,
        c.failures
    );
}

/// The report as text.
pub fn render_text(report: &Report) -> String {
    use std::fmt::Write as _;
    let mut out = String::new();
    let _ = writeln!(out, "Engine replay report");
    let _ = writeln!(out, "  engines: {}", report.engines.len());
    for e in &report.engines {
        let _ = writeln!(
            out,
            "  engine {:04}: starting point {:.0} s into the trace",
            e.engine.unwrap_or(0),
            e.start_point_ns.unwrap_or(0) as f64 / 1e9
        );
    }
    if report.skipped_rows > 0 {
        let _ = writeln!(
            out,
            "  trace rows skipped (not GET, PUT, DELETE): {}",
            report.skipped_rows
        );
    }
    if report.not_started_ops > 0 {
        let _ = writeln!(
            out,
            "  operations not started: {} of {}",
            report.not_started_ops, report.planned_ops
        );
    }
    write_section(&mut out, "All engines", &report.overall);
    for e in &report.engines {
        write_section(&mut out, &format!("Engine {:04}", e.engine.unwrap_or(0)), e);
    }
    out
}

/// Write the report as JSON.
pub fn write_json(report: &Report, path: &Path) -> Result<()> {
    let text = serde_json::to_string_pretty(report)?;
    std::fs::write(path, text).with_context(|| format!("cannot write report {}", path.display()))
}

// -------------------------------------------------------------------------------------------
// Replay log
// -------------------------------------------------------------------------------------------

/// Header of the replay log.
pub const LOG_HEADER: &str =
    "engine\tidx\top\tload\tdue_ns\tready_ns\tcould_start_ns\tstart_ns\tend_ns\tbytes\terror";

/// The replay log: one TSV row per operation, optionally zstd-compressed (a `.zst` file name).
/// Written through a buffer.
pub struct ReplayLog {
    out: Box<dyn Write + Send>,
}

impl ReplayLog {
    /// Create the log file and write its header.
    pub fn create(path: &Path) -> Result<Self> {
        let file = std::fs::File::create(path)
            .with_context(|| format!("cannot create replay log {}", path.display()))?;
        let buffered =
            std::io::BufWriter::with_capacity(crate::constants::ENGINE_LOG_BUFFER_BYTES, file);
        let out: Box<dyn Write + Send> = if path.extension().is_some_and(|e| e == "zst") {
            Box::new(zstd::stream::write::Encoder::new(buffered, 1)?.auto_finish())
        } else {
            Box::new(buffered)
        };
        let mut log = Self { out };
        writeln!(log.out, "{LOG_HEADER}")?;
        Ok(log)
    }

    /// Write one row.
    pub fn write(&mut self, o: &OpRecord) -> Result<()> {
        let error = o
            .error
            .as_deref()
            .unwrap_or("")
            .replace(['\t', '\n', '\r'], " ");
        writeln!(
            self.out,
            "{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}",
            o.engine,
            o.idx,
            o.kind.name(),
            o.load,
            o.due_ns,
            o.ready_ns,
            o.could_start_ns,
            o.start_ns,
            o.end_ns,
            o.bytes,
            error
        )?;
        Ok(())
    }

    /// Flush and close (the compressed stream is finished).
    pub fn finish(mut self) -> Result<()> {
        self.out.flush()?;
        Ok(())
    }
}

/// Write the log of finished runs, in order of start time.
pub fn write_log(runs: &[EngineRun], path: &Path) -> Result<()> {
    let mut all: Vec<&OpRecord> = runs.iter().flat_map(|r| r.ops.iter()).collect();
    all.sort_by_key(|o| (o.start_ns, o.engine, o.idx));
    let mut log = ReplayLog::create(path)?;
    for o in all {
        log.write(o)?;
    }
    log.finish()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine_replay::{LoadRecord, UnstartedWrite};

    fn settings() -> ReportSettings {
        ReportSettings {
            warmup_ns: 0,
            duration_ns: None,
            large_load_reads: 100,
            slow_load_secs: vec![0.5, 1.0, 2.0],
            backlog_sample_ns: 10_000_000_000,
        }
    }

    fn op(kind: OpKind, due: i64, start: i64, end: i64, bytes: u64) -> OpRecord {
        OpRecord {
            engine: 1,
            idx: 0,
            kind,
            load: 0,
            due_ns: due,
            ready_ns: 0,
            could_start_ns: due,
            start_ns: start,
            end_ns: end,
            bytes,
            data_wait_ns: 0,
            error: None,
        }
    }

    const S: i64 = 1_000_000_000;

    #[test]
    fn percentiles_are_exact_nearest_rank() {
        let v: Vec<i64> = (1..=10).collect();
        assert_eq!(percentile(&v, 50), Some(5));
        assert_eq!(percentile(&v, 90), Some(9));
        assert_eq!(percentile(&v, 99), Some(10));
        assert_eq!(percentile(&[7], 1), Some(7));
        assert_eq!(percentile(&[], 50), None);
        let d = Dist::of(vec![30, 10, 20]);
        assert_eq!(
            (d.count, d.p50_ns, d.max_ns, d.mean_ns),
            (3, Some(20), Some(30), Some(20.0))
        );
    }

    #[test]
    fn the_window_ends_at_its_set_end_unless_the_trace_ended_before() {
        let mut st = settings();
        st.duration_ns = Some(10 * S);
        let run = |planned_ops| EngineRun {
            engine: 1,
            ops: vec![op(OpKind::Read, 0, S, 4 * S, 1)],
            planned_ops,
            end_ns: 4 * S,
            ..Default::default()
        };
        // Idle until 10 s, with more to come after it: the idle time was measured too.
        let r = build_report(&[run(2)], &st, 0);
        assert_eq!(r.overall.measured_ns, 10 * S);
        // Nothing more to come: there was nothing to measure after 4 s.
        let r = build_report(&[run(1)], &st, 0);
        assert_eq!(r.overall.measured_ns, 4 * S);
        // One engine goes on, so the window of both together goes on.
        let r = build_report(&[run(1), run(2)], &st, 0);
        assert_eq!(r.overall.measured_ns, 10 * S);
    }

    #[test]
    fn the_wait_for_write_data_is_reported_apart_and_for_writes_only() {
        let waited = |ns: i64| OpRecord {
            data_wait_ns: ns,
            ..op(OpKind::Write, 0, 10, 20, 1)
        };
        let run = EngineRun {
            engine: 1,
            ops: vec![waited(7), waited(3), op(OpKind::Read, 0, 5, 20, 1)],
            end_ns: 20,
            ..Default::default()
        };
        let r = build_report(&[run], &settings(), 0);
        let d = &r.overall.start_delay;
        assert_eq!((d.write_data.count, d.write_data.max_ns), (2, Some(7)));
        assert_eq!((d.write.count, d.write.max_ns), (2, Some(10)));
        assert!(render_text(&r).contains("start delay writes, waiting for data: count 2"));
    }

    #[test]
    fn write_backlog_is_bytes_due_and_not_finished() {
        // write A: 100 bytes due 1 s, ends 5 s; B: 50 bytes due 2 s, ends 3 s;
        // C: 10 bytes due 4 s, never started
        let run = EngineRun {
            engine: 1,
            ops: vec![
                op(OpKind::Write, S, S, 5 * S, 100),
                op(OpKind::Write, 2 * S, 4 * S, 3 * S, 50),
            ],
            unstarted_writes: vec![UnstartedWrite {
                engine: 1,
                idx: 9,
                due_ns: 4 * S,
                bytes: 10,
            }],
            end_ns: 6 * S,
            ..Default::default()
        };
        let mut st = settings();
        st.backlog_sample_ns = S;
        let r = build_report(&[run], &st, 0);
        let b = &r.overall.backlog;
        // 1 s: 100; 2 s: 150; 3 s: 100 (B ended); 4 s: 110; 5 s: 10 (A ended); 6 s: 10
        assert_eq!(b.largest_bytes, 150);
        assert_eq!(b.at_end_bytes, 10);
        let got: Vec<(i64, u64)> = b.samples.clone();
        assert_eq!(
            got,
            vec![
                (0, 0),
                (S, 100),
                (2 * S, 150),
                (3 * S, 100),
                (4 * S, 110),
                (5 * S, 10),
                (6 * S, 10)
            ]
        );
    }

    #[test]
    fn loads_slip_share_and_start_delay_are_computed_over_the_window() {
        let load = |n, start, rec, end: Option<i64>, reads| LoadRecord {
            engine: 1,
            number: n,
            reads,
            start_ns: start,
            recorded_start_ns: rec,
            end_ns: end,
        };
        let run = EngineRun {
            engine: 1,
            loads: vec![
                load(1, 0, 0, Some(S), 4),                   // 1 s
                load(2, 2 * S, S, Some(2 * S + S / 4), 200), // 0.25 s, large, slip 1 s
                load(3, 4 * S, 2 * S, Some(7 * S), 3),       // 3 s, slip 2 s
            ],
            ops: vec![
                OpRecord {
                    could_start_ns: 90,
                    start_ns: 100,
                    ..op(OpKind::Read, 0, 100, 200, 5)
                },
                OpRecord {
                    could_start_ns: 0,
                    start_ns: 300,
                    ..op(OpKind::Read, 0, 300, 400, 5)
                },
                OpRecord {
                    error: Some("x".into()),
                    ..op(OpKind::Delete, 0, 1, 2, 0)
                },
            ],
            end_ns: 10 * S,
            ..Default::default()
        };
        let mut st = settings();
        st.warmup_ns = S; // load 1 started before the window
        let r = build_report(&[run], &st, 0);
        let e = &r.overall;
        assert_eq!(e.loads.all.count, 2);
        assert_eq!(e.loads.all.p50_ns, Some(S / 4));
        assert_eq!(e.loads.all.max_ns, Some(3 * S));
        assert_eq!(e.loads.large.count, 1);
        assert_eq!(e.loads.over_all[0].count, 1); // > 0.5 s: the 3 s load
        assert_eq!(e.loads.over_all[2].count, 1); // > 2 s
        assert_eq!(e.slip.largest_ns, Some(2 * S));
        assert_eq!(e.slip.at_end_ns, Some(2 * S));
        // measured 1 s..10 s = 9 s; loading: load 1 inside the window 1 s..1 s (none),
        // load 2 0.25 s, load 3 3 s
        let share = e.share_loading.unwrap();
        assert!((share - 3.25 / 9.0).abs() < 1e-12, "{share}");
        // ops that started before the window (start 100 ns, 300 ns, 1 ns) are not counted
        assert_eq!(e.counts.reads, 0);
    }

    #[test]
    fn counts_and_start_delay_count_operations_that_start_in_the_window() {
        let run = EngineRun {
            engine: 1,
            ops: vec![
                OpRecord {
                    could_start_ns: S,
                    ..op(OpKind::Read, S, S + 1000, 2 * S, 10)
                },
                OpRecord {
                    could_start_ns: 2 * S,
                    ..op(OpKind::Read, S, 2 * S + 500, 3 * S, 20)
                },
                OpRecord {
                    error: Some("e".into()),
                    ..op(OpKind::Write, S, S, 2 * S, 7)
                },
                op(OpKind::Delete, S, S, S, 0),
            ],
            end_ns: 3 * S,
            ..Default::default()
        };
        let r = build_report(&[run], &settings(), 0);
        let c = &r.overall.counts;
        assert_eq!(
            (
                c.reads,
                c.read_bytes,
                c.writes,
                c.write_bytes,
                c.deletes,
                c.failures
            ),
            (2, 30, 1, 7, 1, 1)
        );
        assert_eq!(r.overall.start_delay.read.max_ns, Some(1000));
        assert_eq!(r.overall.start_delay.read.p50_ns, Some(500));
    }

    #[test]
    fn the_replay_log_has_one_row_per_operation_and_a_zst_name_compresses() {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("target/test-tmp");
        std::fs::create_dir_all(&dir).unwrap();
        let tmp = tempfile::Builder::new().tempdir_in(dir).unwrap();
        let run = EngineRun {
            engine: 1,
            ops: vec![
                op(OpKind::Read, 1, 2, 3, 4),
                OpRecord {
                    error: Some("a\tb".into()),
                    ..op(OpKind::Write, 5, 6, 7, 8)
                },
            ],
            ..Default::default()
        };
        for name in ["log.tsv", "log.tsv.zst"] {
            let path = tmp.path().join(name);
            write_log(std::slice::from_ref(&run), &path).unwrap();
            let text = if name.ends_with("zst") {
                String::from_utf8(zstd::decode_all(std::fs::File::open(&path).unwrap()).unwrap())
                    .unwrap()
            } else {
                std::fs::read_to_string(&path).unwrap()
            };
            let lines: Vec<&str> = text.lines().collect();
            assert_eq!(lines[0], LOG_HEADER);
            assert_eq!(lines[1], "1\t0\tGET\t0\t1\t0\t1\t2\t3\t4\t");
            assert_eq!(lines[2], "1\t0\tPUT\t0\t5\t0\t5\t6\t7\t8\ta b");
        }
    }
}
