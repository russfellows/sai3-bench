//! Engine replay on several hosts: each host replays its own share of the engine numbers, and one report is made from what
//! they all did. See "Engine replay on several hosts" in docs/USAGE.md.
//!
//! Everything an engine does depends only on its number and the total number of engines, so the same engines do the same
//! work whatever the number of hosts. The hosts are joined only where the rules of the replay join engines: all of them
//! start together, and with a stretch of the recording all go on until every engine has finished its own, or stop
//! when one is too slow.

use super::direct::DirectCounts;
use super::report::{
    build_report, client_limited, engine_report, worst, Ending, HostReport, Report, ReportSettings,
    WorstHost,
};
use super::virtual_driver::StretchEnds;
use super::{CannotKeepUp, EngineRun};
use crate::constants::{
    ENGINE_HOSTS_CLOCK_PROBES as CLOCK_PROBES, ENGINE_HOSTS_MAX_START_SPREAD_NS,
    ENGINE_HOSTS_RESULT_MAX_PARTS, ENGINE_HOSTS_RESULT_PART_BYTES, ENGINE_HOSTS_START_LEAD_NS,
};
use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::ops::RangeInclusive;
use tokio::sync::{mpsc, watch};

/// The engine numbers (from 1) that host `index` (from 0) of `hosts` replays, out of `total`. Each host has a contiguous
/// share; shares differ by at most one, and the first hosts take the larger ones. A host may have none.
pub fn engine_range(total: u32, hosts: u32, index: u32) -> RangeInclusive<u32> {
    assert!(hosts > 0 && index < hosts, "host {index} of {hosts}");
    let (share, extra) = (total / hosts, total % hosts);
    let first = index * share + index.min(extra) + 1;
    let count = share + u32::from(index < extra);
    first..=first + count - 1
}

/// What the engines of this host tell the others.
#[derive(Debug, Clone, PartialEq)]
pub enum LocalEvent {
    /// Every engine of this host has finished its stretch of the recording
    StretchDone,
    /// This engine went past its limit: all hosts give up
    TooSlow(u32),
    /// The replay of this host failed: all hosts stop
    Failed(String),
    /// How far this host's engines have come
    Progress(super::progress::Progress),
}

/// What the other hosts have said, as one state.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum Remote {
    #[default]
    Nothing,
    /// Every engine on every host has finished its stretch: stop issuing
    AllDone,
    /// An engine somewhere went past its limit
    TooSlow(u32),
    /// Another host failed: stop
    Failed(String),
}

/// How the engines of one host hear from and speak to the others (through the controller).
pub struct HostLink {
    pub to_others: mpsc::UnboundedSender<LocalEvent>,
    pub from_others: watch::Receiver<Remote>,
}

/// How the objects present at each engine's start are written before a replay on several hosts.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Prefill {
    /// They are there already; each host only checks its own engines
    #[default]
    None,
    /// Each host writes its own engines' objects (per-node storage)
    PerHost,
    /// The first host writes all of them (shared storage), the others only check
    OneHost,
}

/// An `engine_replay` stage of a distributed job: the options of `replay --engines` (`engines` is the total over all
/// hosts), the trace, the target, and how the objects present at the start are written.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EngineReplayStage {
    /// The trace, the same file on every host (its checksum is compared before the start)
    pub op_log: std::path::PathBuf,
    /// The target URI; each engine uses `<target>/engine-NNNN/`. Leave it out with `simulate`.
    #[serde(default)]
    pub target: Option<String>,
    #[serde(default)]
    pub prefill: Prefill,
    /// The present list for `prefill` (as for `replay-prefill --present`)
    #[serde(default)]
    pub present: Option<std::path::PathBuf>,
    #[serde(flatten)]
    pub args: super::cli::EngineReplayArgs,
}

/// What one host sends at the end: everything its engines did, and how its part ended.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct HostResult {
    /// The name of the host's agent
    pub agent: String,
    pub first_engine: u32,
    pub last_engine: u32,
    pub runs: Vec<EngineRun>,
    /// Everything that is wrong with this host's part; None if nothing is
    pub error: Option<String>,
    pub direct_io: Option<DirectCounts>,
    pub cannot_keep_up: Option<CannotKeepUp>,
    /// When the engines' clocks started, ns since the Unix epoch, on the clock of the controller (None in a simulation)
    pub started_at_ns: Option<i64>,
    /// How far this host's clock is ahead of the controller's, as measured before the start, and the uncertainty of that
    /// measurement (half the round trip of the best probe). Set by the controller.
    pub clock_offset_ns: Option<i64>,
    pub clock_uncertainty_ns: Option<i64>,
    /// Rows of the trace that were not GET, PUT or DELETE and were skipped
    pub skipped_rows: u64,
}

impl HostResult {
    /// Compact bytes, to be sent in parts.
    pub fn encode(&self) -> Result<Vec<u8>> {
        let raw = postcard::to_allocvec(self).context("cannot encode the result of the host")?;
        zstd::encode_all(raw.as_slice(), RESULT_ZSTD_LEVEL)
            .context("cannot compress the result of the host")
    }

    pub fn decode(bytes: &[u8]) -> Result<Self> {
        let raw = zstd::decode_all(bytes).context("cannot decompress the result of a host")?;
        postcard::from_bytes(&raw).context("cannot decode the result of a host")
    }
}

const RESULT_ZSTD_LEVEL: i32 = 3;

