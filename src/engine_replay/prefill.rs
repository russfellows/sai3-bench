//! `replay-prefill`: create the objects that exist when each engine of a replay starts.
//!
//! The input is a *present list*: a tab-separated table (optionally `.zst`) with a header and the
//! columns `minute`, `file` and `bytes`. It lists the objects that exist when a replay starts at
//! that minute: all writes and deletes of the trace with recorded start before `minute * 60 s`,
//! applied in order. A minute without rows has no objects; a minute after the last one in the list
//! is an error.
//!
//! Each engine gets its folder `<target>/engine-NNNN/` and its own minute, from the same function as
//! the replay ([`super::cli::engine_setups`]). The data is made by the same generator, buffers and
//! put path as the writes of the replay.
//!
//! Before anything is written, for all engines together, every folder is checked and then the free
//! space (on `file://` and `direct://` targets; object stores are not checked). The result is exactly
//! the listed objects: a folder that is not empty is refused unless `--clear` is given, and
//! `--clear` deletes an entry only if it is a regular file directly inside an `engine-NNNN` folder
//! of this call whose name is an object name of the trace given with `--op-log`. If any entry in
//! any folder does not qualify, nothing is deleted. At the end each folder is listed and checked
//! against the list.

use super::buffers::{free_memory, Memory, WritePrep};
use super::cli::engine_setups;
use super::direct::DirectCheck;
use super::folder::{local_path, read_folder, FolderEntry};
use super::real_driver::{engine_folder, EngineSetup, Threads};
use super::store::{EngineStore, S3dlioStore};
use super::trace::{check_object_name, load_trace, part_name, part_sizes, TraceOptions};
use crate::constants::{PREFILL_FREE_SPACE_MARGIN_BYTES, PREFILL_WRITES_AT_ONCE};
use anyhow::{anyhow, bail, Context, Result};
use clap::Args;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

/// Options of `replay-prefill`.
#[derive(Args, Debug, Clone)]
pub struct PrefillArgs {
    /// The present list: TSV (optionally .zst) with the columns minute, file, bytes
    #[arg(long, value_name = "FILE")]
    pub present: PathBuf,

    /// Target URI (file://, direct://, s3://, ...); engine N uses <target>/engine-000N/
    #[arg(long)]
    pub target: String,

    /// Number of engines (the same as in the replay)
    #[arg(long, value_name = "N")]
    pub engines: u32,

    /// First starting point, whole minutes (the same as in the replay)
    #[arg(long, value_parser = humantime::parse_duration, value_name = "DURATION")]
    pub start_from: Option<Duration>,

    /// Last starting point, whole minutes (the same as in the replay)
    #[arg(long, value_parser = humantime::parse_duration, value_name = "DURATION")]
    pub start_to: Option<Duration>,

    /// Delete what is in the engine folders first (needs --op-log; see docs/USAGE.md)
    #[arg(long)]
    pub clear: bool,

    /// The trace: --clear deletes only files whose names are object names of this trace
    #[arg(long, value_name = "TRACE")]
    pub op_log: Option<PathBuf>,

    /// Writes in flight at once
    #[arg(long, default_value_t = PREFILL_WRITES_AT_ONCE, value_name = "N")]
    pub writes_at_once: usize,

    /// Only these engines (a host's share of a replay on several hosts); all if None
    #[arg(skip)]
    pub only: Option<std::ops::RangeInclusive<u32>>,

    /// One engine on several GPUs: the parts NAME.gpuK of each object (the same as in the replay)
    #[arg(long, value_name = "G")]
    pub gpus_per_engine: Option<u32>,
    /// 1: the cache is stored once for all GPUs (the same as in the replay)
    #[arg(long, value_name = "N")]
    pub store_ranks: Option<u32>,
}

/// The objects listed for each minute.
#[derive(Debug, Default)]
pub struct PresentList {
    by_minute: HashMap<u64, Vec<(String, u64)>>,
    last_minute: Option<u64>,
}

