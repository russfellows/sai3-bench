//! The report of an engine replay and the replay log.
//!
//! The report covers the *measured window*: from the end of the warm-up (`--warmup`) for `--duration` (to the
//! end of the replay without it). Operations count if they start in it. Loads count if any part of them is in it: also
//! those under way when it begins, with their whole time. On very slow storage one load can span the whole window,
//! and a report without it would look as if nothing were slow. It is given for each engine and for all engines
//! together, as text and as JSON (`--report FILE`).
//!
//! Percentiles are exact (nearest rank: the value at rank `ceil(p/100 * n)` of the `n` sorted
//! values), never estimates. Times are nanoseconds since the engine started replaying.
//!
//! | field | meaning |
//! |---|---|
//! | load time | from when the load's reads are due (the load's start) until its last read ends |
//! | share loading | the union of the load intervals, over the measured time |
//! | schedule slip | how far the engine is behind its recording, at the end of the window and the largest in it. It is the actual start of a load minus the recorded one, and grows while a load takes longer than recorded ([`super::LoadRecord::slip_at`]). For all engines together: that of the engine furthest behind |
//! | in flight | the most reads, and the most writes, that were in flight at once |
//! | write backlog | bytes of writes that are due and not finished: largest, at the end of the window, and a sample series |
//! | start delay | the actual start minus the moment the operation could start (the latest of due, object ready, slot free), by kind; also the part of the writes' delay spent waiting for their data to be generated |

use super::direct::DirectCounts;
use super::trace::OpKind;
use super::{CannotKeepUp, EngineRun, LoadRecord, OpRecord, Stretch};
use crate::constants::{
    ENGINE_CLIENT_LIMIT_LATE_SHARE, ENGINE_CLIENT_LIMIT_MIN_LATE,
    ENGINE_CLIENT_LIMIT_SHORT_LATE_SHARE, ENGINE_CLIENT_LIMIT_SHORT_MIN_LATE, ENGINE_LATE_START_NS,
};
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
    /// Measure this stretch of the recording instead of a window of time
    pub stretch: Option<Stretch>,
    /// Returns that land on another node, if any
    pub moved: Option<super::moved::MovedSettings>,
    /// GPUs per engine, the ranks that store the cache (None: every GPU) and parts per object (1 when stored once)
    pub gpus_per_engine: u32,
    pub store_ranks: Option<u32>,
    pub parts_per_object: u32,
    /// The scores, if their settings are given (see `super::score`)
    pub score: Option<super::score::ScoreSettings>,
}

impl ReportSettings {
    /// End of the window as configured (`i64::MAX` when open).
    pub(crate) fn nominal_end(&self) -> i64 {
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
    /// Loads of which any part is in the window, and that ended: their whole times
    pub all: Dist,
    /// The same for loads of more than `large_load_reads` reads
    pub large: Dist,
    pub over_all: Vec<Over>,
    pub over_large: Vec<Over>,
    /// Those of them that were under way when the window began
    pub under_way_at_start: Dist,
    /// Loads of the window that had not ended when the replay stopped (only after an error or an interrupt)
    pub incomplete: u64,
}

#[derive(Debug, Clone, Default, Serialize, PartialEq)]
pub struct Slip {
    /// At the end of the window, also when a load is under way then
    pub at_end_ns: Option<i64>,
    /// The largest at any moment of the window
    pub largest_ns: Option<i64>,
}

/// The most operations that were in flight at once.
#[derive(Debug, Clone, Default, Serialize, PartialEq)]
pub struct InFlight {
    pub reads: u64,
    pub writes: u64,
    /// The most that could have been in flight: due, object ready, a slot free. Not started yet counts too. If this is
    /// clearly higher than what was in flight, the client did not keep up and the storage is not the limit.
    pub reads_possible: u64,
    pub writes_possible: u64,
}

/// Operations that started later than they could have, by more than a limit: the fault of the client.
#[derive(Debug, Clone, Default, Serialize, PartialEq)]
pub struct Late {
    pub limit_ns: i64,
    pub count: u64,
    /// Of all operations of the window
    pub share: f64,
    pub reads: u64,
    pub writes: u64,
    pub deletes: u64,
    /// Writes that waited longer than the limit for their data to be generated, and all that writes waited for it
    pub writes_without_data: u64,
    pub data_wait_sum_ns: i64,
}

impl Late {
    /// Why the client and not the storage was the limit, if it was: too large a share of one kind of operation started late.
    fn client_limited(&self, c: &Counts) -> Option<String> {
        let kinds = [
            ("reads", self.reads, c.reads),
            ("writes", self.writes, c.writes),
            ("deletes", self.deletes, c.deletes),
        ];
        let over = |late: u64, all: u64, at_least: u64, share: f64| {
            late >= at_least && late as f64 > all as f64 * share
        };
        let too_many = |late: u64, all: u64| {
            over(
                late,
                all,
                ENGINE_CLIENT_LIMIT_MIN_LATE,
                ENGINE_CLIENT_LIMIT_LATE_SHARE,
            ) || over(
                late,
                all,
                ENGINE_CLIENT_LIMIT_SHORT_MIN_LATE,
                ENGINE_CLIENT_LIMIT_SHORT_LATE_SHARE,
            )
        };
        let found: Vec<String> = kinds
            .iter()
            .filter(|(_, late, all)| too_many(*late, *all))
            .map(|(kind, late, all)| {
                format!(
                    "{:.1}% of the {kind} started more than {} after they could",
                    *late as f64 / *all as f64 * 100.0,
                    ms(self.limit_ns)
                )
            })
            .collect();
        if found.is_empty() {
            return None;
        }
        let data = if self.writes_without_data > 0 {
            format!(
                "; {} writes waited for their data (more of them can have it ready: --writes-ahead)",
                self.writes_without_data
            )
        } else {
            String::new()
        };
        Some(found.join(", ") + &data)
    }
}

/// The engine with the worst value of one measure.
#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct Worst {
    pub measure: &'static str,
    pub engine: u32,
    /// In the unit of `unit`
    pub value: f64,
    pub unit: &'static str,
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

/// One load that was measured.
#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct MeasuredLoad {
    /// Load number of the trace
    pub load: u32,
    pub reads: u32,
    pub start_ns: i64,
    /// None if it had not ended when the replay stopped
    pub time_ns: Option<i64>,
}

/// How the measurement of a stretch of the recording went.
#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct StretchReport {
    pub warmup_ns: i64,
    pub length_ns: i64,
    pub max_slowdown: f64,
    pub cannot_keep_up: bool,
    /// No engine came to the end of the trace while another one was still being measured
    pub full_load: bool,
    /// Engines that did
    pub ran_out: u64,
    pub first_ran_out_engine: Option<u32>,
    pub first_ran_out_ns: Option<i64>,
}

/// The report of one engine, or of all together.
#[derive(Debug, Clone, Default, Serialize, PartialEq)]
pub struct EngineReport {
    /// Engine number (1-based); None for all engines together
    pub engine: Option<u32>,
    /// Starting point in the trace, ns (None for all engines together)
    pub start_point_ns: Option<i64>,
    /// With a stretch of the recording, each engine has its own window: the time in which it played the stretch. For all
    /// engines together it is from the first begin to the last end.
    pub window_start_ns: i64,
    pub window_end_ns: i64,
    pub measured_ns: i64,
    /// With a stretch: its recorded length, for all engines together the sum
    pub recorded_length_ns: Option<i64>,
    /// The time the engine took to play it, or the length of the window; for all engines together the sum
    pub actual_length_ns: i64,
    /// Load times of the measured loads, added up
    pub load_time_sum_ns: i64,
    /// The measured loads one by one, in order (empty for all engines together)
    pub measured_loads: Vec<MeasuredLoad>,
    pub loads: LoadSection,
    /// Union of the load intervals over the measured time
    pub share_loading: Option<f64>,
    pub slip: Slip,
    pub backlog: Backlog,
    pub start_delay: StartDelay,
    pub in_flight: InFlight,
    pub started_late: Late,
    pub counts: Counts,
}

/// How a replay ended, besides what its engines did.
#[derive(Debug, Clone, Default)]
pub struct Ending {
    /// Everything that is wrong with the result; None for a complete replay
    pub error: Option<String>,
    /// For a `direct://` target
    pub direct_io: Option<DirectCounts>,
    /// The storage was too slow for the stretch of the recording: a result of its own kind
    pub cannot_keep_up: Option<CannotKeepUp>,
    /// When the engines' clocks started, ns since the Unix epoch (a real replay)
    pub started_at_ns: Option<i64>,
}

