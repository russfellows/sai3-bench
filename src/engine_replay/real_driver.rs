//! The real driver: [`EngineCore`] on the actual clock and real storage.
//!
//! One async task per engine. The engine task asks the core what to start, spawns each operation
//! as its own task, waits for a completion or for the core's next wake-up (on the shared
//! [`PreciseTimer`]), and gives the core the completion times. Actual times are taken next to the
//! I/O call: the start just before it, the end just after it. Nothing on the way to the call waits
//! for report or log work: finished operations are sent to a collector thread, which keeps them
//! for the report and writes the replay log through a buffer.

use super::buffers::{
    generator_threads, refill_ns, writes_needed_ahead, BufferPool, Memory, Prepared, WritePrep,
};
use super::core::{CoreConfig, EngineCore, EnginePlan, StartOp, Timing};
use super::folder::{read_folder, FolderEntry};
use super::multi::{host_clock_ns, LocalEvent, Remote};
use super::report::ReplayLog;
use super::store::EngineStore;
use super::trace::{objects_present_at, OpKind, Trace};
use super::{CannotKeepUp, EngineRun, LoadRecord, OpRecord, Stretch, UnstartedWrite};
use crate::constants::ENGINE_SPARE_BLOCKING_THREADS;
use crate::precise_timer::PreciseTimer;
use anyhow::{anyhow, bail, Result};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// The last part of the wait for a common start is spent awake, so that it ends on time.
const START_SPIN: Duration = Duration::from_millis(2);
use tokio::sync::{mpsc, watch};

/// One engine to run.
#[derive(Debug, Clone, Copy)]
pub struct EngineSetup {
    /// Engine number, from 1 (the folder `engine-0001`)
    pub number: u32,
    /// Starting point, ns since the start of the trace
    pub start_point_ns: i64,
    /// The engine's clock starts this much after the replay (ns); see [`super::start`]
    pub delay_ns: i64,
    /// A guest: on the node of engine `number`, the writes of the requests of this home engine that moved there (see
    /// `super::moved`). Its starting point and clock are the home engine's; its folder is `engine-NNNN-moved`.
    pub guest_of: Option<u32>,
}

impl EngineSetup {
    /// URI of its folder.
    pub fn folder(&self, target: &str) -> String {
        match self.guest_of {
            None => engine_folder(target, self.number),
            Some(_) => format!("{}-moved", engine_folder(target, self.number)),
        }
    }
}

/// The configuration of the core of `s`. A guest replays at the recorded times and has no stretch of its own: it stops
/// with the others.
pub fn core_config(
    s: &EngineSetup,
    reads: usize,
    writes: usize,
    timing: Timing,
    stop: Option<Duration>,
    stretch: Option<Stretch>,
    moved: Option<&super::moved::MovedSettings>,
) -> CoreConfig {
    let guest = s.guest_of.is_some();
    CoreConfig {
        reads,
        writes,
        timing: if guest { Timing::Recorded } else { timing },
        start_point: s.start_point_ns,
        delay: s.delay_ns,
        stop_issuing_at: stop.map(|d| d.as_nanos() as i64),
        stretch: if guest {
            None
        } else {
            stretch.map(|s| s.range())
        },
        moved: moved.map(|m| m.for_engine(s.number, s.guest_of)),
    }
}

/// What a real run needs.
pub struct RealParams {
    pub trace: Arc<Trace>,
    pub engines: Vec<EngineSetup>,
    pub timing: Timing,
    pub reads: usize,
    pub writes: usize,
    /// Writes of each engine whose data is ready before they are due
    pub writes_ahead: usize,
    /// Nothing becomes due from this time after the start on (warm-up plus duration)
    pub stop_issuing_at: Option<Duration>,
    /// Measure this stretch of the recording: every engine goes on until all have finished theirs
    pub stretch: Option<Stretch>,
    /// Target URI; engine `n` uses `<target>/engine-NNNN/`
    pub target: String,
    pub continue_on_error: bool,
    /// The replay log, already open: a path that cannot be written is found before the clock starts
    pub log: Option<ReplayLog>,
    /// Becomes true when the replay is to stop early (an interrupt)
    pub interrupt: Option<watch::Receiver<bool>>,
    /// The other hosts of a replay on several hosts, if any: with a stretch, all engines on all hosts go on until all have
    /// finished, and all give up when one is too slow
    pub link: Option<super::multi::HostLink>,
    /// Print (and, on several hosts, send) how far the engines have come this often; None: never
    pub progress_every: Option<Duration>,
    /// Time limit of every storage operation; None: the job's (`job_gate::op_limit`)
    pub op_limit: Option<Duration>,
    /// On several hosts: called when everything is ready, just before the clock would start. Returns when to start, ns
    /// since the Unix epoch on this host's clock ([`super::multi::host_clock_ns`]).
    pub start: Option<Box<dyn FnOnce() -> Result<i64> + Send>>,
    /// Returns that land on another node, if any
    pub moved: Option<super::moved::MovedSettings>,
}

