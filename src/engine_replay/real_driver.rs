//! The real driver: [`EngineCore`] on the actual clock and real storage.
//!
//! One async task per engine. The engine task asks the core what to start, spawns each operation
//! as its own task, waits for a completion or for the core's next wake-up (on the shared
//! [`PreciseTimer`]), and gives the core the completion times. Actual times are taken next to the
//! I/O call: the start just before it, the end just after it. Nothing on the way to the call waits
//! for report or log work: finished operations are sent to a collector thread, which keeps them
//! for the report and writes the replay log through a buffer.

use super::buffers::{BufferPool, Memory, Prepared, WritePrep};
use super::core::{CoreConfig, EngineCore, EnginePlan, StartOp, Timing};
use super::report::ReplayLog;
use super::store::EngineStore;
use super::trace::{objects_present_at, OpKind, Trace};
use super::{EngineRun, LoadRecord, OpRecord, UnstartedWrite};
use crate::constants::ENGINE_WRITE_PREP_AHEAD;
use crate::precise_timer::PreciseTimer;
use anyhow::{anyhow, bail, Result};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, watch};

/// One engine to run.
#[derive(Debug, Clone, Copy)]
pub struct EngineSetup {
    /// Engine number, from 1 (the folder `engine-0001`)
    pub number: u32,
    /// Starting point, ns since the start of the trace
    pub start_point_ns: i64,
}

/// What a real run needs.
pub struct RealParams {
    pub trace: Arc<Trace>,
    pub engines: Vec<EngineSetup>,
    pub timing: Timing,
    pub reads: usize,
    pub writes: usize,
    /// Nothing becomes due from this time after the start on (warm-up plus duration)
    pub stop_issuing_at: Option<Duration>,
    /// Target URI; engine `n` uses `<target>/engine-NNNN/`
    pub target: String,
    pub continue_on_error: bool,
    pub log_path: Option<PathBuf>,
}

impl RealParams {
    /// The buffers this run uses.
    pub fn memory(&self) -> Memory {
        Memory::new(
            self.engines.len(),
            self.reads,
            self.writes,
            self.trace.largest(OpKind::Read) as usize,
            self.trace.largest(OpKind::Write) as usize,
        )
    }
}

/// What a real run produced.
pub struct RealOutcome {
    pub runs: Vec<EngineRun>,
    /// The error that stopped the replay (the first failed operation), if any
    pub error: Option<String>,
}

/// URI of the folder of engine `number`.
pub fn engine_folder(target: &str, number: u32) -> String {
    format!("{}/engine-{:04}", target.trim_end_matches('/'), number)
}

/// Check, with metadata only, that each engine's folder holds exactly the objects present at its
/// starting point, with their sizes (the expected set comes from the trace). Errors name the
/// engine, the count and the first name.
pub async fn verify_start_state(
    store: &dyn EngineStore,
    trace: &Trace,
    target: &str,
    engines: &[EngineSetup],
) -> Result<()> {
    for e in engines {
        let expected = objects_present_at(trace, e.start_point_ns);
        let folder = engine_folder(target, e.number);
        let mut missing: Vec<&str> = Vec::new();
        let mut wrong_size: Vec<(&str, u64, u64)> = Vec::new();
        for o in &expected {
            match store.size_of(&format!("{folder}/{}", o.name)).await? {
                None => missing.push(&o.name),
                Some(s) if s != o.bytes => wrong_size.push((&o.name, o.bytes, s)),
                Some(_) => {}
            }
        }
        if let Some(first) = missing.first() {
            bail!(
                "engine {:04}: {} of the {} objects present at its starting point are missing from {folder}, the first is '{first}'; nothing was started",
                e.number,
                missing.len(),
                expected.len()
            );
        }
        if let Some((name, want, got)) = wrong_size.first() {
            bail!(
                "engine {:04}: {} objects in {folder} have the wrong size, the first is '{name}' ({got} bytes, expected {want}); nothing was started",
                e.number,
                wrong_size.len()
            );
        }
        let names: HashSet<&str> = expected.iter().map(|o| o.name.as_str()).collect();
        let present = store.names_in(&folder).await?;
        let unexpected: Vec<&String> = present
            .iter()
            .filter(|n| !names.contains(n.as_str()))
            .collect();
        if let Some(first) = unexpected.first() {
            bail!(
                "engine {:04}: {} objects in {folder} are not present at its starting point in the trace, the first is '{first}'; a delete or rewrite would meet a state the trace does not have; nothing was started",
                e.number,
                unexpected.len()
            );
        }
    }
    Ok(())
}