/// The report of a replay on several hosts, from everything every host did: the same report as one host would make
/// for all engines, and each host's part. `problems` are what the controller knows besides (see [`Coordinator::problems`]).
pub fn merge(hosts: Vec<HostResult>, problems: &[String], settings: &ReportSettings) -> Report {
    let skipped_rows = hosts.first().map_or(0, |h| h.skipped_rows);
    let mut hosts = hosts;
    hosts.sort_by_key(|h| h.first_engine);
    let starts = || hosts.iter().filter_map(|h| h.started_at_ns);
    let first_start = starts().min().unwrap_or(0);
    let spread = starts().max().unwrap_or(0) - first_start;
    let mut wrong: Vec<String> = problems.to_vec();
    wrong.extend(
        hosts
            .iter()
            .filter_map(|h| h.error.as_ref().map(|e| format!("{}: {e}", h.agent))),
    );
    if spread > ENGINE_HOSTS_MAX_START_SPREAD_NS {
        wrong.push(format!(
            "the hosts started {:.1} ms apart (at most {:.1} ms)",
            spread as f64 / 1e6,
            ENGINE_HOSTS_MAX_START_SPREAD_NS as f64 / 1e6
        ));
    }
    let direct_io = hosts
        .iter()
        .filter_map(|h| h.direct_io)
        .reduce(|a, b| DirectCounts {
            direct_reads: a.direct_reads + b.direct_reads,
            direct_writes: a.direct_writes + b.direct_writes,
            buffered_reads: a.buffered_reads + b.buffered_reads,
            buffered_writes: a.buffered_writes + b.buffered_writes,
        });
    // The same on any order of the hosts: the lowest engine that was too slow
    let cannot_keep_up = hosts
        .iter()
        .filter_map(|h| h.cannot_keep_up.clone())
        .min_by_key(|c| c.engine());
    // The real traffic of every host, in host order: its engines without the writes kept for consistency, and its
    // guests' writes for engines elsewhere (measured in their home engines' windows).
    let all: Vec<EngineRun> = hosts.iter().flat_map(|h| h.runs.iter().cloned()).collect();
    let mut real = super::report::real_traffic(&all, settings).into_iter();
    let parts: Vec<HostReport> = hosts
        .iter()
        .map(|h| {
            let traffic: Vec<EngineRun> = real.by_ref().take(h.runs.len()).collect();
            let engines: Vec<_> = traffic
                .iter()
                .filter(|r| r.guest_of.is_none())
                .map(|r| engine_report(std::slice::from_ref(r), settings, Some(r)))
                .collect();
            let overall = engine_report(&traffic, settings, None);
            HostReport {
                agent: h.agent.clone(),
                first_engine: h.first_engine,
                last_engine: h.last_engine,
                start_offset_ns: h.started_at_ns.map_or(0, |s| s - first_start),
                clock_offset_ns: h.clock_offset_ns,
                clock_uncertainty_ns: h.clock_uncertainty_ns,
                client_limited: client_limited(&engines, &overall),
                overall,
                error: h.error.clone(),
                direct_io: h.direct_io,
            }
        })
        .collect();
    let mut runs: Vec<EngineRun> = hosts.into_iter().flat_map(|h| h.runs).collect();
    // The guests after the engines, as the report wants them
    runs.sort_by_key(|r| r.guest_of.is_some());
    let ending = Ending {
        error: (!wrong.is_empty()).then(|| wrong.join("; also: ")),
        direct_io,
        cannot_keep_up,
        started_at_ns: None,
    };
    let mut report = build_report(&runs, settings, skipped_rows, ending);
    if let Some(sc) = report.score.as_mut() {
        let hosts: Vec<(String, u32, u32)> = parts
            .iter()
            .map(|h| (h.agent.clone(), h.first_engine, h.last_engine))
            .collect();
        let homes: Vec<EngineRun> = runs
            .iter()
            .filter(|r| r.guest_of.is_none())
            .cloned()
            .collect();
        sc.hosts = super::report::host_scores(&homes, &hosts, settings);
    }
    // The worst host: the measures of the worst engine, over the hosts' totals.
    let totals: Vec<_> = parts
        .iter()
        .enumerate()
        .map(|(i, h)| super::report::EngineReport {
            engine: Some(i as u32),
            ..h.overall.clone()
        })
        .collect();
    report.worst_hosts = worst(&totals)
        .into_iter()
        .map(|w| WorstHost {
            measure: w.measure,
            agent: parts[w.engine as usize].agent.clone(),
            value: w.value,
            unit: w.unit,
        })
        .collect();
    report.hosts = parts;
    report
}

/// What a host checks before its part may start: the trace and the program must be the same everywhere.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct HostIdentity {
    pub agent: String,
    pub trace_sha256: String,
    pub version: String,
    /// The exact build (`crate::constants::BUILD_ID`)
    #[serde(default)]
    pub build: String,
}

/// An error naming every host that differs from the first one, or nothing if all agree.
pub fn check_identical(hosts: &[HostIdentity]) -> Result<()> {
    let Some(first) = hosts.first() else {
        bail!("no host reported its trace and version");
    };
    let mut wrong = Vec::new();
    for h in &hosts[1..] {
        if h.trace_sha256 != first.trace_sha256 {
            wrong.push(format!(
                "{} has another trace (SHA-256 {} instead of {} on {})",
                h.agent, h.trace_sha256, first.trace_sha256, first.agent
            ));
        }
        if h.version != first.version {
            wrong.push(format!(
                "{} runs version {}, {} runs {}",
                h.agent, h.version, first.agent, first.version
            ));
        }
        if h.build != first.build {
            wrong.push(format!(
                "{} runs build {}, {} runs {}",
                h.agent, h.build, first.agent, first.build
            ));
        }
    }
    if wrong.is_empty() {
        Ok(())
    } else {
        bail!(
            "the hosts do not replay the same thing: {}",
            wrong.join("; ")
        )
    }
}