impl RealParams {
    /// The buffers this run uses.
    /// Buffers for every engine: each of its GPUs has `reads` and `writes` at once (parts of a split trace are smaller).
    pub fn memory(&self) -> Memory {
        let gpus = self.trace.gpus();
        Memory::new(
            self.engines.len(),
            gpus * self.reads,
            gpus * self.writes,
            // no more than there are to prepare
            self.writes_ahead.min(
                self.trace
                    .rows
                    .iter()
                    .filter(|r| r.kind == OpKind::Write)
                    .count(),
            ),
            self.trace.largest(OpKind::Read) as usize,
            self.trace.largest(OpKind::Write) as usize,
        )
    }
}

impl RealParams {
    /// Threads for every engine: each of its GPUs has `reads` and `writes` at once.
    pub fn threads(&self) -> Threads {
        let gpus = self.trace.gpus();
        Threads::new(self.engines.len(), gpus * self.reads, gpus * self.writes)
    }
}

/// What a real run produced.
pub struct RealOutcome {
    pub runs: Vec<EngineRun>,
    /// The error that stopped the replay (the first failed operation), if any
    pub error: Option<String>,
    /// Why the replay log is not complete, if it is not. The replay itself went on.
    pub log_error: Option<String>,
    /// The storage was too slow for the stretch of the recording
    pub cannot_keep_up: Option<CannotKeepUp>,
    /// When the engines' clocks started, ns since the Unix epoch on this host's clock
    pub started_at_ns: i64,
}

/// URI of the folder of engine `number`.
pub fn engine_folder(target: &str, number: u32) -> String {
    format!("{}/engine-{:04}", target.trim_end_matches('/'), number)
}

/// Check, with metadata only, that each engine's folder holds exactly the objects present at its
/// starting point, with their sizes, and nothing else: no other object, no link and no sub-folder (the expected set
/// comes from the trace). Errors name the engine, the count and the first name.
pub async fn verify_start_state(
    store: &dyn EngineStore,
    trace: &Trace,
    target: &str,
    engines: &[EngineSetup],
) -> Result<()> {
    // A guest's folder starts empty: what it writes is never read in this replay.
    for e in engines.iter().filter(|e| e.guest_of.is_none()) {
        let folder = engine_folder(target, e.number);
        let expected: BTreeMap<String, u64> = objects_present_at(trace, e.start_point_ns)
            .into_iter()
            .map(|o| (o.name, o.bytes))
            .collect();
        let found: BTreeMap<String, FolderEntry> = read_folder(store, target, e.number)
            .await?
            .into_iter()
            .map(|f| (f.name.clone(), f))
            .collect();
        let refuse = |names: Vec<&String>, what: &str| -> Result<()> {
            match names.first() {
                None => Ok(()),
                Some(first) => bail!(
                    "engine {:04}: {} {what} (folder {folder}), the first is '{first}'; nothing was started",
                    e.number,
                    names.len()
                ),
            }
        };
        refuse(
            found
                .values()
                .filter(|f| !f.regular)
                .map(|f| &f.name)
                .collect(),
            "entries are links or sub-folders, which a replay never makes",
        )?;
        refuse(
            expected
                .keys()
                .filter(|n| !found.contains_key(*n))
                .collect(),
            &format!(
                "of the {} objects present at its starting point are missing",
                expected.len()
            ),
        )?;
        refuse(
            expected
                .iter()
                .filter(|(n, bytes)| found[*n].bytes != **bytes)
                .map(|(n, _)| n)
                .collect(),
            "objects have the wrong size",
        )
        .map_err(|e| {
            let first = expected.iter().find(|(n, b)| found[*n].bytes != **b);
            match first {
                Some((n, want)) => anyhow!("{e} ({} bytes, expected {want})", found[n].bytes),
                None => e,
            }
        })?;
        refuse(
            found.keys().filter(|n| !expected.contains_key(*n)).collect(),
            "objects are not present at its starting point in the trace, so a delete or rewrite would meet a state the trace does not have",
        )?;
    }
    Ok(())
}

/// The runtime of a replay. `get_into` of a local store reads inside the poll of its future and so blocks the worker
/// thread it runs on. With fewer workers than reads, reads would wait for a thread, and that wait would
/// look like slow storage. So there is a worker for every read that can be in flight, besides one for each CPU; and a
/// blocking thread for every write, besides a number to spare.
pub struct Threads {
    pub workers: usize,
    pub blocking: usize,
}

impl Threads {
    pub fn new(engines: usize, reads: usize, writes: usize) -> Self {
        let cpus = std::thread::available_parallelism().map_or(1, |n| n.get());
        Self {
            workers: cpus + engines * reads,
            blocking: engines * writes + ENGINE_SPARE_BLOCKING_THREADS,
        }
    }

    pub fn runtime(&self) -> std::io::Result<tokio::runtime::Runtime> {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(self.workers)
            .max_blocking_threads(self.blocking)
            .enable_all()
            .build()
    }
}