/// Result of one operation task.
struct Done {
    op: u32,
    record: OpRecord,
}

struct Shared {
    store: Arc<dyn EngineStore>,
    read_pool: BufferPool,
    prep: Arc<WritePrep>,
    t0: Instant,
    abort: AtomicBool,
    abort_tx: watch::Sender<bool>,
    first_error: Mutex<Option<String>>,
    collector: Mutex<std::sync::mpsc::Sender<OpRecord>>,
}

impl Shared {
    fn now_ns(&self) -> i64 {
        self.t0.elapsed().as_nanos() as i64
    }

    fn fail(&self, message: String) {
        let mut slot = self.first_error.lock().unwrap_or_else(|e| e.into_inner());
        if slot.is_none() {
            *slot = Some(message);
        }
        self.abort.store(true, Ordering::SeqCst);
        self.abort_tx.send_replace(true);
    }
}

/// Run the engines on the real clock against `store`.
///
/// The caller has checked the start state ([`verify_start_state`]); the clock starts here.
pub async fn run_real(params: RealParams, store: Arc<dyn EngineStore>) -> Result<RealOutcome> {
    // Plans are built before the clock starts.
    let mut plans = Vec::new();
    for e in &params.engines {
        let cfg = CoreConfig {
            reads: params.reads,
            writes: params.writes,
            timing: params.timing,
            start_point: e.start_point_ns,
            stop_issuing_at: params.stop_issuing_at.map(|d| d.as_nanos() as i64),
        };
        plans.push((
            *e,
            Arc::new(EnginePlan::build(Arc::clone(&params.trace), cfg)?),
        ));
    }

    // So are the buffers: no read pays for fresh memory.
    let memory = params.memory();
    let read_pool = BufferPool::with_buffers(memory.read_buffers, memory.read_buffer_bytes);
    let prep = WritePrep::for_memory(&memory);

    let (ctx, crx) = std::sync::mpsc::channel::<OpRecord>();
    let log_path = params.log_path.clone();
    let collector = std::thread::Builder::new()
        .name("sai3-replay-collector".to_string())
        .spawn(move || -> Result<Vec<OpRecord>> {
            let mut log = match &log_path {
                Some(p) => Some(ReplayLog::create(p)?),
                None => None,
            };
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
            if let Some(l) = log {
                l.finish()?;
            }
            match log_error {
                Some(e) => Err(e),
                None => Ok(all),
            }
        })?;

    let shared = Arc::new(Shared {
        store,
        read_pool,
        prep,
        t0: Instant::now(),
        abort: AtomicBool::new(false),
        abort_tx: watch::channel(false).0,
        first_error: Mutex::new(None),
        collector: Mutex::new(ctx),
    });

    let mut handles = Vec::new();
    for (setup, plan) in plans {
        let shared = Arc::clone(&shared);
        let target = params.target.clone();
        let continue_on_error = params.continue_on_error;
        handles.push(tokio::spawn(engine_task(
            setup,
            plan,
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
    let error = shared
        .first_error
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    // Close the collector's channel and collect the records.
    drop(shared);
    let records = collector
        .join()
        .map_err(|_| anyhow!("the log thread panicked"))??;
    for r in records {
        if let Some(run) = runs.iter_mut().find(|x| x.engine == r.engine) {
            run.end_ns = run.end_ns.max(r.end_ns);
            run.ops.push(r);
        }
    }
    Ok(RealOutcome { runs, error })
}

async fn engine_task(
    setup: EngineSetup,
    plan: Arc<EnginePlan>,
    shared: Arc<Shared>,
    target: String,
    continue_on_error: bool,
) -> Result<EngineRun> {
    let folder = engine_folder(&target, setup.number);
    let mut core = EngineCore::new(Arc::clone(&plan));
    let (dtx, mut drx) = mpsc::unbounded_channel::<Done>();
    let mut tasks: tokio::task::JoinSet<()> = tokio::task::JoinSet::new();
    let timer = PreciseTimer::global();
    let mut abort_rx = shared.abort_tx.subscribe();

    // Writes in recorded order, for preparing data ahead.
    let write_ops: Vec<u32> = (0..plan.total_ops() as u32)
        .filter(|&p| plan.row(p).kind == OpKind::Write)
        .collect();
    let mut cursor = 0usize;
    let mut prepared: HashMap<u32, Prepared> = HashMap::new();
    let mut starts: Vec<StartOp> = Vec::new();
    let mut run = EngineRun {
        engine: setup.number,
        start_point_ns: setup.start_point_ns,
        planned_ops: plan.total_ops() as u64,
        excluded_loads: plan.excluded_loads as u64,
        ..Default::default()
    };
    let mut stuck = false;

    'outer: loop {
        // Keep the data of the next writes being prepared.
        while prepared.len() < ENGINE_WRITE_PREP_AHEAD && cursor < write_ops.len() {
            let p = write_ops[cursor];
            cursor += 1;
            prepared.insert(p, shared.prep.request(plan.row(p).bytes as usize));
        }
        if shared.abort.load(Ordering::SeqCst) {
            break;
        }
        let now = shared.now_ns();
        starts.clear();
        core.advance(now, &mut starts);
        for s in &starts {
            let row = *plan.row(s.op);
            let uri = format!("{folder}/{}", plan.trace.object_name(row.object));
            let prep = if row.kind == OpKind::Write {
                Some(
                    prepared
                        .remove(&s.op)
                        .unwrap_or_else(|| shared.prep.request(row.bytes as usize)),
                )
            } else {
                None
            };
            let shared = Arc::clone(&shared);
            let dtx = dtx.clone();
            let start_op = *s;
            let engine = setup.number;
            tasks.spawn(async move {
                let record = run_one(&shared, engine, start_op, row, uri, prep).await;
                let _ = dtx.send(Done {
                    op: start_op.op,
                    record,
                });
            });
        }
        if core.is_finished() {
            break;
        }
        if core.is_stuck() {
            stuck = true;
            break;
        }
        // Wait for a completion or the next wake-up.
        let wake = core.next_wake();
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
            _ = sleep => {}
        }
    }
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
    run.finished = core.is_finished() && !shared.abort.load(Ordering::SeqCst);
    for (k, l) in plan.loads().iter().enumerate() {
        if let Some(start) = core.load_start(k as u32) {
            run.loads.push(LoadRecord {
                engine: setup.number,
                number: l.number,
                reads: l.reads(),
                start_ns: start,
                recorded_start_ns: l.rec_start,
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
        OpKind::Read => {
            let mut buf = shared.read_pool.acquire(row.bytes as usize);
            let start = shared.now_ns();
            let r = shared.store.read_into(&uri, buf.as_mut_slice()).await;
            (start, shared.now_ns(), r)
        }
        OpKind::Write => {
            let asked = shared.now_ns();
            let data = match prep {
                Some(p) => p
                    .await
                    .map_err(|_| anyhow!("write data was not prepared"))
                    .and_then(|r| r),
                None => Err(anyhow!("write without data")),
            };
            match data {
                Ok(data) => {
                    let start = shared.now_ns();
                    data_wait_ns = start - asked;
                    let r = shared.store.write(&uri, data).await;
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
            let r = shared.store.delete(&uri).await;
            (start, shared.now_ns(), r)
        }
    };
    OpRecord {
        engine,
        idx: row.idx,
        kind: row.kind,
        load: row.load,
        due_ns: s.due,
        ready_ns: s.ready.max(0),
        could_start_ns: s.could_start.max(0),
        start_ns,
        end_ns,
        bytes: row.bytes,
        data_wait_ns,
        error: result.err().map(|e| format!("{e:#}")),
    }
}