/// SHA-256 of a file, in hex.
pub fn file_sha256(path: &std::path::Path) -> Result<String> {
    use sha2::{Digest, Sha256};
    let mut file =
        std::fs::File::open(path).with_context(|| format!("cannot read {}", path.display()))?;
    let mut hash = Sha256::new();
    std::io::copy(&mut file, &mut hash)
        .with_context(|| format!("cannot read {}", path.display()))?;
    Ok(format!("{:x}", hash.finalize()))
}

/// A message of an agent's engine replay to the controller.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub enum ToController {
    /// Before anything: the trace and program of this host
    Identity(HostIdentity),
    /// The objects of this host's engines are in place (after a prefill, or none was asked for)
    PrefillDone,
    /// Everything is ready; the clock waits for the start
    Prepared,
    /// The first pass of a simulated stretch on this host
    StretchEnds(StretchEnds),
    /// Every engine of this host has finished its stretch
    StretchDone,
    /// An engine of this host went past its limit
    TooSlow(u32),
    /// Part `index` of `count` of the encoded [`HostResult`]
    ResultPart {
        index: u32,
        count: u32,
        bytes: Vec<u8>,
    },
    /// The answer to [`ToAgent::Probe`]: the controller's time it carried, and this host's time when it came
    Echo { sent_ns: i64, host_ns: i64 },
    /// The replay of this host failed
    Failed(String),
    /// How far this host's engines have come (the controller prints it)
    Progress(super::progress::Progress),
}

/// A message of the controller to an agent's engine replay.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub enum ToAgent {
    /// Go on to the next step
    Proceed,
    /// Start the engines' clocks at this time, ns since the Unix epoch on the agent's own clock
    StartAt(i64),
    /// The first passes of a simulated stretch on all hosts together
    Combined(StretchEnds),
    /// Every engine on every host has finished its stretch
    AllDone,
    /// An engine went past its limit; all give up
    TooSlow(u32),
    /// The replay may not go on
    Refused(String),
    /// Answer at once with [`ToController::Echo`]: the controller's time now, to measure the host's clock
    Probe(i64),
    /// A host failed: all stop
    Failed(String),
}

/// Encode a message for the `engine_replay` field of the protocol.
pub fn encode<T: Serialize>(message: &T) -> Vec<u8> {
    postcard::to_allocvec(message).expect("an engine replay message can always be encoded")
}

pub fn decode<'a, T: Deserialize<'a>>(bytes: &'a [u8]) -> Result<T> {
    postcard::from_bytes(bytes).context(
        "an engine replay message that cannot be read: are agent and controller the same version?",
    )
}

/// Who a message of the controller is for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum To {
    All,
    Agent(String),
}

/// The controller's side of an engine replay on several hosts: it answers each step when every host has reached it.
#[derive(Debug, Default)]
pub struct Coordinator {
    expected: usize,
    /// The controller's own build: hosts of another are refused
    build: Option<String>,
    identities: BTreeMap<String, HostIdentity>,
    prefilled: BTreeSet<String>,
    prepared: BTreeSet<String>,
    /// Per host: (offset, uncertainty) of its clock from the best probe so far, and the number of probes answered
    clocks: BTreeMap<String, ((i64, i64), u32)>,
    /// Hosts that failed, and why
    pub failures: BTreeMap<String, String>,
    /// Anything else that makes the replay invalid, said by the controller (a lost host)
    pub problems: Vec<String>,
    ends: BTreeMap<String, StretchEnds>,
    done: BTreeSet<String>,
    too_slow_told: bool,
    parts: BTreeMap<String, Vec<Option<Vec<u8>>>>,
    /// What each host replayed, once all its parts have come
    pub results: BTreeMap<String, HostResult>,
    /// Why the replay was refused, if it was
    pub refused: Option<String>,
}

impl Coordinator {
    pub fn new(hosts: usize) -> Self {
        Self {
            expected: hosts,
            ..Default::default()
        }
    }

    /// The same, refusing every host whose build is not `build` (the controller's own).
    pub fn with_build(hosts: usize, build: &str) -> Self {
        Self {
            build: Some(build.to_string()),
            ..Self::new(hosts)
        }
    }

    /// True once any host has spoken: the job has an engine replay.
    pub fn in_use(&self) -> bool {
        !self.identities.is_empty()
    }

    /// Everything that makes the replay invalid besides what the hosts' results say: a refusal, failed and lost hosts,
    /// results that never came.
    pub fn problems(&self) -> Vec<String> {
        let mut all: Vec<String> = self.refused.iter().cloned().collect();
        all.extend(
            self.failures
                .iter()
                .map(|(a, why)| format!("{a} failed: {why}")),
        );
        all.extend(self.problems.iter().cloned());
        all.extend(
            self.identities
                .keys()
                .filter(|a| !self.results.contains_key(*a))
                .map(|a| format!("no result from {a}")),
        );
        all
    }

    /// Identities of all hosts are in and every clock is measured: on to the next step, or refuse.
    fn identified(&mut self) -> Vec<(To, ToAgent)> {
        let measured = self
            .clocks
            .values()
            .filter(|(_, n)| *n >= CLOCK_PROBES)
            .count();
        if self.identities.len() < self.expected || measured < self.expected {
            return vec![];
        }
        let ids: Vec<HostIdentity> = self.identities.values().cloned().collect();
        match check_identical(&ids) {
            Ok(()) => vec![(To::All, ToAgent::Proceed)],
            Err(e) => {
                self.refused = Some(e.to_string());
                vec![(To::All, ToAgent::Refused(e.to_string()))]
            }
        }
    }