/// The write data of one engine: the data of its next writes is being prepared, in recorded order.
struct PrepQueue {
    ahead: usize,
    writes: Vec<(u32, usize)>,
    next: usize,
    prepared: HashMap<u32, Prepared>,
    /// Writes that started before their data was asked for ahead of time. They must not be asked for again: nobody
    /// would take that buffer, and it would occupy a place for the rest of the replay.
    early: HashSet<u32>,
}

impl PrepQueue {
    fn new(plan: &EnginePlan, ahead: usize) -> Self {
        Self {
            ahead: ahead.max(1),
            writes: (0..plan.total_ops() as u32)
                .filter(|&p| plan.row(p).kind == OpKind::Write)
                .map(|p| (p, plan.row(p).bytes as usize))
                .collect(),
            next: 0,
            prepared: HashMap::new(),
            early: HashSet::new(),
        }
    }

    /// Ask for data until `ahead` writes have theirs or are waiting for it.
    fn refill(&mut self, core: &EngineCore, prep: &WritePrep) {
        while self.prepared.len() < self.ahead && self.next < self.writes.len() {
            let (p, bytes) = self.writes[self.next];
            self.next += 1;
            if !self.early.remove(&p) {
                let due = core.expected_due(p);
                self.prepared.insert(p, prep.request(bytes, due));
            }
        }
    }

    /// The data of write `p`, which was due at `due` and starts now.
    fn take(&mut self, p: u32, bytes: usize, due: i64, prep: &WritePrep) -> Prepared {
        match self.prepared.remove(&p) {
            Some(data) => {
                // Should it still wait for its turn, it goes before what is due later.
                prep.needed_at(&data, due);
                data
            }
            None => {
                self.early.insert(p);
                prep.request(bytes, due)
            }
        }
    }
}

/// Result of one operation task.
struct Done {
    op: u32,
    record: OpRecord,
}

/// Why all engines stop together.
#[derive(Clone, Copy, PartialEq)]
enum AllStop {
    No,
    /// Every engine has finished its stretch, the last one at this time: what is due from then on does not start
    Finished(i64),
    /// One engine was too slow: nothing more starts
    GiveUp,
}

/// The engines that have not finished their stretch yet, and the word to stop for all.
struct Together {
    stretch: Stretch,
    left: AtomicUsize,
    stop: watch::Sender<AllStop>,
    too_slow: Mutex<Option<CannotKeepUp>>,
    /// To the other hosts: their engines decide with ours
    to_others: Option<mpsc::UnboundedSender<LocalEvent>>,
}

impl Together {
    /// One engine has come to the end of its stretch at `now`.
    fn finished(&self, now: i64) {
        if self.left.fetch_sub(1, Ordering::SeqCst) == 1 {
            match &self.to_others {
                // All stop when the others have finished too: see `listen_to_others`.
                Some(others) => {
                    let _ = others.send(LocalEvent::StretchDone);
                }
                None => {
                    self.stop.send_replace(AllStop::Finished(now));
                }
            }
        }
    }

    fn too_slow(&self, engine: u32) {
        let mut first = self.too_slow.lock().unwrap_or_else(|e| e.into_inner());
        if first.is_none() {
            if let Some(others) = &self.to_others {
                let _ = others.send(LocalEvent::TooSlow(engine));
            }
        }
        first.get_or_insert_with(|| CannotKeepUp::new(engine, &self.stretch));
        self.stop.send_replace(AllStop::GiveUp);
    }
}

struct Shared {
    /// Only with a stretch
    together: Option<Together>,
    store: Arc<dyn EngineStore>,
    read_pool: BufferPool,
    prep: Arc<WritePrep>,
    t0: Instant,
    abort: AtomicBool,
    abort_tx: watch::Sender<bool>,
    first_error: Mutex<Option<String>>,
    collector: Mutex<std::sync::mpsc::Sender<OpRecord>>,
    /// On several hosts: a failure here stops the others too
    to_others: Option<mpsc::UnboundedSender<LocalEvent>>,
    /// Time limit of every storage operation
    op_limit: Duration,
    /// What each engine last published for the progress reports (guests publish nothing)
    progress: Vec<Mutex<Option<super::progress::EngineState>>>,
}

impl Shared {
    fn now_ns(&self) -> i64 {
        self.t0.elapsed().as_nanos() as i64
    }

    fn fail(&self, message: String) {
        self.stop_with(message, true);
    }

    /// Another host failed: stop, and do not tell them.
    fn fail_from_others(&self, message: String) {
        self.stop_with(message, false);
    }

    fn stop_with(&self, message: String, tell_others: bool) {
        let mut slot = self.first_error.lock().unwrap_or_else(|e| e.into_inner());
        if slot.is_none() {
            if let (true, Some(others)) = (tell_others, &self.to_others) {
                let _ = others.send(LocalEvent::Failed(message.clone()));
            }
            *slot = Some(message);
        }
        self.abort.store(true, Ordering::SeqCst);
        self.abort_tx.send_replace(true);
    }
}