impl PresentList {
    /// Read a present list.
    pub fn load(path: &Path) -> Result<Self> {
        let file = std::fs::File::open(path)
            .with_context(|| format!("cannot open the present list {}", path.display()))?;
        let reader: Box<dyn BufRead> = if path.extension().is_some_and(|e| e == "zst") {
            Box::new(BufReader::new(zstd::stream::read::Decoder::new(file)?))
        } else {
            Box::new(BufReader::new(file))
        };
        Self::parse(reader).with_context(|| format!("in the present list {}", path.display()))
    }

    /// Parse a present list from a reader.
    pub fn parse<R: BufRead>(reader: R) -> Result<Self> {
        let mut lines = reader.lines();
        let header = lines.next().ok_or_else(|| anyhow!("the list is empty"))??;
        let cols: HashMap<&str, usize> = header
            .split('\t')
            .enumerate()
            .map(|(i, n)| (n.trim(), i))
            .collect();
        let col = |n: &str| -> Result<usize> {
            cols.get(n)
                .copied()
                .ok_or_else(|| anyhow!("the header has no '{n}' column"))
        };
        let (cm, cf, cb) = (col("minute")?, col("file")?, col("bytes")?);
        let mut list = Self::default();
        let mut seen: HashSet<(u64, String)> = HashSet::new();
        for (n, line) in lines.enumerate() {
            let line = line?;
            if line.trim().is_empty() {
                continue;
            }
            let f: Vec<&str> = line.split('\t').collect();
            let at = |m: String| anyhow!("line {}: {m}", n + 2);
            let minute: u64 = f
                .get(cm)
                .and_then(|t| t.parse().ok())
                .ok_or_else(|| at("invalid minute".into()))?;
            let bytes: u64 = f
                .get(cb)
                .and_then(|t| t.parse().ok())
                .ok_or_else(|| at("invalid bytes".into()))?;
            let name = f.get(cf).copied().unwrap_or("").trim_start_matches('/');
            check_object_name(name).map_err(|e| at(e.to_string()))?;
            if !seen.insert((minute, name.to_string())) {
                return Err(at(format!("'{name}' is listed twice for minute {minute}")));
            }
            list.by_minute
                .entry(minute)
                .or_default()
                .push((name.to_string(), bytes));
            list.last_minute = Some(list.last_minute.map_or(minute, |m| m.max(minute)));
        }
        Ok(list)
    }

    /// The last minute in the list.
    pub fn last_minute(&self) -> Option<u64> {
        self.last_minute
    }

    /// The objects present at `minute` (name, bytes), sorted by name. An error for a minute
    /// after the end of the list.
    pub fn at(&self, minute: u64) -> Result<Vec<(String, u64)>> {
        let last = self
            .last_minute
            .ok_or_else(|| anyhow!("the present list has no rows"))?;
        if minute > last {
            bail!(
                "minute {minute} is after the end of the present list (its last minute is {last})"
            );
        }
        let mut v = self.by_minute.get(&minute).cloned().unwrap_or_default();
        v.sort();
        Ok(v)
    }
}

/// Where the free space of a file system comes from (replaceable in tests).
pub trait FreeSpace: Send + Sync {
    /// Bytes available to this user on the file system holding `path`.
    fn available_bytes(&self, path: &Path) -> Result<u64>;
}

/// The real thing: `statvfs` on the nearest existing directory of the path.
pub struct StatvfsFreeSpace;

impl FreeSpace for StatvfsFreeSpace {
    fn available_bytes(&self, path: &Path) -> Result<u64> {
        let mut p = path.to_path_buf();
        while !p.exists() {
            if !p.pop() {
                break;
            }
        }
        let s = nix::sys::statvfs::statvfs(&p)
            .with_context(|| format!("statvfs of {} failed", p.display()))?;
        Ok(s.blocks_available() as u64 * s.fragment_size())
    }
}