    /// A message of `agent`; `now_ns` is the controller's time. Returns the answers to send.
    pub fn on(
        &mut self,
        agent: &str,
        message: ToController,
        now_ns: i64,
    ) -> Result<Vec<(To, ToAgent)>> {
        let agent = agent.to_string();
        let all = |m: ToAgent| vec![(To::All, m)];
        Ok(match message {
            ToController::Identity(id) => {
                // Another build than the controller's: refused at once, before anything else. An error ends the
                // job without waiting for the host, whose build may not know what to do.
                if let Some(build) = self.build.as_ref().filter(|b| **b != id.build) {
                    let why = format!(
                        "the hosts do not run the controller's build: {agent} runs build {}; the controller runs build {build}",
                        id.build
                    );
                    self.identities.insert(agent.clone(), id);
                    self.refused = Some(why.clone());
                    bail!(why);
                }
                self.identities.insert(agent.clone(), id);
                // Its clock first.
                vec![(To::Agent(agent), ToAgent::Probe(now_ns))]
            }
            ToController::Echo { sent_ns, host_ns } => {
                // The host read its clock somewhere in the round trip: in the middle, give or take half of it.
                let half = (now_ns - sent_ns).max(0) / 2;
                let offset = host_ns - (sent_ns + half);
                let entry = self
                    .clocks
                    .entry(agent.clone())
                    .or_insert(((offset, half), 0));
                if half <= entry.0 .1 {
                    entry.0 = (offset, half);
                }
                entry.1 += 1;
                if entry.1 < CLOCK_PROBES {
                    vec![(To::Agent(agent), ToAgent::Probe(now_ns))]
                } else {
                    self.identified()
                }
            }
            // The controller prints it; the steps do not change.
            ToController::Progress(_) => vec![],
            ToController::Failed(why) => {
                let message = format!("{agent}: {why}");
                match self.failures.entry(agent) {
                    std::collections::btree_map::Entry::Occupied(_) => vec![],
                    std::collections::btree_map::Entry::Vacant(e) => {
                        e.insert(why);
                        all(ToAgent::Failed(message))
                    }
                }
            }
            ToController::PrefillDone => {
                self.prefilled.insert(agent);
                if self.prefilled.len() == self.expected {
                    all(ToAgent::Proceed)
                } else {
                    vec![]
                }
            }
            ToController::Prepared => {
                self.prepared.insert(agent);
                if self.prepared.len() < self.expected {
                    vec![]
                } else {
                    // One moment for all, on each agent's own clock.
                    let start = now_ns + ENGINE_HOSTS_START_LEAD_NS;
                    self.clocks
                        .iter()
                        .map(|(a, ((offset, _), _))| {
                            (To::Agent(a.clone()), ToAgent::StartAt(start + offset))
                        })
                        .collect()
                }
            }
            ToController::StretchEnds(ends) => {
                self.ends.insert(agent, ends);
                if self.ends.len() < self.expected {
                    vec![]
                } else {
                    let all_ends = self
                        .ends
                        .values()
                        .copied()
                        .reduce(StretchEnds::with)
                        .unwrap_or_default();
                    all(ToAgent::Combined(all_ends))
                }
            }
            ToController::StretchDone => {
                self.done.insert(agent);
                if self.done.len() == self.expected {
                    all(ToAgent::AllDone)
                } else {
                    vec![]
                }
            }
            ToController::TooSlow(engine) => {
                if std::mem::replace(&mut self.too_slow_told, true) {
                    vec![]
                } else {
                    all(ToAgent::TooSlow(engine))
                }
            }
            ToController::ResultPart {
                index,
                count,
                bytes,
            } => {
                if count == 0 || count > ENGINE_HOSTS_RESULT_MAX_PARTS {
                    bail!("{agent} announced a result in {count} parts (at most {ENGINE_HOSTS_RESULT_MAX_PARTS})");
                }
                let parts = self
                    .parts
                    .entry(agent.clone())
                    .or_insert_with(|| vec![None; count as usize]);
                if index >= count || parts.len() != count as usize {
                    bail!("{agent} sent part {index} of {count} of its result, which does not fit");
                }
                parts[index as usize] = Some(bytes);
                if parts.iter().all(Option::is_some) {
                    println!(
                        "Engine replay: the result of {agent} came in {count} parts, {} bytes",
                        parts.iter().flatten().map(Vec::len).sum::<usize>()
                    );
                    let bytes: Vec<u8> = self
                        .parts
                        .remove(&agent)
                        .into_iter()
                        .flatten()
                        .flatten()
                        .flatten()
                        .collect();
                    let mut result = HostResult::decode(&bytes)?;
                    // On the controller's clock
                    let clock = self.clocks.get(&agent).map(|c| c.0);
                    let Some((offset, uncertainty)) = clock else {
                        bail!("{agent} sent a result, but its clock was never measured");
                    };
                    result.started_at_ns = result.started_at_ns.map(|s| s - offset);
                    result.clock_offset_ns = Some(offset);
                    result.clock_uncertainty_ns = Some(uncertainty);
                    self.results.insert(agent, result);
                }
                vec![]
            }
        })
    }
}