/// The whole report.
#[derive(Debug, Clone, Default, Serialize, PartialEq)]
pub struct Report {
    /// Everything was done and nothing failed. If false, this is not a valid result: see `error`.
    pub complete: bool,
    pub error: Option<String>,
    /// Why this client was the limit and not the storage, if it was. Then this is not a storage result either.
    pub client_limited: Option<String>,
    /// How reads and writes were done, for a `direct://` target
    pub direct_io: Option<DirectCounts>,
    /// Only with `--recorded-duration`
    pub stretch: Option<StretchReport>,
    pub engines: Vec<EngineReport>,
    pub overall: EngineReport,
    /// For each measure, the engine where it is worst: a mean over many engines can hide one that is far behind
    pub worst: Vec<Worst>,
    /// Failed operations of the whole replay, the warm-up included
    pub failures_total: u64,
    /// The measured time has a set end (`--duration`), so operations after it are not started by intention
    pub has_set_end: bool,
    /// Rows of the trace that were not GET, PUT or DELETE and were skipped
    pub skipped_rows: u64,
    /// Operations planned for all engines
    pub planned_ops: u64,
    /// Operations that were never started (issuing stopped, or the replay failed)
    pub not_started_ops: u64,
    /// A replay on several hosts: each host's part (see `super::multi`)
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub hosts: Vec<HostReport>,
    /// For each measure, the host where it is worst
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub worst_hosts: Vec<WorstHost>,
    /// Returns that landed on another node
    #[serde(skip_serializing_if = "Option::is_none")]
    pub moved: Option<MovedReport>,
    /// One engine on several GPUs
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gpus: Option<GpuReport>,
    /// Always: GPUs per engine, the ranks that store the cache (None: every GPU) and parts per object. With more than one
    /// part, the counts of reads, writes and failures are of parts.
    pub gpus_per_engine: u32,
    pub store_ranks: Option<u32>,
    pub parts_per_object: u32,
    /// GPU time saved, output tokens per second and the estimated time to the first token
    #[serde(skip_serializing_if = "Option::is_none")]
    pub score: Option<super::score::ScoreReport>,
}

/// One engine on several GPUs (see `Trace::split_for_gpus`).
#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct GpuReport {
    pub gpus_per_engine: u32,
    /// Parts of each object: the recorded size divided by this, rounded up to 4 KiB, the last part taking the rest
    /// (the same bytes on every target). 1 when the cache is stored once.
    pub parts_per_object: u32,
    /// Measured loads: how far apart the GPUs' first starts and last ends are (ns)
    pub read_start_spread: Dist,
    pub read_end_spread: Dist,
    /// Writes (each recorded write is one part per GPU): the same
    pub write_start_spread: Dist,
    pub write_end_spread: Dist,
    /// For each GPU, the share of the measured loads it finished last
    pub last_to_finish: Vec<f64>,
    /// For each engine, the GPU that finished last most often, and how often (share of its loads)
    pub slowest: Vec<SlowestGpu>,
    /// The most reads in flight at once: of one GPU, and of one engine
    pub most_reads_per_gpu: u64,
    pub most_reads_per_engine: u64,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct SlowestGpu {
    pub engine: u32,
    pub gpu: u32,
    pub share: f64,
}

/// Returns that landed on another node (see `super::moved`).
#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct MovedReport {
    pub share: f64,
    pub seed: u64,
    pub storage: super::moved::MovedStorage,
    pub recompute_tokens_per_sec: Option<f64>,
    pub recompute_source: Option<String>,
    pub kv_bytes_per_token: Option<u64>,
    /// Measured loads that moved; every count below covers these loads
    pub loads: u64,
    /// Per-node storage: the reads the home node did not do, their bytes, and the time recomputed instead
    pub reads_not_issued: u64,
    pub bytes_not_read: u64,
    /// The time the engines stalled to recompute them (bytes / bytes per token / tokens per second)
    pub recompute_ns: i64,
    /// How much longer those loads took than their recompute: waits for earlier operations on their objects
    pub recompute_wait_ns: i64,
    /// Per-node storage: what the receiving nodes wrote of the moved requests (never read again)
    pub extra_writes: u64,
    pub extra_write_bytes: u64,
    /// Per-node storage: the same writes done by the home engine too, only so that its later loads find their objects.
    /// In a real system they would exist only on the receiving node, and the home node's later loads would partly
    /// recompute: these are not real traffic, and the replay understates the cost of moved sessions.
    pub home_writes_kept: u64,
    pub home_write_bytes_kept: u64,
    /// Of those, how many failed: not failures of the real traffic, and not in `failures_total`
    pub home_writes_kept_failed: u64,
    /// The recompute time avoided, less the load time, as a share of the recompute time, over the measured loads; a
    /// load recomputed on another node saves nothing. Without the moved loads, for comparison. Only with a recompute
    /// speed and bytes per token.
    pub gpu_time_saved: Option<f64>,
    pub gpu_time_saved_without_moves: Option<f64>,
}

/// One host's part of a replay on several hosts.
#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct HostReport {
    pub agent: String,
    pub first_engine: u32,
    pub last_engine: u32,
    /// How much later than the first host its engines' clocks started, on the controller's clock. This shows how exactly
    /// each host kept the start it was given; that the hosts' clocks agree is known only to within the uncertainty below.
    pub start_offset_ns: i64,
    /// How far the host's clock is ahead of the controller's, as measured before the start
    pub clock_offset_ns: Option<i64>,
    /// The uncertainty of that measurement: half the round trip of the best of several probes
    pub clock_uncertainty_ns: Option<i64>,
    /// Its engines together
    pub overall: EngineReport,
    pub client_limited: Option<String>,
    pub error: Option<String>,
    pub direct_io: Option<DirectCounts>,
}

/// The host with the worst value of one measure.
#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct WorstHost {
    pub measure: &'static str,
    pub agent: String,
    pub value: f64,
    pub unit: &'static str,
}

/// Compute the report from what the engines did.
pub fn build_report(
    runs: &[EngineRun],
    settings: &ReportSettings,
    skipped_rows: u64,
    ending: Ending,
) -> Report {
    // Guests (the receiving nodes of moved requests) come after the engines; they are not engines of their own.
    let split = runs.partition_point(|r| r.guest_of.is_none());
    if runs[split..].iter().any(|r| r.guest_of.is_none()) {
        return Report {
            error: Some(
                "the report needs the guests (receiving nodes) after the engines".to_string(),
            ),
            ..Report::default()
        };
    }
    let (homes, guests) = runs.split_at(split);
    let real = real_traffic(runs, settings);
    let real_homes = &real[..homes.len()];
    let mut engines: Vec<EngineReport> = real_homes
        .iter()
        .map(|r| engine_report(std::slice::from_ref(r), settings, Some(r)))
        .collect();
    engines.sort_by_key(|e| e.engine);
    let overall = engine_report(&real, settings, None);
    let planned: u64 = runs.iter().map(|r| r.planned_ops).sum();
    let started: u64 = runs.iter().map(|r| r.ops.len() as u64).sum();
    // Failures of the real traffic only: a failed write kept for consistency has its own line.
    let failures = real.iter().flat_map(|r| &r.ops);
    let client_limited = client_limited(&engines, &overall);
    let keeps_up = ending.cannot_keep_up.is_none();
    let measured = engines_measured(homes, settings);
    let score = settings.score.as_ref().map(|s| {
        let broken = ending
            .cannot_keep_up
            .as_ref()
            .map(|c| format!("the replay could not keep up ({c})"))
            .or(ending
                .error
                .as_ref()
                .map(|e| format!("the replay ended with an error ({e})")));
        super::score::score_report(
            s,
            homes,
            settings,
            &measured,
            &op_window(homes, settings),
            super::score::Schedule {
                broken,
                client_limited: client_limited.clone(),
            },
        )
    });
    Report {
        complete: ending.error.is_none() && keeps_up,
        error: ending
            .error
            .or(ending.cannot_keep_up.map(|e| e.to_string())),
        stretch: settings
            .stretch
            .map(|s| stretch_report(homes, &s, !keeps_up)),
        direct_io: ending.direct_io,
        client_limited,
        worst: worst(&engines),
        failures_total: failures.filter(|o| o.error.is_some()).count() as u64,
        has_set_end: settings.duration_ns.is_some() || settings.stretch.is_some(),
        engines,
        overall,
        skipped_rows,
        planned_ops: planned,
        not_started_ops: planned.saturating_sub(started),
        hosts: Vec::new(),
        worst_hosts: Vec::new(),
        moved: settings
            .moved
            .as_ref()
            .map(|m| moved_report(m, homes, guests, &measured)),
        gpus: (settings.parts_per_object > 1).then(|| gpu_report(settings, real_homes, &measured)),
        score,
        gpus_per_engine: settings.gpus_per_engine,
        store_ranks: settings.store_ranks,
        parts_per_object: settings.parts_per_object,
    }
}