/// Every `every`: print how far the engines have come and, on several hosts, send it to the controller.
async fn report_progress(every: Duration, shared: Arc<Shared>) {
    let mut ticks = tokio::time::interval_at(tokio::time::Instant::now() + every, every);
    let mut trend = super::progress::Trend::default();
    loop {
        ticks.tick().await;
        let states: Vec<_> = shared
            .progress
            .iter()
            .filter_map(|p| p.lock().unwrap_or_else(|e| e.into_inner()).clone())
            .collect();
        if states.is_empty() {
            continue;
        }
        let p = trend.report(&states, shared.now_ns());
        // On several hosts the controller prints it, once; alone, this host does.
        match &shared.to_others {
            Some(others) => {
                let _ = others.send(LocalEvent::Progress(p));
            }
            None => {
                for line in super::progress::lines(&p) {
                    println!("{line}");
                }
            }
        }
    }
}

/// The other hosts decide with ours: when all their engines have finished their stretch too, ours stop issuing; when an
/// engine of theirs is too slow, ours give up.
async fn listen_to_others(mut from_others: watch::Receiver<Remote>, shared: Arc<Shared>) {
    while from_others.changed().await.is_ok() {
        let remote = from_others.borrow_and_update().clone();
        if let Remote::Failed(why) = remote {
            shared.fail_from_others(format!("another host failed: {why}"));
            continue;
        }
        let Some(together) = shared.together.as_ref() else {
            continue;
        };
        match remote {
            Remote::Nothing | Remote::Failed(_) => {}
            Remote::AllDone => {
                together
                    .stop
                    .send_replace(AllStop::Finished(shared.now_ns()));
            }
            Remote::TooSlow(engine) => {
                let mut first = together.too_slow.lock().unwrap_or_else(|e| e.into_inner());
                first.get_or_insert_with(|| CannotKeepUp::new(engine, &together.stretch));
                together.stop.send_replace(AllStop::GiveUp);
            }
        }
    }
}