/// Delete the entries (regular files directly in an engine folder; never recursive).
async fn clear_entries(
    store: &dyn EngineStore,
    target: &str,
    entries: &[(u32, FolderEntry)],
) -> Result<u64> {
    let mut n = 0;
    for (number, e) in entries {
        match local_path(target) {
            Some(root) => {
                // A system call that may block: in a blocking thread of the job, within its time limit (B-005)
                let path = root.join(format!("engine-{number:04}")).join(&e.name);
                let shown = path.display().to_string();
                crate::job_gate::blocking_op(
                    "delete",
                    || shown,
                    move || std::fs::remove_file(path),
                )
                .await?
                .with_context(|| format!("cannot delete {}", e.name))?;
            }
            None => {
                store
                    .delete(&format!("{}/{}", engine_folder(target, *number), e.name))
                    .await?;
            }
        }
        n += 1;
    }
    Ok(n)
}

/// An engine, its minute and the objects (name, bytes) present at it.
type Wanted = (EngineSetup, u64, Vec<(String, u64)>);

/// What was done.
#[derive(Debug, Default)]
pub struct PrefillSummary {
    pub engines: Vec<(u32, u64, usize, u64)>, // (engine, minute, objects, bytes)
    pub objects_written: u64,
    /// Those of them without any bytes
    pub empty_objects: u64,
    pub bytes_written: u64,
    pub entries_cleared: u64,
}