/// The real traffic of `runs`, in the same order: on per-node storage, the home writes of moved requests are kept only
/// for consistency (a real home node would not have them), so they are left out; the receiving nodes' writes are real.
/// A guest (receiving node) is measured in its home engine's window.
pub fn real_traffic(runs: &[EngineRun], settings: &ReportSettings) -> Vec<EngineRun> {
    let per_node = settings
        .moved
        .as_ref()
        .is_some_and(|m| m.storage == super::moved::MovedStorage::PerNode);
    runs.iter()
        .map(|r| match r.guest_of {
            None if per_node => EngineRun {
                ops: r.ops.iter().filter(|o| !o.of_moved).cloned().collect(),
                ..r.clone()
            },
            None => r.clone(),
            Some(h) => {
                let home = runs.iter().find(|x| x.guest_of.is_none() && x.engine == h);
                EngineRun {
                    stretch_begin_ns: home.and_then(|h| h.stretch_begin_ns),
                    stretch_end_ns: home.and_then(|h| h.stretch_end_ns),
                    stopped_at_ns: home.and_then(|h| h.stopped_at_ns).or(r.stopped_at_ns),
                    ..r.clone()
                }
            }
        })
        .collect()
}

/// How the GPUs of each engine kept together.
fn gpu_report(
    settings: &ReportSettings,
    runs: &[EngineRun],
    measured: &std::collections::HashSet<(u32, u32)>,
) -> GpuReport {
    use std::collections::BTreeMap;
    let g = settings.parts_per_object as usize;
    // (first start, last end) per GPU, of each group of parts
    type Spans = BTreeMap<(u32, u64), Vec<(i64, i64)>>;
    let mut reads: Spans = BTreeMap::new();
    let mut writes: Spans = BTreeMap::new();
    for o in runs.iter().flat_map(|r| &r.ops) {
        let (map, key) = match o.kind {
            OpKind::Read if measured.contains(&(o.engine, o.load)) => {
                (&mut reads, (o.engine, u64::from(o.load)))
            }
            OpKind::Write if measured.contains(&(o.engine, o.load)) => {
                (&mut writes, (o.engine, o.idx))
            }
            _ => continue,
        };
        let spans = map
            .entry(key)
            .or_insert_with(|| vec![(i64::MAX, i64::MIN); g]);
        let s = &mut spans[usize::from(o.gpu)];
        *s = (s.0.min(o.start_ns), s.1.max(o.end_ns));
    }
    let spread = |map: &Spans| -> (Dist, Dist) {
        let complete = map.values().filter(|s| s.iter().all(|x| x.0 != i64::MAX));
        let (starts, ends): (Vec<i64>, Vec<i64>) = complete
            .map(|s| {
                let first = s.iter().map(|x| x.0);
                let last = s.iter().map(|x| x.1);
                (
                    first.clone().max().unwrap_or(0) - first.min().unwrap_or(0),
                    last.clone().max().unwrap_or(0) - last.min().unwrap_or(0),
                )
            })
            .unzip();
        (Dist::of(starts), Dist::of(ends))
    };
    let (read_start_spread, read_end_spread) = spread(&reads);
    let (write_start_spread, write_end_spread) = spread(&writes);
    // Which GPU finished each load last (the first of equals)
    let mut last = vec![0u64; g];
    let mut per_engine: BTreeMap<u32, Vec<u64>> = BTreeMap::new();
    for ((engine, _), s) in reads
        .iter()
        .filter(|(_, s)| s.iter().all(|x| x.0 != i64::MAX))
    {
        let gpu = (0..g)
            .max_by_key(|&k| (s[k].1, std::cmp::Reverse(k)))
            .unwrap_or(0);
        last[gpu] += 1;
        per_engine.entry(*engine).or_insert_with(|| vec![0; g])[gpu] += 1;
    }
    let loads = last.iter().sum::<u64>().max(1) as f64;
    let slowest = per_engine
        .into_iter()
        .map(|(engine, counts)| {
            let (gpu, n) = counts
                .iter()
                .enumerate()
                .max_by_key(|(k, n)| (**n, std::cmp::Reverse(*k)))
                .unwrap();
            SlowestGpu {
                engine,
                gpu: gpu as u32,
                share: *n as f64 / counts.iter().sum::<u64>().max(1) as f64,
            }
        })
        .collect();
    let in_flight = |filter: &dyn Fn(&OpRecord) -> bool| -> u64 {
        runs.iter()
            .map(|r| {
                let ops = r.ops.iter().filter(|o| o.kind == OpKind::Read && filter(o));
                most_at_once(ops.map(|o| (o.start_ns, o.end_ns)), i64::MIN, i64::MAX)
            })
            .max()
            .unwrap_or(0)
    };
    let most_reads_per_engine = in_flight(&|_| true);
    let most_reads_per_gpu = (0..g as u8)
        .map(|k| in_flight(&|o| o.gpu == k))
        .max()
        .unwrap_or(0);
    GpuReport {
        gpus_per_engine: settings.gpus_per_engine,
        parts_per_object: settings.parts_per_object,
        read_start_spread,
        read_end_spread,
        write_start_spread,
        write_end_spread,
        last_to_finish: last.iter().map(|n| *n as f64 / loads).collect(),
        slowest,
        most_reads_per_gpu,
        most_reads_per_engine,
    }
}

/// The loads that are measured, as (engine, load number).
fn engines_measured(
    runs: &[EngineRun],
    settings: &ReportSettings,
) -> std::collections::HashSet<(u32, u32)> {
    runs.iter()
        .flat_map(|r| {
            let e = engine_report(std::slice::from_ref(r), settings, Some(r));
            e.measured_loads
                .into_iter()
                .map(move |l| (r.engine, l.load))
        })
        .collect()
}

fn moved_report(
    m: &super::moved::MovedSettings,
    runs: &[EngineRun],
    guests: &[EngineRun],
    measured: &std::collections::HashSet<(u32, u32)>,
) -> MovedReport {
    use super::moved::MovedStorage;
    let per_node = m.storage == MovedStorage::PerNode;
    // Everything below covers the same loads: the moved loads that were measured.
    let moved: Vec<&LoadRecord> = runs
        .iter()
        .flat_map(|r| &r.loads)
        .filter(|l| l.moved && measured.contains(&(l.engine, l.number)))
        .collect();
    let of_measured = |engine: u32, load: u32| measured.contains(&(engine, load));
    let ok_write = |o: &&OpRecord| o.kind == OpKind::Write && o.error.is_none();
    // The receiving nodes' writes of the measured moved requests, and the same writes kept at home
    let extra: Vec<&OpRecord> = guests
        .iter()
        .flat_map(|g| {
            g.ops
                .iter()
                .filter(move |o| g.guest_of.is_some_and(|h| of_measured(h, o.load)))
        })
        .filter(ok_write)
        .collect();
    let kept: Vec<&OpRecord> = runs
        .iter()
        .flat_map(|r| {
            r.ops
                .iter()
                .filter(|o| o.of_moved && of_measured(r.engine, o.load))
        })
        .filter(ok_write)
        .collect();
    let recompute_ns: i64 = if per_node {
        moved.iter().map(|l| l.recompute_ns).sum()
    } else {
        0
    };
    // GPU time saved over the measured loads: the recompute time avoided, less the load time; a load recomputed on
    // another node stalls its engine for its recompute time and saves nothing.
    let saved = |with_moved: bool| -> Option<f64> {
        let ns_per_byte = m.ns_per_byte()?;
        let (mut avoided, mut all) = (0.0, 0.0);
        for l in runs.iter().flat_map(|r| &r.loads) {
            let Some(end) = l.end_ns else { continue };
            if !measured.contains(&(l.engine, l.number)) || (l.moved && !with_moved) {
                continue;
            }
            let recompute = l.bytes as f64 * ns_per_byte;
            let cost = if l.moved && per_node {
                l.recompute_ns as f64
            } else {
                (end - l.start_ns) as f64
            };
            avoided += recompute - cost;
            all += recompute;
        }
        (all > 0.0).then(|| avoided / all)
    };
    MovedReport {
        share: m.rule.share,
        seed: m.rule.seed,
        storage: m.storage,
        recompute_tokens_per_sec: m.recompute_tokens_per_sec,
        recompute_source: m.recompute_source.clone(),
        kv_bytes_per_token: m.kv_bytes_per_token,
        loads: moved.len() as u64,
        reads_not_issued: if per_node {
            moved.iter().map(|l| u64::from(l.reads)).sum()
        } else {
            0
        },
        bytes_not_read: if per_node {
            moved.iter().map(|l| l.bytes).sum()
        } else {
            0
        },
        recompute_ns,
        recompute_wait_ns: if per_node {
            moved
                .iter()
                .filter_map(|l| l.end_ns.map(|e| (e - l.start_ns - l.recompute_ns).max(0)))
                .sum()
        } else {
            0
        },
        extra_writes: extra.len() as u64,
        extra_write_bytes: extra.iter().map(|o| o.bytes).sum(),
        home_writes_kept: if per_node { kept.len() as u64 } else { 0 },
        home_write_bytes_kept: if per_node {
            kept.iter().map(|o| o.bytes).sum()
        } else {
            0
        },
        home_writes_kept_failed: if per_node {
            runs.iter()
                .flat_map(|r| &r.ops)
                .filter(|o| o.of_moved && o.kind == OpKind::Write && o.error.is_some())
                .count() as u64
        } else {
            0
        },
        gpu_time_saved: saved(true),
        gpu_time_saved_without_moves: saved(false),
    }
}