/// Run the engines on the real clock against `store`.
///
/// The caller has checked the start state ([`verify_start_state`]); the clock starts here.
pub async fn run_real(mut params: RealParams, store: Arc<dyn EngineStore>) -> Result<RealOutcome> {
    // Plans are built before the clock starts.
    let mut plans = Vec::new();
    for e in &params.engines {
        let cfg = core_config(
            e,
            params.reads,
            params.writes,
            params.timing,
            params.stop_issuing_at,
            params.stretch,
            params.moved.as_ref(),
        );
        plans.push((
            *e,
            Arc::new(EnginePlan::build(Arc::clone(&params.trace), cfg)?),
        ));
    }

    // So are the buffers: no read pays for fresh memory.
    let memory = params.memory();
    let read_pool = BufferPool::with_buffers(memory.read_buffers, memory.read_buffer_bytes);
    let prep = WritePrep::for_memory(&memory);
    // And the data of the first burst of every engine.
    let began = Instant::now();
    let engines: Vec<_> = plans
        .into_iter()
        .map(|(setup, plan)| {
            let core = EngineCore::new(Arc::clone(&plan));
            let mut data = PrepQueue::new(&plan, params.writes_ahead);
            data.refill(&core, &prep);
            (setup, plan, core, data)
        })
        .collect();
    tokio::task::block_in_place(|| prep.wait_until_ready())?;
    let took = began.elapsed();
    let filled = engines.iter().map(|e| e.3.prepared.len()).sum::<usize>();
    if filled > 0 {
        let bytes = engines
            .iter()
            .flat_map(|e| e.3.prepared.keys().map(|&p| e.1.row(p).bytes))
            .sum::<u64>();
        let threads = generator_threads();
        let rate = bytes as f64 / took.as_secs_f64() / 1e9;
        let refill = refill_ns(took, filled, engines.len());
        let writes = params.trace.rows.iter().filter(|r| r.kind == OpKind::Write);
        let needed = writes_needed_ahead(writes.map(|r| r.start), refill);
        println!(
            "  write data: {filled} buffers ({bytes} bytes) filled in {:.4} s by {threads} threads for all engines: {rate:.2} GB/s, {:.2} GB/s per thread",
            took.as_secs_f64(),
            rate / threads as f64
        );
        println!("  at half that rate the bursts of this trace need about {needed} writes ahead");
        if needed > params.writes_ahead {
            println!(
                "  warning: --writes-ahead {} may be too few, and writes would then wait for their data",
                params.writes_ahead
            );
        }
    }

    let (ctx, crx) = std::sync::mpsc::channel::<OpRecord>();
    let mut log = params.log.take();
    let collector = std::thread::Builder::new()
        .name("sai3-replay-collector".to_string())
        .spawn(move || -> (Vec<OpRecord>, Option<anyhow::Error>) {
            let mut all = Vec::new();
            let mut log_error: Option<anyhow::Error> = None;
            while let Ok(rec) = crx.recv() {
                if let (Some(l), None) = (log.as_mut(), &log_error) {
                    if let Err(e) = l.write(&rec) {
                        log_error = Some(e);
                    }
                }
                all.push(rec);
            }
            // A log that cannot be written (a full disk) must not take the result with it.
            let closed = log.map_or(Ok(()), |l| l.finish());
            (all, log_error.or(closed.err()))
        })?;

    // On several hosts: everything is ready; all start at one moment.
    if let Some(ready) = params.start.take() {
        let at = tokio::task::block_in_place(ready)?;
        let early = Duration::from_nanos((at - host_clock_ns()).max(0) as u64);
        tokio::time::sleep(early.saturating_sub(START_SPIN)).await;
        while host_clock_ns() < at {
            std::hint::spin_loop();
        }
    }
    let started_at_ns = host_clock_ns();
    if params.link.is_some() {
        // In the log of each host, on its real clock: how far apart the hosts started can be checked from outside.
        let real = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default();
        println!(
            "  engine clocks started at {} ns since the Unix epoch (real clock)",
            real.as_nanos()
        );
        let _ = std::io::Write::flush(&mut std::io::stdout());
    }
    let shared = Arc::new(Shared {
        together: params.stretch.map(|stretch| Together {
            stretch,
            // Guests have no stretch of their own
            left: AtomicUsize::new(engines.iter().filter(|e| e.0.guest_of.is_none()).count()),
            stop: watch::channel(AllStop::No).0,
            too_slow: Mutex::new(None),
            to_others: params.link.as_ref().map(|l| l.to_others.clone()),
        }),
        store,
        read_pool,
        prep,
        t0: Instant::now(),
        abort: AtomicBool::new(false),
        abort_tx: watch::channel(false).0,
        first_error: Mutex::new(None),
        collector: Mutex::new(ctx),
        to_others: params.link.as_ref().map(|l| l.to_others.clone()),
        progress: engines.iter().map(|_| Mutex::new(None)).collect(),
        op_limit: params.op_limit.unwrap_or_else(crate::job_gate::op_limit),
    });
    let reporter = params.progress_every.map(|every| {
        let shared = Arc::clone(&shared);
        tokio::spawn(report_progress(every, shared))
    });

    let watcher = params.interrupt.take().map(|mut stop| {
        let shared = Arc::clone(&shared);
        tokio::spawn(async move {
            if stop.wait_for(|s| *s).await.is_ok() {
                shared.fail("interrupted".to_string());
            }
        })
    });

    let listener = params.link.take().map(|link| {
        let shared = Arc::clone(&shared);
        tokio::spawn(listen_to_others(link.from_others, shared))
    });

    let mut handles = Vec::new();
    for (slot, (setup, plan, core, data)) in engines.into_iter().enumerate() {
        let shared = Arc::clone(&shared);
        let target = params.target.clone();
        let continue_on_error = params.continue_on_error;
        handles.push(tokio::spawn(engine_task(
            slot,
            setup,
            plan,
            core,
            data,
            shared,
            target,
            continue_on_error,
        )));
    }
    let mut runs = Vec::new();
    for h in handles {
        runs.push(
            h.await
                .map_err(|e| anyhow!("an engine task failed: {e}"))??,
        );
    }
    if let Some(r) = reporter {
        r.abort();
    }
    let error = shared
        .first_error
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    let cannot_keep_up = shared.together.as_ref().and_then(|t| {
        let first = t.too_slow.lock().unwrap_or_else(|e| e.into_inner());
        first.clone()
    });
    // Close the collector's channel and collect the records.
    for w in watcher.into_iter().chain(listener) {
        w.abort();
        let _ = w.await;
    }
    drop(shared);
    let (records, log_error) = collector
        .join()
        .map_err(|_| anyhow!("the log thread panicked"))?;
    for r in records {
        if let Some(run) = runs
            .iter_mut()
            .find(|x| x.engine == r.engine && x.guest_of.is_some() == r.guest)
        {
            run.end_ns = run.end_ns.max(r.end_ns);
            run.ops.push(r);
        }
    }
    Ok(RealOutcome {
        runs,
        error,
        cannot_keep_up,
        log_error: log_error.map(|e| format!("the replay log could not be written: {e:#}")),
        started_at_ns,
    })
}