/// Create the objects of the present list for each engine. See the module documentation.
pub async fn prefill(
    args: &PrefillArgs,
    store: Arc<dyn EngineStore>,
    free: &dyn FreeSpace,
) -> Result<PrefillSummary> {
    if args.writes_at_once == 0 {
        bail!("--writes-at-once must be at least 1");
    }
    if args.clear && args.op_log.is_none() {
        bail!("--clear needs --op-log TRACE: it deletes only files whose names are object names of that trace");
    }
    let parts = super::cli::parts_per_object(args.gpus_per_engine, args.store_ranks)?;
    let mut setups: Vec<EngineSetup> = engine_setups(args.engines, args.start_from, args.start_to)?;
    if let Some(only) = &args.only {
        setups.retain(|s| only.contains(&s.number));
    }
    let list = PresentList::load(&args.present)?;
    // minute and objects of each engine
    let mut wanted: Vec<Wanted> = Vec::new();
    for s in &setups {
        let minute = (s.start_point_ns / 60_000_000_000) as u64;
        let objects = list
            .at(minute)
            .with_context(|| format!("engine {:04}", s.number))?;
        let mut split = Vec::with_capacity(objects.len() * parts as usize);
        for (name, bytes) in objects {
            let sizes =
                part_sizes(bytes, parts).with_context(|| format!("{name} in the present list"))?;
            for (k, b) in sizes.into_iter().enumerate() {
                split.push((part_name(&name, k as u32, parts), b));
            }
        }
        split.sort();
        wanted.push((*s, minute, split));
    }
    let local = local_path(&args.target);
    println!(
        "Target {}: direct I/O {}",
        args.target,
        if args.target.starts_with("direct://") {
            "yes"
        } else {
            "no"
        }
    );

    // 1. Every folder, for all engines, before anything changes.
    let mut to_clear: Vec<(u32, FolderEntry)> = Vec::new();
    let mut bad: Vec<String> = Vec::new();
    let trace_names: Option<HashSet<String>> = match (&args.op_log, args.clear) {
        (Some(path), true) => {
            let t = load_trace(
                path,
                TraceOptions {
                    continue_on_error: true,
                    require_load_numbers: false,
                },
            )?;
            let t = t.split_for_gpus(parts)?;
            Some(t.objects.iter().map(|o| o.to_string()).collect())
        }
        _ => None,
    };
    for (s, _, _) in &wanted {
        let entries = read_folder(store.as_ref(), &args.target, s.number).await?;
        if entries.is_empty() {
            continue;
        }
        if !args.clear {
            bail!(
                "{} has {} entries, the first is '{}'; a folder must be empty (use --clear with --op-log to remove what the trace could have written)",
                engine_folder(&args.target, s.number),
                entries.len(),
                entries[0].name
            );
        }
        let names = trace_names.as_ref().expect("--clear has the trace names");
        for e in entries {
            if !e.regular {
                bad.push(format!(
                    "{}/{} is not a regular file (a directory or a link)",
                    engine_folder(&args.target, s.number),
                    e.name
                ));
            } else if !names.contains(&e.name) {
                bad.push(format!(
                    "{}/{} is not an object name of the trace",
                    engine_folder(&args.target, s.number),
                    e.name
                ));
            } else {
                to_clear.push((s.number, e));
            }
        }
    }
    if let Some(first) = bad.first() {
        bail!(
            "nothing was deleted: {} entries in the engine folders cannot be cleared, the first is {first}",
            bad.len()
        );
    }

    // 2. Free space, for all engines together.
    let needed: u64 = wanted
        .iter()
        .flat_map(|(_, _, o)| o.iter().map(|x| x.1))
        .sum();
    let mut summary = PrefillSummary::default();
    match &local {
        Some(root) => {
            let mut available = free.available_bytes(root)?;
            let need = needed.saturating_add(PREFILL_FREE_SPACE_MARGIN_BYTES);
            if available < need && !to_clear.is_empty() {
                // Space that clearing frees counts only once it is really free.
                summary.entries_cleared +=
                    clear_entries(store.as_ref(), &args.target, &to_clear).await?;
                to_clear.clear();
                available = free.available_bytes(root)?;
            }
            if available < need {
                bail!(
                    "not enough free space on the file system of {}: {} bytes available, {} bytes needed ({} for the objects and {} margin)",
                    root.display(),
                    available,
                    need,
                    needed,
                    PREFILL_FREE_SPACE_MARGIN_BYTES
                );
            }
            println!("Free space: {available} bytes available, {need} needed (including a margin)");
        }
        None => {
            println!("Free space is not checked for object stores ({needed} bytes will be written)")
        }
    }
    summary.entries_cleared += clear_entries(store.as_ref(), &args.target, &to_clear).await?;

    // 3. Write.
    let largest = wanted
        .iter()
        .flat_map(|(_, _, o)| o.iter().map(|x| x.1))
        .max()
        .unwrap_or(0);
    let memory = Memory::for_writes(args.writes_at_once, largest as usize);
    if let Some(available) = free_memory() {
        memory.check_fits(available)?;
    }
    let prep = WritePrep::for_memory(&memory);
    // Beside the writes in flight, the data of as many again is made ahead, so that a write that ends is followed at once by
    // one that is ready. The memory has room for both.
    let slots = Arc::new(tokio::sync::Semaphore::new(args.writes_at_once));
    let tasks_at_once = args.writes_at_once.saturating_mul(2);
    let mut tasks: tokio::task::JoinSet<Result<Option<u64>>> = tokio::task::JoinSet::new();
    let mut failure: Option<anyhow::Error> = None;
    'engines: for (s, _, objects) in &wanted {
        let folder = engine_folder(&args.target, s.number);
        if let Some(root) = &local {
            let path = root.join(format!("engine-{:04}", s.number));
            let shown = path.display().to_string();
            crate::job_gate::blocking_op(
                "create folder",
                || shown,
                move || std::fs::create_dir_all(path),
            )
            .await??;
        }
        for (name, bytes) in objects {
            while tasks.len() >= tasks_at_once {
                if let Some(r) = tasks.join_next().await {
                    match r {
                        Ok(Ok(Some(b))) => {
                            summary.objects_written += 1;
                            summary.bytes_written += b;
                            summary.empty_objects += u64::from(b == 0);
                        }
                        Ok(Ok(None)) => {}
                        Ok(Err(e)) => failure = Some(failure.take().unwrap_or(e)),
                        Err(e) => failure = Some(failure.take().unwrap_or_else(|| e.into())),
                    }
                }
                if failure.is_some() {
                    break 'engines;
                }
            }
            let uri = format!("{folder}/{name}");
            let store = Arc::clone(&store);
            let slots = Arc::clone(&slots);
            let data = prep.request(*bytes as usize, 0); // in the order of asking
            let bytes = *bytes;
            tasks.spawn(async move {
                // Making the data is no storage operation: it has a generous limit of its own, only against a generator
                // that never delivers. The write has the job's time limit (in an agent the job gate applies it).
                let limit = crate::constants::DATA_GENERATION_LIMIT;
                let data = tokio::time::timeout(limit, data.data())
                    .await
                    .map_err(|_| {
                        anyhow::anyhow!(
                            "the data of {uri} was not made within {} s (data generation)",
                            limit.as_secs()
                        )
                    })
                    .and_then(|made| made)
                    .inspect_err(|_| slots.close())?;
                // Closed: another object has failed, and no new write starts.
                let Ok(_slot) = slots.acquire().await else {
                    return Ok(None);
                };
                let written = match crate::job_gate::limit_outside_gate() {
                    None => store.write(&uri, data).await,
                    Some(limit) => tokio::time::timeout(limit, store.write(&uri, data))
                        .await
                        .map_err(|_| {
                            anyhow::anyhow!(
                                "storage operation write on {uri} took longer than its time limit of {} s (op_timeout_secs)",
                                limit.as_secs_f64()
                            )
                        })
                        .and_then(|written| written),
                };
                if let Err(e) = written {
                    slots.close(); // before the slot is free
                    return Err(e);
                }
                Ok(Some(bytes))
            });
        }
    }
    while let Some(r) = tasks.join_next().await {
        match r {
            Ok(Ok(Some(b))) => {
                summary.objects_written += 1;
                summary.bytes_written += b;
                summary.empty_objects += u64::from(b == 0);
            }
            Ok(Ok(None)) => {}
            Ok(Err(e)) => failure = Some(failure.take().unwrap_or(e)),
            Err(e) => failure = Some(failure.take().unwrap_or_else(|| e.into())),
        }
    }

    // 4. List every folder and check it against the list.
    let mut differences: Vec<String> = Vec::new();
    for (s, minute, objects) in &wanted {
        let actual = read_folder(store.as_ref(), &args.target, s.number).await?;
        let actual: BTreeMap<&str, (u64, bool)> = actual
            .iter()
            .map(|e| (e.name.as_str(), (e.bytes, e.regular)))
            .collect();
        let expected: BTreeMap<&str, u64> = objects.iter().map(|(n, b)| (n.as_str(), *b)).collect();
        let folder = engine_folder(&args.target, s.number);
        for (name, bytes) in &expected {
            match actual.get(name) {
                None => differences.push(format!("{folder}/{name} is missing")),
                Some((b, true)) if b == bytes => {}
                Some((b, _)) => differences.push(format!(
                    "{folder}/{name} has {b} bytes, the list has {bytes}"
                )),
            }
        }
        for name in actual.keys() {
            if !expected.contains_key(name) {
                differences.push(format!("{folder}/{name} is not in the list"));
            }
        }
        let total: u64 = objects.iter().map(|x| x.1).sum();
        println!(
            "engine {:04} (minute {minute}): {} objects{}, {total} bytes listed",
            s.number,
            objects.len(),
            if parts > 1 { " (parts)" } else { "" }
        );
        summary
            .engines
            .push((s.number, *minute, objects.len(), total));
    }
    if let Some(e) = failure {
        bail!(
            "a write failed: {e:#} ({} objects were written before the stop; {} differences from the list)",
            summary.objects_written,
            differences.len()
        );
    }
    if let Some(first) = differences.first() {
        bail!(
            "the folders differ from the present list in {} places, the first: {first}",
            differences.len()
        );
    }
    if parts > 1 {
        println!(
            "Prefill complete: {} parts of {} recorded chunks, {} bytes written; every folder matches the list in names and sizes",
            summary.objects_written,
            summary.objects_written / u64::from(parts),
            summary.bytes_written
        );
    } else {
        println!(
            "Prefill complete: {} objects, {} bytes written; every folder matches the list in names and sizes",
            summary.objects_written, summary.bytes_written
        );
    }
    Ok(summary)
}

/// The `replay-prefill` command.
pub fn run_cli(args: PrefillArgs) -> Result<()> {
    let rt = Threads::new(1, 0, args.writes_at_once).runtime()?;
    let store: Arc<dyn EngineStore> = Arc::new(S3dlioStore::new());
    let direct = DirectCheck::start(&args.target);
    let summary = rt.block_on(prefill(&args, store, &StatvfsFreeSpace))?;
    direct.map_or(Ok(()), |d| {
        d.finish(0, summary.objects_written - summary.empty_objects)
            .1
    })
}