/// Was the client the limit, for all engines together or for any one of them? One engine that waits for its client has no valid
/// result either, however many others there are to hide it.
pub(crate) fn client_limited(engines: &[EngineReport], overall: &EngineReport) -> Option<String> {
    let limited: Vec<(&EngineReport, String)> = engines
        .iter()
        .filter_map(|e| e.started_late.client_limited(&e.counts).map(|why| (e, why)))
        .collect();
    let worst = limited
        .iter()
        .max_by(|a, b| a.0.started_late.share.total_cmp(&b.0.started_late.share));
    let all = overall.started_late.client_limited(&overall.counts);
    let one = worst.map(|(e, why)| {
        format!(
            "{} of {} engines, the worst is engine {:04}: {why}",
            limited.len(),
            engines.len(),
            e.engine.unwrap_or(0)
        )
    });
    match (all, one) {
        (all, _) if engines.len() < 2 => all,
        (Some(all), Some(one)) => Some(format!("{all} ({one})")),
        (all, one) => all.or(one),
    }
}

fn stretch_report(runs: &[EngineRun], s: &Stretch, cannot_keep_up: bool) -> StretchReport {
    // The moment until which any engine was measured.
    let measured_until = runs
        .iter()
        .map(|r| r.stretch_end_ns.or(r.stopped_at_ns).unwrap_or(r.end_ns))
        .max()
        .unwrap_or(0);
    let mut out: Vec<(i64, u32)> = runs
        .iter()
        .filter_map(|r| r.trace_ended_at().map(|at| (at, r.engine)))
        .filter(|(at, _)| *at < measured_until)
        .collect();
    out.sort_unstable();
    StretchReport {
        warmup_ns: s.warmup_ns,
        length_ns: s.length_ns,
        max_slowdown: s.max_slowdown,
        cannot_keep_up,
        full_load: out.is_empty(),
        ran_out: out.len() as u64,
        first_ran_out_engine: out.first().map(|o| o.1),
        first_ran_out_ns: out.first().map(|o| o.0),
    }
}

/// The engine with the largest value of each measure (the first one of equals).
pub(crate) fn worst(engines: &[EngineReport]) -> Vec<Worst> {
    type Measure = (&'static str, &'static str, fn(&EngineReport) -> Option<f64>);
    let measures: [Measure; 7] = [
        ("load time p99", "ms", |e| to_ms(e.loads.all.p99_ns)),
        ("load time max", "ms", |e| to_ms(e.loads.all.max_ns)),
        ("share loading", "%", |e| e.share_loading.map(|s| s * 100.0)),
        ("schedule slip at the end", "ms", |e| {
            to_ms(e.slip.at_end_ns)
        }),
        ("schedule slip, largest", "ms", |e| to_ms(e.slip.largest_ns)),
        ("write backlog, largest", "MiB", |e| {
            Some(e.backlog.largest_bytes as f64 / MIB)
        }),
        ("start delay of reads p99", "ms", |e| {
            to_ms(e.start_delay.read.p99_ns)
        }),
    ];
    measures
        .iter()
        .filter_map(|(measure, unit, of)| {
            let mut best: Option<(u32, f64)> = None;
            for e in engines {
                if let Some(v) = of(e) {
                    if best.is_none_or(|(_, b)| v > b) {
                        best = Some((e.engine.unwrap_or(0), v));
                    }
                }
            }
            best.map(|(engine, value)| Worst {
                measure,
                engine,
                value,
                unit,
            })
        })
        .collect()
}

const MIB: f64 = 1024.0 * 1024.0;

fn to_ms(ns: Option<i64>) -> Option<f64> {
    ns.map(|v| v as f64 / 1e6)
}

/// The most of these intervals that overlap at one moment of `[from, to)`.
fn most_at_once(intervals: impl Iterator<Item = (i64, i64)>, from: i64, to: i64) -> u64 {
    let mut events: Vec<(i64, i64)> = Vec::new();
    for (a, b) in intervals {
        if a < to && b > from {
            events.push((a.max(from), 1));
            events.push((b, -1));
        }
    }
    // At equal times an end comes before a start: the place was free again.
    events.sort_unstable();
    let (mut now, mut most) = (0i64, 0i64);
    for (_, change) in events {
        now += change;
        most = most.max(now);
    }
    most as u64
}

/// The window of time that is measured: after the warm-up, for the set duration or to the end.
/// Which operations of `runs` are measured, as `engine_report` decides it.
fn op_window(runs: &[EngineRun], settings: &ReportSettings) -> super::score::OpWindow {
    super::score::OpWindow {
        stretch: settings.stretch.map(|s| s.range()),
        from: time_window(runs, settings).0,
        to: settings.nominal_end(),
    }
}

/// The scores of each host: `hosts` are the agents and their first and last engines; `homes` all engines.
pub(crate) fn host_scores(
    homes: &[EngineRun],
    hosts: &[(String, u32, u32)],
    settings: &ReportSettings,
) -> Vec<super::score::HostScore> {
    let Some(s) = &settings.score else {
        return Vec::new();
    };
    let measured = engines_measured(homes, settings);
    let window = op_window(homes, settings);
    hosts
        .iter()
        .map(|(agent, first, last)| {
            let own: Vec<EngineRun> = homes
                .iter()
                .filter(|r| (*first..=*last).contains(&r.engine))
                .cloned()
                .collect();
            super::score::HostScore {
                agent: agent.clone(),
                score: super::score::score_of(&own, s, settings, &measured, &window),
            }
        })
        .collect()
}

fn time_window(runs: &[EngineRun], settings: &ReportSettings) -> (i64, i64) {
    let ws = settings.warmup_ns;
    let nominal_end = settings.nominal_end();
    // It ends at the configured end, also when the last operation before it ended earlier. Only if every engine came to
    // the end of the trace before that does it end there. If the replay was stopped, it ends where it stopped: nothing
    // was measured after that.
    let last_end = runs.iter().map(|r| r.end_ns).max().unwrap_or(0);
    let trace_ended = runs.iter().all(|r| r.ops.len() as u64 == r.planned_ops);
    let stopped_at = runs.iter().filter_map(|r| r.stopped_at_ns).max();
    let we = if let Some(at) = stopped_at {
        nominal_end.min(at)
    } else if trace_ended || settings.duration_ns.is_none() {
        nominal_end.min(last_end)
    } else {
        nominal_end
    };
    (ws, we.max(ws))
}