#[allow(clippy::too_many_arguments)]
async fn engine_task(
    slot: usize,
    setup: EngineSetup,
    plan: Arc<EnginePlan>,
    mut core: EngineCore,
    mut data: PrepQueue,
    shared: Arc<Shared>,
    target: String,
    continue_on_error: bool,
) -> Result<EngineRun> {
    let folder = setup.folder(&target);
    // What this engine publishes on every pass for the progress reports, which take samples from it on their own timer
    let limit = shared.together.as_ref().map(|t| {
        let (_, end) = t.stretch.range();
        super::progress::Limit {
            stretch_end_ns: end,
            limit_ns: t.stretch.limit_ns(0),
            max_slowdown: t.stretch.max_slowdown,
        }
    });
    // Operations under way, by their recorded end on this clock (due time plus recorded length)
    let mut running: BTreeSet<(i64, u32)> = BTreeSet::new();
    let publish = |core: &EngineCore, running: &BTreeSet<(i64, u32)>, finished: bool| {
        if setup.guest_of.is_some() {
            return;
        }
        let (last_delay_ns, next_load_rec_start_ns) = core.schedule_state();
        *shared.progress[slot]
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(super::progress::EngineState {
            engine: setup.number,
            done: core.done() as u64,
            planned: plan.planned_ops() as u64,
            delay_ns: setup.delay_ns,
            last_delay_ns,
            next_load_rec_start_ns,
            oldest_running_end_ns: running.first().map(|r| r.0),
            finished,
            limit,
        });
    };
    let (dtx, mut drx) = mpsc::unbounded_channel::<Done>();
    let mut tasks: tokio::task::JoinSet<()> = tokio::task::JoinSet::new();
    let timer = PreciseTimer::global();
    let mut abort_rx = shared.abort_tx.subscribe();

    let mut starts: Vec<StartOp> = Vec::new();
    let mut run = EngineRun {
        engine: setup.number,
        start_point_ns: setup.start_point_ns,
        delay_ns: setup.delay_ns,
        planned_ops: plan.planned_ops() as u64,
        excluded_loads: plan.excluded_loads as u64,
        guest_of: setup.guest_of,
        ..Default::default()
    };
    let mut stuck = false;
    // With a stretch: this engine has finished its own, and what the engines do together
    let together = shared.together.as_ref();
    // A guest stops with the others, but has no stretch of its own to finish
    let limit = together
        .filter(|_| setup.guest_of.is_none())
        .map(|t| t.stretch.limit_ns(setup.delay_ns));
    let mut stretch_done = false;
    let mut given_up = false;
    let mut all_stop = together.map(|t| t.stop.subscribe());

    'outer: loop {
        // Keep the data of the next writes being prepared.
        data.refill(&core, &shared.prep);
        if shared.abort.load(Ordering::SeqCst) {
            break;
        }
        let now = shared.now_ns();
        if let (Some(t), Some(limit), false) = (together, limit, stretch_done) {
            match core.stretch_end() {
                Some(end) if end <= now && end <= limit => {
                    stretch_done = true;
                    t.finished(now);
                }
                _ if now >= limit && !given_up => t.too_slow(setup.number),
                _ => {}
            }
        }
        match all_stop.as_mut().map(|s| *s.borrow_and_update()) {
            Some(AllStop::Finished(at)) => core.stop_at(at),
            Some(AllStop::GiveUp) => {
                given_up = true;
                core.give_up();
            }
            _ => {}
        }
        starts.clear();
        core.advance(now, &mut starts);
        for s in &starts {
            let row = *plan.row(s.op);
            running.insert((s.due + (row.end - row.start), s.op));
            let uri = format!("{folder}/{}", plan.trace.object_name(row.object));
            let prep = (row.kind == OpKind::Write)
                .then(|| data.take(s.op, row.bytes as usize, s.due, &shared.prep));
            let shared = Arc::clone(&shared);
            let dtx = dtx.clone();
            let start_op = *s;
            let engine = setup.number;
            let guest = setup.guest_of.is_some();
            let of_moved = plan.is_of_moved(s.op);
            let request_load = plan.request_load(s.op);
            let recorded_ns = plan.belongs_to(s.op);
            tasks.spawn(async move {
                let mut record = run_one(&shared, engine, start_op, row, uri, prep).await;
                record.recorded_ns = recorded_ns;
                record.guest = guest;
                record.of_moved = of_moved;
                // A write: the load of its request
                if let Some(load) = request_load {
                    record.load = load;
                }
                let _ = dtx.send(Done {
                    op: start_op.op,
                    record,
                });
            });
        }
        publish(&core, &running, false);
        if core.is_finished() {
            break;
        }
        if core.is_stuck() {
            stuck = true;
            break;
        }
        // Wait for a completion or the next wake-up.
        let wake = match (
            core.next_wake(),
            limit.filter(|_| !stretch_done && !given_up),
        ) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        };
        let told = async {
            match all_stop.as_mut() {
                // The sender lives as long as the engines do.
                Some(s) => {
                    let _ = s.changed().await;
                }
                None => std::future::pending::<()>().await,
            }
        };
        let sleep = async {
            match wake {
                Some(t) => {
                    timer
                        .sleep_until(shared.t0 + Duration::from_nanos(t.max(0) as u64))
                        .await
                }
                None => std::future::pending::<()>().await,
            }
        };
        tokio::select! {
            biased;
            _ = abort_rx.wait_for(|stopped| *stopped) => break 'outer,
            done = drx.recv() => {
                let mut batch = Vec::new();
                if let Some(d) = done { batch.push(d); }
                while let Ok(d) = drx.try_recv() { batch.push(d); }
                for d in batch {
                    running.retain(|r| r.1 != d.op);
                    core.completed(d.op, d.record.end_ns);
                    if let Some(err) = &d.record.error {
                        if !continue_on_error {
                            shared.fail(format!(
                                "engine {:04}: operation {} on '{}' (trace row {}) failed: {err}",
                                setup.number, d.record.kind.name(),
                                plan.trace.object_name(plan.row(d.op).object),
                                d.record.idx
                            ));
                        }
                    }
                    let _ = shared.collector.lock().unwrap_or_else(|e| e.into_inner()).send(d.record);
                }
            }
            // Finished tasks are taken out here. One that panicked has sent no result, and without this
            // the engine would wait for it for ever.
            ended = tasks.join_next(), if !tasks.is_empty() => {
                if let Some(Err(e)) = ended {
                    shared.fail(format!("engine {:04}: an operation crashed: {e}", setup.number));
                }
            }
            _ = told => {}
            _ = sleep => {}
        }
    }
    // The trace ended together with the stretch, or a little before the time of its end had come.
    if let (Some(t), false, false) = (together, stretch_done, given_up) {
        if core.is_finished() && core.stretch_end().is_some() {
            t.finished(shared.now_ns().max(core.stretch_end().unwrap_or(0)));
        }
    }
    let left_at = shared.now_ns();
    // Nothing is left running: after a stop, abort what is in flight; otherwise all is done.
    if shared.abort.load(Ordering::SeqCst) || stuck {
        tasks.abort_all();
    }
    while tasks.join_next().await.is_some() {}
    // Operations that finished while we were leaving.
    while let Ok(d) = drx.try_recv() {
        core.completed(d.op, d.record.end_ns);
        let _ = shared
            .collector
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .send(d.record);
    }
    if stuck {
        shared.fail(format!(
            "engine {:04}: the replay cannot make progress ({} of {} operations done)",
            setup.number,
            core.done(),
            plan.total_ops()
        ));
    }
    run.finished = core.is_finished() && !given_up && !shared.abort.load(Ordering::SeqCst);
    publish(&core, &BTreeSet::new(), run.finished);
    run.stretch_begin_ns = core.stretch_begin().filter(|t| *t <= left_at);
    run.stretch_end_ns = core.stretch_end().filter(|t| *t <= left_at || run.finished);
    run.stopped_at_ns = (!run.finished).then_some(left_at);
    // A guest's loads are its home engine's; it has none of its own.
    let guest = plan
        .cfg
        .moved
        .is_some_and(|m| m.role == super::core::MovedRole::Guest);
    for (k, l) in plan.loads().iter().enumerate().filter(|_| !guest) {
        if let Some(start) = core.load_start(k as u32) {
            run.loads.push(LoadRecord {
                recompute_ns: l.recompute_ns,
                engine: setup.number,
                number: l.number,
                moved: l.moved,
                bytes: plan.load_bytes(k),
                reads: l.reads(),
                start_ns: start,
                recorded_start_ns: l.rec_start,
                recorded_end_ns: l.rec_end,
                end_ns: core.load_end(k as u32),
            });
        }
    }
    for (p, due) in core.due_unstarted_writes() {
        let row = plan.row(p);
        run.unstarted_writes.push(UnstartedWrite {
            engine: setup.number,
            idx: row.idx,
            due_ns: due,
            bytes: row.bytes,
        });
    }
    Ok(run)
}