/// The parts in which a host's result is sent: each fits easily into one message of the protocol.
pub fn result_parts(result: &HostResult) -> Result<Vec<ToController>> {
    let bytes = result.encode()?;
    let chunks: Vec<&[u8]> = bytes.chunks(ENGINE_HOSTS_RESULT_PART_BYTES).collect();
    let count = chunks.len().max(1) as u32;
    if chunks.is_empty() {
        return Ok(vec![ToController::ResultPart {
            index: 0,
            count,
            bytes: Vec::new(),
        }]);
    }
    Ok(chunks
        .into_iter()
        .enumerate()
        .map(|(i, c)| ToController::ResultPart {
            index: i as u32,
            count,
            bytes: c.to_vec(),
        })
        .collect())
}

/// The time on this host's clock, ns since the Unix epoch. A test can shift it with `SAI3_AGENT_CLOCK_SKEW_MS`, as the
/// timestamps an agent sends are shifted.
pub fn host_clock_ns() -> i64 {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("a clock after 1970")
        .as_nanos() as i64;
    let skew_ms = std::env::var("SAI3_AGENT_CLOCK_SKEW_MS")
        .ok()
        .and_then(|v| v.parse::<i64>().ok());
    now + skew_ms.unwrap_or(0) * 1_000_000
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Four minutes: a load of three reads every 3 s, each load writing a new object that a later load deletes.
    pub(crate) fn example_trace() -> String {
        let at = |ns: i64| {
            let base = chrono::DateTime::parse_from_rfc3339("2030-01-01T00:00:00Z").unwrap();
            (base + chrono::Duration::nanoseconds(ns))
                .to_rfc3339_opts(chrono::SecondsFormat::Nanos, true)
        };
        let mut text = String::from(
            "idx\tthread\top\tclient_id\tn_objects\tbytes\tendpoint\tfile\terror\tstart\tfirst_byte\tend\tduration_ns\n",
        );
        let mut row =
            |op: &str, thread: u32, object: String, start: i64, length: i64, bytes: u64| {
                let i = text.lines().count() - 1;
                text.push_str(&format!(
                    "{i}\t{thread}\t{op}\tc\t1\t{bytes}\tfile://\t{object}\t\t{}\t\t{}\t{length}\n",
                    at(start),
                    at(start + length)
                ));
            };
        const SECOND: i64 = 1_000_000_000;
        for load in 1..=80u32 {
            let t = i64::from(load) * 3 * SECOND;
            for k in 0..3 {
                row(
                    "GET",
                    load,
                    format!("chunk-{:04}", (load + k) % 7),
                    t + i64::from(k) * 1_000_000,
                    200_000_000 + i64::from(load % 5) * 30_000_000,
                    4096,
                );
            }
            row(
                "PUT",
                0,
                format!("new-{load:04}"),
                t + SECOND,
                50_000_000,
                4096,
            );
            if load > 2 {
                row(
                    "DELETE",
                    0,
                    format!("new-{:04}", load - 2),
                    t + 2 * SECOND,
                    1_000_000,
                    0,
                );
            }
        }
        text
    }

    #[test]
    fn every_engine_is_on_exactly_one_host_in_order() {
        for total in [1u32, 2, 7, 16, 72] {
            for hosts in 1..=20u32 {
                let ranges: Vec<_> = (0..hosts).map(|i| engine_range(total, hosts, i)).collect();
                let all: Vec<u32> = ranges.iter().flat_map(|r| r.clone()).collect();
                assert_eq!(all, (1..=total).collect::<Vec<_>>(), "{total} on {hosts}");
                let sizes: Vec<usize> = ranges.iter().map(|r| r.clone().count()).collect();
                let (most, least) = (*sizes.iter().max().unwrap(), *sizes.iter().min().unwrap());
                assert!(most - least <= 1, "{total} on {hosts}: {sizes:?}");
                assert!(sizes.windows(2).all(|w| w[0] >= w[1]), "{sizes:?}");
            }
        }
        assert_eq!(engine_range(16, 4, 1), 5..=8);
    }

    /// The engines of `p` on `hosts` hosts, as the controller joins them: the report (without the hosts' parts) and
    /// everything the engines did.
    fn on_hosts(
        p: &super::super::cli::Prepared,
        args: &super::super::cli::EngineReplayArgs,
        hosts: u32,
    ) -> (Report, Vec<EngineRun>) {
        use super::super::cli::{run_engines, Hosts};
        use super::super::virtual_driver::StretchEnds;
        let total = p.setups.len() as u32;
        let link = || {
            let (tx, _) = mpsc::unbounded_channel();
            let (_, rx) = watch::channel(Remote::Nothing);
            let (_, interrupt) = watch::channel(false);
            (
                HostLink {
                    to_others: tx,
                    from_others: rx,
                },
                interrupt,
            )
        };
        // First passes of all hosts, then the second with all of them together.
        let ends = (0..hosts)
            .map(|i| {
                let mine = std::cell::Cell::new(StretchEnds::default());
                let probe = |e: StretchEnds| {
                    mine.set(e);
                    anyhow::bail!("first pass only")
                };
                let (link, interrupt) = link();
                let several = Hosts::Several {
                    link,
                    combine: &probe,
                    interrupt,
                    start: Box::new(|| Ok(0)),
                };
                let _ = run_engines(p, engine_range(total, hosts, i), None, args, several);
                mine.get()
            })
            .reduce(StretchEnds::with)
            .unwrap();
        let results: Vec<HostResult> = (0..hosts)
            .map(|i| {
                let range = engine_range(total, hosts, i);
                let all = |_: StretchEnds| Ok(ends);
                let (link, interrupt) = link();
                let several = Hosts::Several {
                    link,
                    combine: &all,
                    interrupt,
                    start: Box::new(|| Ok(0)),
                };
                let (runs, ending, _) = run_engines(p, range.clone(), None, args, several).unwrap();
                HostResult {
                    agent: format!("host-{i}"),
                    first_engine: *range.start(),
                    last_engine: *range.end(),
                    runs,
                    error: ending.error,
                    direct_io: ending.direct_io,
                    cannot_keep_up: ending.cannot_keep_up,
                    started_at_ns: None,
                    skipped_rows: 0,
                    clock_offset_ns: None,
                    clock_uncertainty_ns: None,
                }
            })
            .collect();
        let mut runs: Vec<EngineRun> = results.iter().flat_map(|h| h.runs.clone()).collect();
        runs.sort_by_key(|r| (r.guest_of.is_some(), r.engine));
        let mut report = merge(results, &[], &p.settings);
        report.hosts.clear();
        report.worst_hosts.clear();
        (report, runs)
    }

    fn example_args(stretch: bool) -> super::super::cli::EngineReplayArgs {
        super::super::cli::EngineReplayArgs {
            engines: Some(16),
            simulate: Some("recorded".into()),
            start_from: Some(std::time::Duration::from_secs(0)),
            start_to: Some(std::time::Duration::from_secs(60)),
            recorded_duration: stretch.then(|| std::time::Duration::from_secs(20)),
            ..Default::default()
        }
    }

    fn prepared(
        args: &super::super::cli::EngineReplayArgs,
    ) -> (tempfile::TempDir, super::super::cli::Prepared) {
        let dir = tempfile::tempdir().unwrap();
        let trace = dir.path().join("t.tsv");
        std::fs::write(&trace, example_trace()).unwrap();
        let p = super::super::cli::prepare(&trace, false, false, false, args)
            .unwrap()
            .unwrap();
        (dir, p)
    }

    /// The same engines on 1, 2 and 4 hosts: the same work, the same report.
    #[test]
    fn the_number_of_hosts_changes_nothing() {
        for stretch in [false, true] {
            let args = example_args(stretch);
            let (_dir, p) = prepared(&args);
            let (one, _) = on_hosts(&p, &args, 1);
            assert!(one.planned_ops > 0 && one.engines.len() == 16);
            assert_eq!(on_hosts(&p, &args, 2).0, one, "2 hosts, stretch {stretch}");
            assert_eq!(on_hosts(&p, &args, 4).0, one, "4 hosts, stretch {stretch}");
        }
    }

    /// Test 7: returns that land on another node are the same loads on any number of hosts. On storage of each node,
    /// the reads drop by exactly the moved loads, each of which takes its recompute time, and the receiving nodes write
    /// what those requests wrote; on shared storage nothing changes but the count.
    #[test]
    fn returns_on_another_node() {
        use super::super::moved::MovedStorage;
        // 1000 tokens/s at 4096 bytes per token: a read of 4096 bytes takes 1 ms to recompute.
        let with = |share: f64, storage: MovedStorage, stretch: bool| {
            super::super::cli::EngineReplayArgs {
                moved_share: Some(share),
                moved_seed: Some(42),
                moved_storage: Some(storage),
                recompute_tokens_per_sec: Some(1000.0),
                kv_bytes_per_token: Some(4096),
                recompute_source: Some("a test".into()),
                ..example_args(stretch)
            }
        };
        let reads = |runs: &[EngineRun]| -> u64 {
            let homes = runs.iter().filter(|r| r.guest_of.is_none());
            homes
                .flat_map(|r| &r.ops)
                .filter(|o| o.kind == super::super::trace::OpKind::Read)
                .count() as u64
        };
        let (_dir, p0) = prepared(&with(0.0, MovedStorage::PerNode, false));
        let (none, runs0) = on_hosts(&p0, &with(0.0, MovedStorage::PerNode, false), 1);
        assert!(none.moved.is_none());
        for share in [0.1, 1.0] {
            for storage in [MovedStorage::PerNode, MovedStorage::Shared] {
                for stretch in [false, true] {
                    let args = with(share, storage, stretch);
                    let (_dir, p) = prepared(&args);
                    let (one, runs) = on_hosts(&p, &args, 1);
                    for hosts in [2, 4] {
                        let (several, runs_n) = on_hosts(&p, &args, hosts);
                        assert_eq!(
                            several, one,
                            "{share} {storage:?} stretch {stretch} on {hosts} hosts"
                        );
                        assert_eq!(
                            runs_n, runs,
                            "{share} {storage:?} stretch {stretch} on {hosts} hosts"
                        );
                    }
                    if stretch {
                        continue;
                    }
                    // The whole trace: every load runs, so the counts can be compared exactly.
                    let m = one.moved.clone().unwrap();
                    let homes = runs.iter().filter(|r| r.guest_of.is_none());
                    let moved: Vec<&super::super::LoadRecord> =
                        homes.flat_map(|r| &r.loads).filter(|l| l.moved).collect();
                    assert!(m.loads > 0 && m.loads == moved.len() as u64);
                    match storage {
                        MovedStorage::PerNode => {
                            assert_eq!(reads(&runs), reads(&runs0) - m.reads_not_issued, "{share}");
                            for l in &moved {
                                assert_eq!(
                                    l.end_ns.unwrap() - l.start_ns,
                                    (l.bytes as f64 * 1e9 / 4_096_000.0).round() as i64
                                );
                            }
                            // Each request of the trace writes one object
                            assert_eq!(m.extra_writes, m.loads, "{share}");
                            assert_eq!(m.home_writes_kept, m.extra_writes, "{share}");
                            if share == 1.0 {
                                assert_eq!(reads(&runs), 0);
                            }
                        }
                        MovedStorage::Shared => {
                            assert_eq!(one.overall.counts, none.overall.counts);
                            assert_eq!(
                                (m.reads_not_issued, m.extra_writes, m.home_writes_kept),
                                (0, 0, 0)
                            );
                        }
                    }
                }
            }
        }
    }

    /// Identity and clock probes of `agent`, whose clock is `offset` ahead and whose answers take `trip` ns.
    fn identify(
        c: &mut Coordinator,
        agent: &str,
        sha: &str,
        offset: i64,
        trip: i64,
    ) -> Vec<(To, ToAgent)> {
        let id = ToController::Identity(HostIdentity {
            agent: agent.into(),
            trace_sha256: sha.into(),
            version: "v".into(),
            build: if agent == "old" {
                "b0".into()
            } else {
                "b1".into()
            },
        });
        let mut answers = c.on(agent, id, 0).unwrap();
        for _ in 0..100 {
            match answers.as_slice() {
                [(To::Agent(a), ToAgent::Probe(sent))] if a == agent => {
                    let echo = ToController::Echo {
                        sent_ns: *sent,
                        host_ns: sent + trip / 2 + offset,
                    };
                    answers = c.on(agent, echo, sent + trip).unwrap();
                }
                _ => return answers,
            }
        }
        panic!("the probes never end")
    }

    #[test]
    fn the_controller_answers_each_step_when_all_hosts_have_reached_it() {
        let mut c = Coordinator::new(2);
        assert!(identify(&mut c, "a", "s", 100, 10).is_empty());
        assert_eq!(
            identify(&mut c, "b", "s", -50, 10),
            vec![(To::All, ToAgent::Proceed)]
        );
        assert!(c.on("a", ToController::PrefillDone, 0).unwrap().is_empty());
        assert_eq!(
            c.on("b", ToController::PrefillDone, 0).unwrap(),
            vec![(To::All, ToAgent::Proceed)]
        );
        assert!(c.on("b", ToController::Prepared, 7).unwrap().is_empty());
        // Each agent gets the same moment on its own clock.
        let start = 1000 + ENGINE_HOSTS_START_LEAD_NS;
        assert_eq!(
            c.on("a", ToController::Prepared, 1000).unwrap(),
            vec![
                (To::Agent("a".into()), ToAgent::StartAt(start + 100)),
                (To::Agent("b".into()), ToAgent::StartAt(start - 50))
            ]
        );
        let ends =
            |last_end, too_slow| ToController::StretchEnds(StretchEnds { last_end, too_slow });
        assert!(c.on("a", ends(5, None), 0).unwrap().is_empty());
        assert_eq!(
            c.on("b", ends(9, Some((3, 7))), 0).unwrap(),
            vec![(
                To::All,
                ToAgent::Combined(StretchEnds {
                    last_end: 9,
                    too_slow: Some((3, 7))
                })
            )]
        );
        assert_eq!(
            c.on("a", ToController::TooSlow(4), 0).unwrap(),
            vec![(To::All, ToAgent::TooSlow(4))]
        );
        assert!(
            c.on("b", ToController::TooSlow(6), 0).unwrap().is_empty(),
            "said once"
        );
        assert!(c.on("a", ToController::StretchDone, 0).unwrap().is_empty());
        assert_eq!(
            c.on("b", ToController::StretchDone, 0).unwrap(),
            vec![(To::All, ToAgent::AllDone)]
        );
        // A result in several parts, its start on the controller's clock, with the clock it was measured by.
        let result = HostResult {
            agent: "a".into(),
            first_engine: 1,
            last_engine: 1,
            runs: (0..2000)
                .map(|i| EngineRun {
                    engine: 1,
                    end_ns: i,
                    ..Default::default()
                })
                .collect(),
            error: None,
            direct_io: None,
            cannot_keep_up: None,
            started_at_ns: Some(5000),
            skipped_rows: 0,
            clock_offset_ns: None,
            clock_uncertainty_ns: None,
        };
        for p in result_parts(&result).unwrap().into_iter().rev() {
            c.on("a", p, 0).unwrap();
        }
        let a = &c.results["a"];
        assert_eq!(
            (a.started_at_ns, a.clock_offset_ns, a.clock_uncertainty_ns),
            (Some(5000 - 100), Some(100), Some(5))
        );
        assert_eq!(c.problems(), vec!["no result from b".to_string()]);
    }

    /// The best of the probes counts: the one with the shortest round trip, whose half is the uncertainty.
    #[test]
    fn a_clock_is_measured_by_its_quickest_probe() {
        let mut c = Coordinator::new(1);
        let id = ToController::Identity(HostIdentity {
            agent: "a".into(),
            trace_sha256: "s".into(),
            version: "v".into(),
            build: "b1".into(),
        });
        assert_eq!(
            c.on("a", id, 1000).unwrap(),
            vec![(To::Agent("a".into()), ToAgent::Probe(1000))]
        );
        // Trips of 400, 20, 300, 100 and 200 ns; the host's clock is 7000 ns ahead.
        let mut sent = 1000;
        let mut last = vec![];
        for trip in [400, 20, 300, 100, 200] {
            last = c
                .on(
                    "a",
                    ToController::Echo {
                        sent_ns: sent,
                        host_ns: sent + trip / 2 + 7000,
                    },
                    sent + trip,
                )
                .unwrap();
            if let [(_, ToAgent::Probe(next))] = last.as_slice() {
                sent = *next;
            }
        }
        assert_eq!(last, vec![(To::All, ToAgent::Proceed)]);
        assert_eq!(c.clocks["a"].0, (7000, 10));
    }

    #[test]
    fn a_failure_is_told_to_all_once_and_counts() {
        let mut c = Coordinator::new(2);
        let failed = || ToController::Failed("disk".into());
        assert_eq!(
            c.on("b", failed(), 0).unwrap(),
            vec![(To::All, ToAgent::Failed("b: disk".into()))]
        );
        assert!(c.on("b", failed(), 0).unwrap().is_empty());
        assert!(c.problems().contains(&"b failed: disk".to_string()));
    }

    #[test]
    fn a_result_in_too_many_parts_is_refused() {
        let mut c = Coordinator::new(1);
        let part = ToController::ResultPart {
            index: 0,
            count: ENGINE_HOSTS_RESULT_MAX_PARTS + 1,
            bytes: vec![],
        };
        assert!(c.on("a", part, 0).is_err());
    }

    /// With several engines too slow, the lowest is named, in whatever order the hosts come.
    #[test]
    fn the_lowest_engine_too_slow_is_named() {
        let stretch = super::super::Stretch {
            warmup_ns: 0,
            length_ns: 1,
            max_slowdown: 1.0,
        };
        let host = |agent: &str, engine: u32| HostResult {
            agent: agent.into(),
            first_engine: engine,
            last_engine: engine,
            runs: vec![],
            error: None,
            direct_io: None,
            cannot_keep_up: Some(CannotKeepUp::new(engine, &stretch)),
            started_at_ns: None,
            skipped_rows: 0,
            clock_offset_ns: None,
            clock_uncertainty_ns: None,
        };
        let settings = ReportSettings {
            warmup_ns: 0,
            duration_ns: None,
            large_load_reads: 100,
            slow_load_secs: vec![],
            backlog_sample_ns: 1,
            stretch: Some(stretch),
            moved: None,
            gpus_per_engine: 1,
            parts_per_object: 1,
            store_ranks: None,
            score: None,
        };
        for hosts in [
            vec![host("a", 3), host("b", 1)],
            vec![host("b", 1), host("a", 3)],
        ] {
            let report = merge(hosts, &[], &settings);
            assert!(report.error.unwrap().contains("engine 0001"));
        }
    }

    #[test]
    fn different_hosts_are_refused() {
        let mut c = Coordinator::new(2);
        identify(&mut c, "a", "1", 0, 10);
        let answer = identify(&mut c, "b", "2", 0, 10);
        assert!(
            matches!(&answer[..], [(To::All, ToAgent::Refused(why))] if why.contains("b has another trace")),
            "{answer:?}"
        );
        assert!(c.problems()[0].contains("b has another trace"));
    }

    #[test]
    fn hosts_that_differ_are_named() {
        let host = |agent: &str, sha: &str, version: &str| HostIdentity {
            agent: agent.into(),
            trace_sha256: sha.into(),
            version: version.into(),
            build: "b1".into(),
        };
        assert!(check_identical(&[host("a", "1", "v"), host("b", "1", "v")]).is_ok());
        let e = check_identical(&[
            host("a", "1", "v"),
            host("b", "2", "v"),
            host("c", "1", "w"),
        ])
        .unwrap_err()
        .to_string();
        assert!(
            e.contains("b has another trace") && e.contains("c runs version w"),
            "{e}"
        );
    }

    /// B-002: an agent of another build is refused, even with the same version number, and the message names both
    /// builds.
    #[test]
    fn an_agent_of_another_build_is_refused() {
        let mut c = Coordinator::with_build(2, "b1");
        identify(&mut c, "a", "1", 0, 10);
        let old = ToController::Identity(HostIdentity {
            agent: "old".into(),
            trace_sha256: "1".into(),
            version: "v".into(),
            build: "b0".into(),
        });
        let why = c.on("old", old, 0).unwrap_err().to_string();
        assert!(
            why.contains("old runs build b0") && why.contains("the controller runs build b1"),
            "{why}"
        );
        assert!(c.problems()[0].contains("old runs build b0"));
        // The same build everywhere goes on.
        let mut c = Coordinator::with_build(2, "b1");
        identify(&mut c, "a", "1", 0, 10);
        let answer = identify(&mut c, "b", "1", 0, 10);
        assert!(
            matches!(&answer[..], [(To::All, ToAgent::Proceed)]),
            "{answer:?}"
        );
        // Agents of two builds are named, also without the controller's.
        let host = |agent: &str, build: &str| HostIdentity {
            agent: agent.into(),
            trace_sha256: "1".into(),
            version: "v".into(),
            build: build.into(),
        };
        let e = check_identical(&[host("a", "b1"), host("c", "b2")])
            .unwrap_err()
            .to_string();
        assert!(e.contains("c runs build b2, a runs b1"), "{e}");
    }

    /// The build id of this program: a hash of its source; the commit is only a label for people.
    #[test]
    fn the_build_id_is_a_hash_of_the_source() {
        let id = crate::constants::BUILD_ID;
        assert!(
            id.starts_with("src-") && id.len() == 4 + crate::source_id::ID_DIGITS,
            "{id}"
        );
        let label = crate::constants::BUILD_LABEL;
        assert!(label.starts_with("commit ") || label == "no git", "{label}");
    }

    #[test]
    fn a_result_survives_its_journey() {
        let result = HostResult {
            agent: "x".into(),
            first_engine: 3,
            last_engine: 4,
            runs: vec![EngineRun {
                engine: 3,
                ..Default::default()
            }],
            error: Some("e".into()),
            direct_io: None,
            cannot_keep_up: None,
            started_at_ns: Some(42),
            skipped_rows: 1,
            clock_offset_ns: Some(3),
            clock_uncertainty_ns: Some(4),
        };
        assert_eq!(
            HostResult::decode(&result.encode().unwrap()).unwrap(),
            result
        );
    }
}