/// The report of `runs` taken together (one engine, or all).
pub(crate) fn engine_report(
    runs: &[EngineRun],
    settings: &ReportSettings,
    single: Option<&EngineRun>,
) -> EngineReport {
    // The window of each engine. Without a stretch it is the same for all.
    let windows: Vec<(i64, i64)> = match settings.stretch {
        None => vec![time_window(runs, settings); runs.len()],
        Some(_) => runs
            .iter()
            .map(|r| {
                let end = r.stretch_end_ns.or(r.stopped_at_ns).unwrap_or(r.end_ns);
                (r.stretch_begin_ns.unwrap_or(end), end)
            })
            .collect(),
    };
    let ws = windows.iter().map(|w| w.0).min().unwrap_or(0);
    let we = windows.iter().map(|w| w.1).max().unwrap_or(0);
    let nominal_end = settings.nominal_end();
    // What is measured. With a stretch: what was recorded in it, wherever it landed in real time.
    let recorded_in = |t: i64| {
        settings
            .stretch
            .map(|s| s.range())
            .is_some_and(|(from, to)| t >= from && t < to)
    };
    let op_counts = |o: &OpRecord| match settings.stretch {
        Some(_) => recorded_in(o.recorded_ns),
        None => o.start_ns >= ws && o.start_ns < nominal_end,
    };
    let load_counts =
        |run: &EngineRun, l: &LoadRecord, (from, to): (i64, i64)| match settings.stretch {
            Some(_) => recorded_in(l.recorded_start_ns - run.delay_ns),
            None => {
                l.start_ns < to.max(from + 1)
                    && (l.start_ns >= from || l.end_ns.is_none_or(|e| e > from))
            }
        };

    // Loads
    let mut measured_loads = Vec::new();
    let mut all_times = Vec::new();
    let mut large_times = Vec::new();
    let mut incomplete = 0u64;
    let mut under_way = Vec::new();
    let mut slip_largest: Option<i64> = None;
    let mut slip_at_end: Option<i64> = None;
    for (run, &(from, to)) in runs.iter().zip(&windows) {
        let mut at_end: Option<i64> = None;
        for l in &run.loads {
            if load_counts(run, l, (from, to)) {
                measured_loads.push(MeasuredLoad {
                    load: l.number,
                    reads: l.reads,
                    start_ns: l.start_ns,
                    time_ns: l.end_ns.map(|e| e - l.start_ns),
                });
                match l.end_ns {
                    Some(e) => {
                        let t = e - l.start_ns;
                        all_times.push(t);
                        if settings.stretch.is_none() && l.start_ns < from {
                            under_way.push(t);
                        }
                        // Recorded chunks, not parts
                        let chunks = l.reads as usize / settings.parts_per_object.max(1) as usize;
                        if chunks > settings.large_load_reads {
                            large_times.push(t);
                        }
                    }
                    None => incomplete += 1,
                }
            }
            // Slip, over the window in real time. Loads are in order of their start.
            if l.start_ns >= to.max(from + 1) {
                continue;
            }
            // Behind the recording at the window's end: what the last load that began before it says.
            at_end = Some(l.slip_at(to));
            if l.end_ns.is_some_and(|e| e <= from) && l.start_ns < from {
                continue; // over before the window
            }
            // Slip only grows while a load is overdue, so its largest value is at one of these moments.
            let first = l.slip_at(l.start_ns.max(from));
            let last = l.slip_at(l.end_ns.unwrap_or(to).min(to));
            slip_largest = Some(slip_largest.map_or(first.max(last), |m| m.max(first).max(last)));
        }
        // Before the first load of the window the slip is still that of the last one before it.
        if let Some(s) = at_end {
            slip_largest = Some(slip_largest.map_or(s, |m| m.max(s)));
            slip_at_end = Some(slip_at_end.map_or(s, |m: i64| m.max(s)));
        }
    }
    let load_time_sum_ns = all_times.iter().sum();
    let actual_length_ns: i64 = windows.iter().map(|w| w.1 - w.0).sum();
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
        under_way_at_start: Dist::of(under_way),
        incomplete,
    };

    // Share of time loading: union of the load intervals of each engine over the measured time.
    let share_loading = if actual_length_ns > 0 {
        let mut total = 0i64;
        for (run, &(ws, we)) in runs.iter().zip(&windows) {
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
        Some(total as f64 / actual_length_ns as f64)
    } else {
        None
    };

    // Operations that started in the window
    let mut counts = Counts::default();
    let (mut d_read, mut d_write, mut d_delete) = (Vec::new(), Vec::new(), Vec::new());
    let mut d_data = Vec::new();
    let mut late = Late {
        limit_ns: ENGINE_LATE_START_NS,
        ..Late::default()
    };
    for run in runs {
        for o in run.ops.iter().filter(|o| op_counts(o)) {
            let delay = o.start_ns - o.could_start_ns;
            let is_late = u64::from(delay > ENGINE_LATE_START_NS);
            late.count += is_late;
            match o.kind {
                OpKind::Read => {
                    counts.reads += 1;
                    counts.read_bytes += o.bytes;
                    d_read.push(delay);
                    late.reads += is_late;
                }
                OpKind::Write => {
                    counts.writes += 1;
                    counts.write_bytes += o.bytes;
                    d_write.push(delay);
                    late.writes += is_late;
                    late.writes_without_data += u64::from(o.data_wait_ns > ENGINE_LATE_START_NS);
                    late.data_wait_sum_ns += o.data_wait_ns;
                    d_data.push(o.data_wait_ns);
                }
                OpKind::Delete => {
                    counts.deletes += 1;
                    d_delete.push(delay);
                    late.deletes += is_late;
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
        measured_ns: we - ws,
        recorded_length_ns: settings.stretch.map(|s| s.length_ns * runs.len() as i64),
        actual_length_ns,
        load_time_sum_ns,
        measured_loads: if single.is_some() {
            measured_loads
        } else {
            Vec::new()
        },
        loads,
        share_loading,
        slip: Slip {
            at_end_ns: slip_at_end,
            largest_ns: slip_largest,
        },
        backlog: backlog(runs, ws, we, settings.backlog_sample_ns),
        start_delay: StartDelay {
            read: Dist::of(d_read),
            write: Dist::of(d_write),
            delete: Dist::of(d_delete),
            write_data: Dist::of(d_data),
        },
        in_flight: {
            let most = |kind: OpKind, from: fn(&OpRecord) -> i64| {
                let of_kind = runs
                    .iter()
                    .flat_map(|r| &r.ops)
                    .filter(move |o| o.kind == kind);
                most_at_once(of_kind.map(|o| (from(o), o.end_ns)), ws, we)
            };
            InFlight {
                reads: most(OpKind::Read, |o| o.start_ns),
                writes: most(OpKind::Write, |o| o.start_ns),
                reads_possible: most(OpKind::Read, |o| o.could_start_ns),
                writes_possible: most(OpKind::Write, |o| o.could_start_ns),
            }
        },
        started_late: {
            let all = counts.reads + counts.writes + counts.deletes;
            late.share = late.count as f64 / all.max(1) as f64;
            late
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
    format!("{:.2} MiB", bytes as f64 / MIB)
}

fn overs_line(overs: &[Over]) -> String {
    overs
        .iter()
        .map(|o| format!("> {} s: {} ({:.1}%)", o.secs, o.count, o.share * 100.0))
        .collect::<Vec<_>>()
        .join(", ")
}

fn write_section(out: &mut String, title: &str, e: &EngineReport, parts: u32) {
    use std::fmt::Write as _;
    let _ = writeln!(out, "{title}");
    let _ = writeln!(
        out,
        "  measured window: {} to {} ({})",
        ms(e.window_start_ns),
        ms(e.window_end_ns),
        ms(e.measured_ns)
    );
    if let Some(recorded) = e.recorded_length_ns {
        let _ = writeln!(
            out,
            "  stretch:         recorded length {}, actual length {} ({:.3} times)",
            ms(recorded),
            ms(e.actual_length_ns),
            e.actual_length_ns as f64 / recorded as f64
        );
    }
    let _ = writeln!(
        out,
        "  loads in all:    {} loads, {} added up",
        e.loads.all.count,
        ms(e.load_time_sum_ns)
    );
    let _ = writeln!(out, "  load time:       {}", dist_line(&e.loads.all));
    let _ = writeln!(out, "                   {}", overs_line(&e.loads.over_all));
    let _ = writeln!(out, "  large loads:     {}", dist_line(&e.loads.large));
    let _ = writeln!(
        out,
        "                   {}",
        overs_line(&e.loads.over_large)
    );
    if e.loads.under_way_at_start.count > 0 {
        let _ = writeln!(
            out,
            "  of these under way at the window's start: {}, the longest {}",
            e.loads.under_way_at_start.count,
            opt_ms(e.loads.under_way_at_start.max_ns)
        );
    }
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
    let _ = writeln!(
        out,
        "  most in flight:  {} reads, {} writes (possible: {} reads, {} writes)",
        e.in_flight.reads,
        e.in_flight.writes,
        e.in_flight.reads_possible,
        e.in_flight.writes_possible
    );
    let _ = writeln!(
        out,
        "  started late:    {} operations ({:.2}%) more than {} after they could: {} reads, {} writes, {} deletes",
        e.started_late.count,
        e.started_late.share * 100.0,
        ms(e.started_late.limit_ns),
        e.started_late.reads,
        e.started_late.writes,
        e.started_late.deletes
    );
    let _ = writeln!(
        out,
        "  data not ready:  {} writes waited more than {} for their data, the longest {}; all waits added up {}",
        e.started_late.writes_without_data,
        ms(e.started_late.limit_ns),
        opt_ms(e.start_delay.write_data.max_ns),
        ms(e.started_late.data_wait_sum_ns)
    );
    let c = &e.counts;
    if parts > 1 {
        // Every recorded operation is one per part.
        let p = u64::from(parts);
        let _ = writeln!(
            out,
            "  operations:      parts read {} ({}), parts written {} ({}), parts deleted {}, failed parts {}; recorded chunks: {} read, {} written, {} deleted",
            c.reads,
            mib(c.read_bytes),
            c.writes,
            mib(c.write_bytes),
            c.deletes,
            c.failures,
            c.reads / p,
            c.writes / p,
            c.deletes / p
        );
        return;
    }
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
    if let Some(e) = &report.error {
        // Too slow is an answer, if nothing else is wrong. The numbers below are still no measurement.
        if e.starts_with("cannot keep up") {
            let _ = writeln!(out, "CANNOT KEEP UP, NOT A VALID MEASUREMENT: {e}");
        } else {
            let _ = writeln!(out, "NOT A VALID RESULT: {e}");
        }
    }
    if let Some(why) = &report.client_limited {
        let _ = writeln!(out, "LIMITED BY THE CLIENT, NOT A STORAGE RESULT: {why}");
    }
    if let Some(s) = report.stretch.as_ref().filter(|s| !s.full_load) {
        let _ = writeln!(
            out,
            "NOT A FULL LOAD: {} of {} engines came to the end of the trace while another was still being measured, the first (engine {:04}) after {:.1} s",
            s.ran_out,
            report.engines.len(),
            s.first_ran_out_engine.unwrap_or(0),
            s.first_ran_out_ns.unwrap_or(0) as f64 / 1e9
        );
    }
    let _ = writeln!(out, "Engine replay report");
    let _ = writeln!(out, "  engines: {}", report.engines.len());
    let _ = writeln!(
        out,
        "  GPUs per engine: {}, store ranks: {}, parts per object: {}{}",
        report.gpus_per_engine,
        report
            .store_ranks
            .map_or("every GPU".to_string(), |r| r.to_string()),
        report.parts_per_object,
        if report.parts_per_object > 1 {
            " (counts of reads, writes and failures are of parts; chunks are given too)"
        } else {
            ""
        }
    );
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
            "  operations not started: {} of {}{}",
            report.not_started_ops,
            report.planned_ops,
            if report.has_set_end && report.complete {
                " (expected: they come after the set end, --duration)"
            } else {
                ""
            }
        );
    }
    if report.failures_total > 0 {
        let _ = writeln!(
            out,
            "  FAILED operations{} in the whole replay, warm-up included: {}",
            if report.parts_per_object > 1 {
                " (parts)"
            } else {
                ""
            },
            report.failures_total
        );
    }
    let parts = report.parts_per_object;
    write_section(&mut out, "All engines", &report.overall, parts);
    if report.engines.len() > 1 {
        let _ = writeln!(out, "Worst engine for each measure");
        for w in &report.worst {
            let _ = writeln!(
                out,
                "  {}: engine {:04}, {:.3} {}",
                w.measure, w.engine, w.value, w.unit
            );
        }
    }
    if let Some(sc) = &report.score {
        super::score::render(&mut out, sc, report.gpus_per_engine);
    }
    if let Some(m) = &report.moved {
        let pct = |v: Option<f64>| {
            v.map_or("not known (no recompute speed)".to_string(), |v| {
                format!("{:.1} %", v * 100.0)
            })
        };
        let _ = writeln!(
            out,
            "Returns on another node: {:.1} % of the loads (seed {}), {:?} storage: {} measured loads moved",
            m.share * 100.0,
            m.seed,
            m.storage,
            m.loads
        );
        if m.storage == super::moved::MovedStorage::PerNode {
            let _ = writeln!(
                out,
                "  recomputed instead of read: {} reads, {} bytes, {:.3} s of stalled engines (and {:.3} s of waits on earlier operations); the receiving nodes wrote {} objects, {} bytes (extra, real traffic, in the totals)",
                m.reads_not_issued,
                m.bytes_not_read,
                m.recompute_ns as f64 / 1e9,
                m.recompute_wait_ns as f64 / 1e9,
                m.extra_writes,
                m.extra_write_bytes
            );
            let _ = writeln!(
                out,
                "  kept for consistency, NOT real traffic and not in the totals: the home engines also wrote those {} objects, {} bytes, so that their later loads find them (a real home node would not have them and would partly recompute: this replay understates the cost of moved sessions)",
                m.home_writes_kept,
                m.home_write_bytes_kept
            );
            if m.home_writes_kept_failed > 0 {
                let _ = writeln!(
                    out,
                    "  FAILED writes kept for consistency (not in the failures of the real traffic): {}",
                    m.home_writes_kept_failed
                );
            }
        }
        if let (Some(t), Some(b)) = (m.recompute_tokens_per_sec, m.kv_bytes_per_token) {
            let _ = writeln!(
                out,
                "  recompute speed {t} tokens/s at {b} bytes per token ({})",
                m.recompute_source.as_deref().unwrap_or("source not given")
            );
        }
        let _ = writeln!(
            out,
            "  GPU time saved: {} (without the moved loads: {})",
            pct(m.gpu_time_saved),
            pct(m.gpu_time_saved_without_moves)
        );
    }
    if let Some(gp) = &report.gpus {
        let ms = |d: &Dist, p: &str| {
            let v = match p {
                "p50" => d.p50_ns,
                "p99" => d.p99_ns,
                _ => d.max_ns,
            };
            v.map_or("-".to_string(), |v| format!("{:.3}", v as f64 / 1e6))
        };
        let _ = writeln!(
            out,
            "GPUs: {} per engine; every object in {} parts of the recorded size / {}, rounded up to 4 KiB, the same bytes on every target",
            gp.gpus_per_engine, gp.parts_per_object, gp.parts_per_object
        );
        for (what, s, e) in [
            ("loads", &gp.read_start_spread, &gp.read_end_spread),
            ("writes", &gp.write_start_spread, &gp.write_end_spread),
        ] {
            let _ = writeln!(
                out,
                "  {what}: the GPUs began within {} / {} / {} ms and ended within {} / {} / {} ms (p50 / p99 / max)",
                ms(s, "p50"),
                ms(s, "p99"),
                ms(s, "max"),
                ms(e, "p50"),
                ms(e, "p99"),
                ms(e, "max")
            );
        }
        let shares: Vec<String> = gp
            .last_to_finish
            .iter()
            .enumerate()
            .map(|(k, s)| format!("GPU {k} {:.1} %", s * 100.0))
            .collect();
        let _ = writeln!(out, "  finished a load last: {}", shares.join(", "));
        for s in &gp.slowest {
            let _ = writeln!(
                out,
                "  engine {:04}: slowest GPU {} ({:.1} % of its loads)",
                s.engine,
                s.gpu,
                s.share * 100.0
            );
        }
        let _ = writeln!(
            out,
            "  most reads at once: {} on one GPU, {} on one engine",
            gp.most_reads_per_gpu, gp.most_reads_per_engine
        );
    }
    if !report.hosts.is_empty() {
        let _ = writeln!(out, "Hosts: {}", report.hosts.len());
        for h in &report.hosts {
            let _ = writeln!(
                out,
                "  {}: engines {:04} to {:04}, started {:.3} ms after the first, clock {:+.3} ms ± {:.3} ms{}{}",
                h.agent,
                h.first_engine,
                h.last_engine,
                h.start_offset_ns as f64 / 1e6,
                h.clock_offset_ns.unwrap_or(0) as f64 / 1e6,
                h.clock_uncertainty_ns.unwrap_or(0) as f64 / 1e6,
                h.client_limited.as_ref().map_or(String::new(), |c| format!(", LIMITED BY THE CLIENT: {c}")),
                h.error.as_ref().map_or(String::new(), |e| format!(", NOT VALID: {e}")),
            );
        }
        if report.hosts.len() > 1 {
            let _ = writeln!(out, "Worst host for each measure");
            for w in &report.worst_hosts {
                let _ = writeln!(
                    out,
                    "  {}: {}, {:.3} {}",
                    w.measure, w.agent, w.value, w.unit
                );
            }
        }
        for h in &report.hosts {
            write_section(&mut out, &format!("Host {}", h.agent), &h.overall, parts);
        }
    }
    for e in &report.engines {
        write_section(
            &mut out,
            &format!("Engine {:04}", e.engine.unwrap_or(0)),
            e,
            parts,
        );
    }
    out
}

/// Write the report as JSON.
pub fn write_json(report: &Report, out: &mut impl Write) -> Result<()> {
    serde_json::to_writer_pretty(&mut *out, report)?;
    writeln!(out)?;
    out.flush()?;
    Ok(())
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
    out: LogFile,
}

type Buffered = std::io::BufWriter<std::fs::File>;

/// Not behind one `dyn Write`: closing a compressed file writes its last part, and an error there must be seen.
enum LogFile {
    Plain(Buffered),
    Compressed(zstd::stream::write::Encoder<'static, Buffered>),
}

impl LogFile {
    fn writer(&mut self) -> &mut dyn Write {
        match self {
            LogFile::Plain(w) => w,
            LogFile::Compressed(w) => w,
        }
    }
}

impl ReplayLog {
    /// Create the log file and write its header.
    pub fn create(path: &Path) -> Result<Self> {
        let file = std::fs::File::create(path)
            .with_context(|| format!("cannot create replay log {}", path.display()))?;
        let buffered =
            std::io::BufWriter::with_capacity(crate::constants::ENGINE_LOG_BUFFER_BYTES, file);
        let out = if path.extension().is_some_and(|e| e == "zst") {
            LogFile::Compressed(zstd::stream::write::Encoder::new(buffered, 1)?)
        } else {
            LogFile::Plain(buffered)
        };
        let mut log = Self { out };
        writeln!(log.out.writer(), "{LOG_HEADER}")?;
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
            self.out.writer(),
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
    pub fn finish(self) -> Result<()> {
        let mut file = match self.out {
            LogFile::Plain(w) => w,
            LogFile::Compressed(w) => w.finish()?,
        };
        file.flush()?;
        Ok(())
    }
}

/// Write the log of finished runs, in order of start time.
pub fn write_log(runs: &[EngineRun], mut log: ReplayLog) -> Result<()> {
    let mut all: Vec<&OpRecord> = runs.iter().flat_map(|r| r.ops.iter()).collect();
    all.sort_by_key(|o| (o.start_ns, o.engine, o.idx));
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
            stretch: None,
            moved: None,
            gpus_per_engine: 1,
            parts_per_object: 1,
            store_ranks: None,
            score: None,
        }
    }

    fn op(kind: OpKind, due: i64, start: i64, end: i64, bytes: u64) -> OpRecord {
        OpRecord {
            engine: 1,
            idx: 0,
            kind,
            load: 0,
            recorded_ns: start,
            due_ns: due,
            ready_ns: 0,
            could_start_ns: due,
            start_ns: start,
            end_ns: end,
            bytes,
            data_wait_ns: 0,
            error: None,
            guest: false,
            of_moved: false,
            gpu: 0,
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
        let r = build_report(&[run(2)], &st, 0, Ending::default());
        assert_eq!(r.overall.measured_ns, 10 * S);
        // Nothing more to come: there was nothing to measure after 4 s.
        let r = build_report(&[run(1)], &st, 0, Ending::default());
        assert_eq!(r.overall.measured_ns, 4 * S);
        // One engine goes on, so the window of both together goes on.
        let r = build_report(&[run(1), run(2)], &st, 0, Ending::default());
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
        let r = build_report(&[run], &settings(), 0, Ending::default());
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
        let r = build_report(&[run], &st, 0, Ending::default());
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
            recorded_end_ns: rec + S / 4,
            end_ns: end,
            bytes: 0,
            moved: false,
            recompute_ns: 0,
        };
        let run = EngineRun {
            engine: 1,
            loads: vec![
                load(1, 0, 0, Some(S), 4),                   // over when the window begins
                load(2, 2 * S, S, Some(2 * S + S / 4), 200), // 0.25 s, large, slip 1 s
                load(3, 4 * S, 2 * S, Some(7 * S), 3), // 3 s instead of 0.25 s, slip 2 s, then 4.75 s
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
        let r = build_report(&[run], &st, 0, Ending::default());
        let e = &r.overall;
        assert_eq!(e.loads.all.count, 2);
        assert_eq!(e.loads.all.p50_ns, Some(S / 4));
        assert_eq!(e.loads.all.max_ns, Some(3 * S));
        assert_eq!(e.loads.large.count, 1);
        assert_eq!(e.loads.over_all[0].count, 1); // > 0.5 s: the 3 s load
        assert_eq!(e.loads.over_all[2].count, 1); // > 2 s
        assert_eq!(e.loads.under_way_at_start.count, 0);
        assert_eq!(e.slip.largest_ns, Some(4 * S + 3 * S / 4));
        assert_eq!(e.slip.at_end_ns, Some(4 * S + 3 * S / 4));
        // measured 1 s..10 s = 9 s; loading: load 1 inside the window 1 s..1 s (none),
        // load 2 0.25 s, load 3 3 s
        let share = e.share_loading.unwrap();
        assert!((share - 3.25 / 9.0).abs() < 1e-12, "{share}");
        // ops that started before the window (start 100 ns, 300 ns, 1 ns) are not counted
        assert_eq!(e.counts.reads, 0);
    }

    /// One load of `(start, recorded start, recorded end, end)`.
    fn one_load(engine: u32, t: (i64, i64, i64, Option<i64>)) -> EngineRun {
        EngineRun {
            engine,
            loads: vec![LoadRecord {
                engine,
                number: 1,
                reads: 200,
                start_ns: t.0,
                recorded_start_ns: t.1,
                recorded_end_ns: t.2,
                end_ns: t.3,
                bytes: 0,
                moved: false,
                recompute_ns: 0,
            }],
            planned_ops: 1, // more to come: the window ends at its set end
            end_ns: t.3.unwrap_or(0),
            ..Default::default()
        }
    }

    fn window(from: i64, length: i64) -> ReportSettings {
        ReportSettings {
            warmup_ns: from,
            duration_ns: Some(length),
            ..settings()
        }
    }

    /// Very slow storage: one load begins in the warm-up and ends after the window. Nothing starts in the
    /// window, and still the report must not look as if all were well.
    #[test]
    fn a_load_that_spans_the_whole_window_is_reported() {
        // Recorded 2 s .. 3 s; in fact 2 s .. 60 s. The window is 10 s .. 40 s.
        let r = build_report(
            &[one_load(1, (2 * S, 2 * S, 3 * S, Some(60 * S)))],
            &window(10 * S, 30 * S),
            0,
            Ending::default(),
        );
        let e = &r.overall;
        assert_eq!(e.loads.all.count, 1);
        assert_eq!(e.loads.all.max_ns, Some(58 * S));
        assert_eq!(e.loads.large.count, 1);
        assert_eq!(e.loads.over_all[2].count, 1);
        assert_eq!(e.loads.under_way_at_start.max_ns, Some(58 * S));
        assert_eq!(e.share_loading, Some(1.0));
        // At 40 s it should have ended 37 s ago.
        assert_eq!(e.slip.at_end_ns, Some(37 * S));
        assert_eq!(e.slip.largest_ns, Some(37 * S));
        let text = render_text(&r);
        assert!(text.contains("under way at the window's start: 1, the longest 58000.000 ms"));
    }

    #[test]
    fn slip_grows_while_a_load_is_overdue() {
        // Recorded 10 s .. 11 s, started on time, not finished when the window ends at 30 s.
        let late = one_load(1, (10 * S, 10 * S, 11 * S, Some(50 * S)));
        let r = build_report(
            std::slice::from_ref(&late),
            &window(0, 30 * S),
            0,
            Ending::default(),
        );
        assert_eq!(r.overall.slip.at_end_ns, Some(19 * S));
        // The window ends before the load is overdue: no slip yet.
        let r = build_report(
            std::slice::from_ref(&late),
            &window(0, 10 * S + S / 2),
            0,
            Ending::default(),
        );
        assert_eq!(r.overall.slip.at_end_ns, Some(0));
        // Never finished (an error or an interrupt): counted apart, and as late as it was.
        let mut cut = late;
        cut.loads[0].end_ns = None;
        let r = build_report(&[cut], &window(0, 30 * S), 0, Ending::default());
        assert_eq!(r.overall.loads.incomplete, 1);
        assert_eq!(r.overall.slip.at_end_ns, Some(19 * S));
        // Started 3 s late and then faster than recorded: 3 s at most, 2.5 s at the end.
        let fast = one_load(1, (13 * S, 10 * S, 11 * S, Some(13 * S + S / 2)));
        let r = build_report(&[fast], &window(0, 30 * S), 0, Ending::default());
        assert_eq!(r.overall.slip.largest_ns, Some(3 * S));
        assert_eq!(r.overall.slip.at_end_ns, Some(5 * S / 2));
    }

    #[test]
    fn one_engine_far_behind_is_named() {
        let well = |n| one_load(n, (S, S, 2 * S, Some(2 * S)));
        let runs = [well(1), one_load(2, (S, S, 2 * S, Some(9 * S))), well(3)];
        let r = build_report(&runs, &window(0, 30 * S), 0, Ending::default());
        let of = |m: &str| r.worst.iter().find(|w| w.measure == m).unwrap();
        for m in ["load time max", "share loading", "schedule slip at the end"] {
            assert_eq!(of(m).engine, 2, "{m}");
        }
        assert_eq!(of("schedule slip at the end").value, 7000.0);
        assert_eq!(r.overall.slip.at_end_ns, Some(7 * S));
        assert!(render_text(&r).contains("schedule slip at the end: engine 0002, 7000.000 ms"));
    }

    #[test]
    fn the_most_in_flight_at_once_is_counted_by_kind_and_over_all_engines() {
        let reads = |engine| EngineRun {
            engine,
            ops: vec![
                op(OpKind::Read, 0, 0, 10, 1),
                op(OpKind::Read, 5, 5, 15, 1),
                op(OpKind::Read, 15, 15, 20, 1), // starts as the one before ends
                op(OpKind::Write, 0, 0, 20, 1),
            ],
            end_ns: 20,
            ..Default::default()
        };
        let r = build_report(&[reads(1), reads(2)], &settings(), 0, Ending::default());
        let of = |f: &InFlight| (f.reads, f.writes, f.reads_possible, f.writes_possible);
        assert_eq!(of(&r.engines[0].in_flight), (2, 1, 2, 1));
        assert_eq!(of(&r.overall.in_flight), (4, 2, 4, 2));
    }

    /// Four reads could run at once, but the client starts them one after the other. What was in flight alone would
    /// not tell this from an engine that asks for one read at a time.
    #[test]
    fn a_client_that_cannot_keep_up_is_visible() {
        let late = ENGINE_LATE_START_NS + 1;
        let run = EngineRun {
            engine: 1,
            ops: (0..4)
                .map(|i| op(OpKind::Read, 0, i * late, (i + 1) * late, 1))
                .collect(),
            end_ns: 4 * late,
            ..Default::default()
        };
        let r = build_report(&[run], &settings(), 0, Ending::default());
        let f = &r.overall.in_flight;
        assert_eq!((f.reads, f.reads_possible), (1, 4));
        // The first started at once, the other three more than 2 ms after they could.
        let l = &r.overall.started_late;
        assert_eq!((l.limit_ns, l.count, l.share), (2_000_000, 3, 0.75));
        assert!(r.client_limited.is_some());
        assert!(
            render_text(&r).contains("started late:    3 operations (75.00%) more than 2.000 ms")
        );
    }

    /// `all` writes of one engine, of which `late` waited 5 ms for their data.
    fn late_writes(engine: u32, late: usize, all: usize) -> EngineRun {
        let ops = (0..all)
            .map(|i| {
                let wait = if i < late { 5_000_000 } else { 0 };
                let due = i as i64 * 10_000_000;
                OpRecord {
                    data_wait_ns: wait,
                    ..op(OpKind::Write, due, due + wait, due + 9_000_000, 1)
                }
            })
            .collect();
        EngineRun {
            engine,
            ops,
            end_ns: 10 * S,
            ..Default::default()
        }
    }

    fn limited(runs: &[EngineRun]) -> Option<String> {
        build_report(runs, &settings(), 0, Ending::default()).client_limited
    }

    /// In a short run ten late operations may be all there are. More than a tenth says enough, from two up.
    #[test]
    fn a_short_replay_can_be_limited_by_the_client_too() {
        assert!(limited(&[late_writes(1, 8, 12)])
            .unwrap()
            .contains("66.7% of the writes"));
        assert!(limited(&[late_writes(1, 2, 12)]).is_some());
        assert_eq!(limited(&[late_writes(1, 1, 2)]), None, "one says nothing");
        assert_eq!(
            limited(&[late_writes(1, 2, 20)]),
            None,
            "not more than a tenth"
        );
    }

    /// One engine among fifty waits for its client. Of all writes that is 0.4 %, and still its result is worth nothing.
    #[test]
    fn one_engine_that_is_limited_by_the_client_is_enough() {
        let mut runs: Vec<EngineRun> = (1..=50).map(|n| late_writes(n, 0, 1000)).collect();
        runs[6] = late_writes(7, 200, 1000);
        let why = limited(&runs).expect("limited by the client");
        assert!(
            why.starts_with("1 of 50 engines, the worst is engine 0007: 20.0% of the writes"),
            "{why}"
        );
        runs[6] = late_writes(7, 0, 1000);
        assert_eq!(limited(&runs), None);
    }

    /// More than 1 % of the writes start late because their data is not there: that is this client, and no storage result.
    #[test]
    fn a_replay_limited_by_the_client_is_marked() {
        let report = |late| {
            let run = late_writes(1, late, 1000);
            build_report(&[run], &settings(), 0, Ending::default())
        };
        let r = report(11);
        let l = &r.overall.started_late;
        assert_eq!((l.writes, l.writes_without_data), (11, 11));
        assert_eq!(l.data_wait_sum_ns, 55_000_000);
        let why = r.client_limited.clone().expect("limited by the client");
        assert!(
            why.contains("1.1% of the writes") && why.contains("--writes-ahead"),
            "{why}"
        );
        let text = render_text(&r);
        assert!(text.starts_with("LIMITED BY THE CLIENT, NOT A STORAGE RESULT"));
        assert!(text.contains("data not ready:  11 writes waited more than 2.000 ms for their data, the longest 5.000 ms"), "{text}");
        assert!(r.complete, "everything was done");
        // 1 % is not more than 1 %
        assert_eq!(report(10).client_limited, None);
    }

    /// Stopped after 6 s of a window of 60 s: the window ends there, and nobody can take it for a result.
    #[test]
    fn a_stopped_replay_is_not_a_valid_result() {
        let mut run = one_load(1, (S, S, 2 * S, Some(3 * S)));
        run.planned_ops = 9;
        run.stopped_at_ns = Some(6 * S);
        let ending = Ending {
            error: Some("replay stopped: interrupted".into()),
            direct_io: Some(DirectCounts {
                direct_reads: 5,
                ..Default::default()
            }),
            cannot_keep_up: None,
            started_at_ns: None,
        };
        let r = build_report(&[run.clone()], &window(0, 60 * S), 0, ending);
        assert!(!r.complete);
        assert_eq!(r.overall.measured_ns, 6 * S);
        assert_eq!(r.overall.share_loading, Some(2.0 / 6.0));
        let text = render_text(&r);
        assert!(text.starts_with("NOT A VALID RESULT: replay stopped: interrupted\n"));
        assert!(text.contains("operations not started: 9 of 9\n"), "{text}");
        let mut json = Vec::new();
        write_json(&r, &mut json).unwrap();
        let json: serde_json::Value = serde_json::from_slice(&json).unwrap();
        assert_eq!(json["complete"], false);
        assert_eq!(json["error"], "replay stopped: interrupted");
        assert_eq!(json["direct_io"]["direct_reads"], 5);
        // The same engine, not stopped: valid, and the whole window was measured.
        run.stopped_at_ns = None;
        let r = build_report(&[run], &window(0, 60 * S), 0, Ending::default());
        assert!(r.complete && r.error.is_none());
        assert_eq!(r.overall.measured_ns, 60 * S);
        assert!(!render_text(&r).contains("NOT A VALID"));
    }

    /// A full disk: the error shows when the file is closed, also if the last part is still in a buffer then.
    #[test]
    fn closing_a_log_on_a_full_disk_is_an_error() {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("target/test-tmp");
        std::fs::create_dir_all(&dir).unwrap();
        let tmp = tempfile::Builder::new().tempdir_in(dir).unwrap();
        for name in ["log.tsv", "log.tsv.zst"] {
            let path = tmp.path().join(name);
            std::os::unix::fs::symlink("/dev/full", &path).unwrap();
            let mut log = ReplayLog::create(&path).unwrap();
            log.write(&op(OpKind::Read, 1, 2, 3, 4)).unwrap();
            assert!(log.finish().is_err(), "{name}");
        }
    }

    #[test]
    fn failures_in_the_warm_up_are_in_the_total() {
        let run = EngineRun {
            engine: 1,
            ops: vec![OpRecord {
                error: Some("x".into()),
                ..op(OpKind::Read, S, S, 2 * S, 1)
            }],
            end_ns: 2 * S,
            planned_ops: 9,
            ..Default::default()
        };
        let r = build_report(&[run], &window(10 * S, S), 0, Ending::default());
        assert_eq!((r.overall.counts.failures, r.failures_total), (0, 1));
        let text = render_text(&r);
        assert!(text.contains("FAILED operations in the whole replay, warm-up included: 1"));
        assert!(text.contains("operations not started: 8 of 9 (expected"));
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
        let r = build_report(&[run], &settings(), 0, Ending::default());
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
            write_log(
                std::slice::from_ref(&run),
                ReplayLog::create(&path).unwrap(),
            )
            .unwrap();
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