/// A storage call within the job's time limit (B-005). In an agent the job gate applies it to every storage operation;
/// elsewhere (a run of its own, a test store) it is applied here. Past it, the call fails, naming itself.
async fn limited(
    shared: &Shared,
    name: &'static str,
    uri: &str,
    call: impl std::future::Future<Output = Result<()>>,
) -> Result<()> {
    if crate::job_gate::limit_outside_gate().is_none() {
        return call.await;
    }
    let limit = shared.op_limit;
    tokio::time::timeout(limit, call).await.unwrap_or_else(|_| {
        Err(anyhow!(
            "storage operation {name} on {uri} took longer than its time limit of {} s (op_timeout_secs)",
            limit.as_secs_f64()
        ))
    })
}

/// Do one operation; the start is taken just before the I/O call, the end just after it.
async fn run_one(
    shared: &Shared,
    engine: u32,
    s: StartOp,
    row: super::trace::TraceRow,
    uri: String,
    prep: Option<Prepared>,
) -> OpRecord {
    let mut data_wait_ns = 0;
    let (start_ns, end_ns, result) = match row.kind {
        OpKind::Read if shared.store.blocks_its_thread(&uri) => {
            // A local read may block its thread in a system call: it runs in a blocking thread of the job, which owns
            // the buffer; past the time limit the thread is a leftover, and the buffer stays with it (B-005).
            let buf = shared.read_pool.acquire(row.bytes as usize);
            let store = Arc::clone(&shared.store);
            let handle = tokio::runtime::Handle::current();
            let u = uri.clone();
            let start = shared.now_ns();
            let r = crate::job_gate::blocking_op(
                "read",
                || uri.clone(),
                move || {
                    let mut buf = buf;
                    handle.block_on(store.read_into(&u, buf.as_mut_slice()))
                },
            )
            .await;
            (start, shared.now_ns(), r.and_then(|r| r))
        }
        OpKind::Read => {
            let mut buf = shared.read_pool.acquire(row.bytes as usize);
            let start = shared.now_ns();
            let r = limited(
                shared,
                "read",
                &uri,
                shared.store.read_into(&uri, buf.as_mut_slice()),
            )
            .await;
            (start, shared.now_ns(), r)
        }
        OpKind::Write => {
            let asked = shared.now_ns();
            let data = match prep {
                Some(p) => p.data().await,
                None => Err(anyhow!("write without data")),
            };
            match data {
                Ok(data) => {
                    let start = shared.now_ns();
                    data_wait_ns = start - asked;
                    let r = limited(shared, "write", &uri, shared.store.write(&uri, data)).await;
                    (start, shared.now_ns(), r)
                }
                Err(e) => {
                    let t = shared.now_ns();
                    (t, t, Err(e))
                }
            }
        }
        OpKind::Delete => {
            let start = shared.now_ns();
            let r = limited(shared, "delete", &uri, shared.store.delete(&uri)).await;
            (start, shared.now_ns(), r)
        }
    };
    OpRecord {
        engine,
        gpu: row.gpu,
        idx: row.idx,
        kind: row.kind,
        load: row.load,
        recorded_ns: 0, // the caller knows it
        due_ns: s.due,
        ready_ns: s.ready.max(0),
        could_start_ns: s.could_start.max(0),
        start_ns,
        end_ns,
        bytes: row.bytes,
        data_wait_ns,
        error: result.err().map(|e| format!("{e:#}")),
        guest: false,
        of_moved: false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine_replay::buffers::Memory;
    use crate::engine_replay::trace::{parse_trace, TraceOptions};

    const AHEAD: usize = 8;

    /// Eight writes are expected at 1 to 8 s, and all wait for a generator that is busy. One of them starts now after all: its data comes
    /// next, before that of the writes that are due later.
    #[test]
    fn a_write_that_starts_while_its_data_waits_is_served_next() {
        let mut text = String::from("idx\tthread\top\tbytes\tfile\tstart\tduration_ns\n");
        for i in 0..8 {
            let bytes = 100 + i;
            text += &format!("{i}\t0\tPUT\t{bytes}\to{i}\t2030-01-01T00:00:0{i}Z\t1\n");
        }
        let trace = parse_trace(text.as_bytes(), TraceOptions::default()).unwrap();
        let cfg = CoreConfig {
            reads: 1,
            writes: 4,
            timing: Timing::Paced,
            start_point: 0,
            delay: 1_000_000_000,
            stop_issuing_at: None,
            stretch: None,
            moved: None,
        };
        let plan = Arc::new(EnginePlan::build(Arc::new(trace), cfg).unwrap());
        let core = EngineCore::new(Arc::clone(&plan));
        let order = Arc::new(Mutex::new(Vec::new()));
        let gate = Arc::new(Mutex::new(()));
        let closed = gate.lock().unwrap();
        let (o, g) = (Arc::clone(&order), Arc::clone(&gate));
        let fill = move |b: &mut [u8], _: u64| {
            drop(g.lock().unwrap());
            o.lock().unwrap().push(b.len());
            Ok(())
        };
        let prep = WritePrep::start(1, 10, 4096, Arc::new(fill));
        let busy = prep.request(1, i64::MIN);
        while prep.waiting() > 0 {
            std::thread::yield_now();
        }
        let mut data = PrepQueue::new(&plan, AHEAD);
        data.refill(&core, &prep);
        assert_eq!(prep.waiting(), 8);
        let sixth = data.take(5, 105, 0, &prep);
        drop(closed);
        prep.wait_until_ready().unwrap();
        assert_eq!(
            *order.lock().unwrap(),
            [1, 105, 100, 101, 102, 103, 104, 106, 107]
        );
        drop((busy, sixth));
    }

    /// A later write can start before an earlier one, which waits for its object. If its data had not been asked for
    /// yet, it must not be asked for again later: with eight such writes no data would be prepared ahead any more.
    #[test]
    fn a_write_that_starts_early_leaves_no_buffer_behind() {
        let n = 4 * AHEAD as u32;
        let mut text = String::from("idx\tthread\top\tbytes\tfile\tstart\tduration_ns\n");
        for i in 0..n {
            text += &format!("{i}\t0\tPUT\t100\to{i}\t2030-01-01T00:00:00.{i:09}Z\t1\n");
        }
        let trace = parse_trace(text.as_bytes(), TraceOptions::default()).unwrap();
        let cfg = CoreConfig {
            reads: 1,
            writes: 4,
            timing: Timing::Paced,
            start_point: 0,
            delay: 0,
            stop_issuing_at: None,
            stretch: None,
            moved: None,
        };
        let plan = Arc::new(EnginePlan::build(Arc::new(trace), cfg).unwrap());
        let core = EngineCore::new(Arc::clone(&plan));
        let prep = WritePrep::for_memory(&Memory::new(1, 1, n as usize, AHEAD, 0, 100));
        let mut data = PrepQueue::new(&plan, AHEAD);
        data.refill(&core, &prep);
        // The last writes start first, before their turn.
        for p in (n / 2..n).rev() {
            data.take(p, 100, 0, &prep);
            data.refill(&core, &prep);
        }
        for p in 0..n / 2 {
            assert!(
                data.prepared.contains_key(&p),
                "write {p} has no data ahead"
            );
            data.take(p, 100, 0, &prep);
            data.refill(&core, &prep);
        }
        assert!(data.prepared.is_empty(), "buffers that nobody will take");
        assert!(data.early.is_empty());
    }
}
