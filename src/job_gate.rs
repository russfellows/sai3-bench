//! Stops a distributed job for real, and knows when nothing of it can touch the storage any more.
//!
//! An agent runs one job at a time. Every storage operation of the job passes the gate ([`GatedStore`],
//! [`JobGate::run_command`]), and every task the job starts is started with [`spawn`]. When the job has to stop:
//!
//! 1. the gate closes: no operation starts any more, a task that wants to start one waits at the gate;
//! 2. operations already under way may finish, for up to [`JOB_STOP_GRACE`];
//! 3. then the tasks of the job are ended and what is left of its operations is cut off. Work that cannot be cut off (a
//!    blocking thread) is given up: it is counted apart from then on, and the gate says so (B-005). Only then does the
//!    gate open for the next job.
//!
//! Every operation also has a time limit ([`DEFAULT_OP_TIMEOUT_SECS`], or the job's `op_timeout_secs`): past it, it fails
//! with an error that names it and its object.
//!
//! A future that is dropped (for example after a timeout) does not always end the operation below it: file operations
//! run on in their blocking thread. So the rest of such an operation is moved to a task of its own and counted until it
//! returns.
//!
//! Outside an agent the gate is not used ([`enable`] is never called): stores are returned as they are.

use crate::constants::{
    CUSTOM_COMMAND_KILL_DELAY, DEFAULT_OP_TIMEOUT_SECS, JOB_STOP_GRACE, JOB_STOP_POLL_INTERVAL,
    JOB_STOP_REPORT_INTERVAL, LISTING_READ_AHEAD, NEVER_ANSWERS_ENV, PRE_STAT_ROUNDS,
};
use anyhow::Result;
use bytes::Bytes;
use futures::Stream;
use s3dlio::object_store::{
    CompressionConfig, HeadMetadata, ObjectMetadata, ObjectProperties, ObjectStore, ObjectWriter,
    ReceiveProgress, TransferReport, WriterOptions,
};
use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::task::{Context, Poll};
use std::time::Instant;
use tokio::sync::watch;
use tokio::task::{AbortHandle, JoinHandle};
use tracing::{info, warn};

/// The gate of this process. An agent runs one job at a time, so one is enough.
static GATE: LazyLock<Arc<JobGate>> = LazyLock::new(|| Arc::new(JobGate::default()));
static ENABLED: AtomicBool = AtomicBool::new(false);

/// Use the gate for every store created from now on (called once, when an agent starts). In a build with the feature
/// `test-hooks` (for tests of the whole program, never in a release), [`NEVER_ANSWERS_ENV`] chooses operations that
/// never answer; a malformed choice is an error.
pub fn enable() -> Result<()> {
    ENABLED.store(true, Ordering::SeqCst);
    #[cfg(not(feature = "test-hooks"))]
    if std::env::var_os(NEVER_ANSWERS_ENV).is_some() {
        warn!("{NEVER_ANSWERS_ENV} is set but ignored: this build has no test hooks (feature test-hooks)");
    }
    #[cfg(feature = "test-hooks")]
    if let Ok(chosen) = std::env::var(NEVER_ANSWERS_ENV) {
        let chosen = parse_never_answers(&chosen)?;
        warn!("{NEVER_ANSWERS_ENV}: these storage operations never answer: {chosen:?} (for tests only)");
        *GATE.never_answers.lock().expect("gate") = chosen;
    }
    Ok(())
}

/// One choice of [`NEVER_ANSWERS_ENV`]: operation `op` on an object whose name contains `text` never answers, or answers
/// `late` (for tests only)
#[derive(Debug, Clone, PartialEq)]
pub struct Hook {
    pub op: String,
    pub text: String,
    pub late: Option<std::time::Duration>,
}

/// `OP:TEXT[@SECS],...` of [`NEVER_ANSWERS_ENV`]: every entry needs both parts, and SECS a number.
pub fn parse_never_answers(text: &str) -> Result<Vec<Hook>> {
    text.split(',')
        .map(|c| {
            let (choice, late) = match c.split_once('@') {
                Some((choice, secs)) => match secs.parse::<f64>() {
                    Ok(s) if s >= 0.0 && s.is_finite() => {
                        (choice, Some(std::time::Duration::from_secs_f64(s)))
                    }
                    _ => anyhow::bail!(
                        "{NEVER_ANSWERS_ENV}: '{c}': '{secs}' is not a number of seconds"
                    ),
                },
                None => (c, None),
            };
            match choice.split_once(':') {
                Some((o, t)) if !o.is_empty() && !t.is_empty() => Ok(Hook {
                    op: o.to_string(),
                    text: t.to_string(),
                    late,
                }),
                _ => anyhow::bail!("{NEVER_ANSWERS_ENV}: '{c}' is not OP:TEXT or OP:TEXT@SECS"),
            }
        })
        .collect()
}

/// The time limit of a storage operation in this process (see [`JobGate::set_op_limit`])
pub fn op_limit() -> std::time::Duration {
    GATE.op_limit()
}

/// The limit a caller applies itself where the gate does not (outside an agent); None in an agent, whose gate applies
/// the limit to every storage operation
pub fn limit_outside_gate() -> Option<std::time::Duration> {
    (!ENABLED.load(Ordering::SeqCst)).then(op_limit)
}

thread_local! {
    /// This thread runs a storage operation of the gate in its blocking pool: the store's calls in it pass the gate
    /// once, not twice.
    static IN_BLOCKING_OP: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Marks this thread as running a storage operation of the gate until dropped, also when the work panics.
struct InBlockingOp;

impl InBlockingOp {
    fn set() -> Self {
        IN_BLOCKING_OP.set(true);
        InBlockingOp
    }
}

impl Drop for InBlockingOp {
    fn drop(&mut self) {
        IN_BLOCKING_OP.set(false);
    }
}

/// Storage work `f` that may block in a system call (a local file) in a blocking thread of the job, within the job's
/// time limit. Past it the error names `op` and `what()`, and the thread is a leftover until it returns; whatever it
/// owns (a buffer) stays with it.
pub async fn blocking_op<T: Send + 'static>(
    op: &'static str,
    what: impl FnOnce() -> String,
    f: impl FnOnce() -> T + Send + 'static,
) -> Result<T> {
    GATE.blocking_op(op, what, f).await
}

/// A job begins: its count of operations set aside starts at 0, and its time limit of every storage operation is
/// `secs` (None: the default). Once per job, not per stage.
pub fn begin_job(secs: Option<u64>) {
    GATE.left_over_in_job.store(0, Ordering::SeqCst);
    set_op_limit_for_job(secs);
}

/// The time limit of every storage operation of the job; None: the default. The job's counts stay.
pub fn set_op_limit_for_job(secs: Option<u64>) {
    GATE.set_op_limit(std::time::Duration::from_secs(
        secs.unwrap_or(DEFAULT_OP_TIMEOUT_SECS),
    ));
}

/// The gate of this process
pub fn gate() -> &'static Arc<JobGate> {
    &GATE
}

/// Put `store` (for `uri`) behind the gate of this process, if the gate is in use.
pub fn gated(store: Box<dyn ObjectStore>, uri: &str) -> Box<dyn ObjectStore> {
    if ENABLED.load(Ordering::SeqCst) {
        Box::new(GatedStore::new(
            store,
            Arc::clone(&GATE),
            store_is_local(uri),
        ))
    } else {
        store
    }
}

/// [`gated`] for a store of several endpoints (object storage), whose calls do not block a thread
pub fn gated_remote(store: Box<dyn ObjectStore>) -> Box<dyn ObjectStore> {
    gated(store, "")
}

/// Like `tokio::spawn`, for a task that belongs to the running job: it is ended with the job, and the job is not over
/// before the task is.
pub fn spawn<F>(future: F) -> JoinHandle<F::Output>
where
    F: Future + Send + 'static,
    F::Output: Send + 'static,
{
    GATE.spawn(future)
}

/// Like [`spawn`], but for a task on local files, on a thread of its own with a small runtime of its own: timers and blocking
/// calls, no network. (In a runtime shared by all, every blocking call passes one queue, which allows some 35,000 a second
/// on a large machine.) What the task leaves under way when it ends goes on, and the thread stays for it.
pub fn spawn_on_own_thread<F>(future: F) -> JoinHandle<F::Output>
where
    F: Future + Send + 'static,
    F::Output: Send + 'static,
{
    GATE.spawn_on_own_thread(future)
}

/// Like `tokio::task::spawn_blocking`, for work that belongs to the running job (a host's coordination waits, a whole
/// replay host, metadata). It cannot be ended early, so the job waits for it; it is no storage operation and does not
/// count for progress (see [`blocking_op`] for storage work).
pub fn spawn_blocking<F, R>(work: F) -> JoinHandle<R>
where
    F: FnOnce() -> R + Send + 'static,
    R: Send + 'static,
{
    GATE.spawn_blocking(work)
}

/// Counts of a job's work under way
#[derive(Debug, Default, Clone)]
struct Counters {
    /// Storage operations under way
    operations: Arc<AtomicUsize>,
    /// Tasks of the job that have not ended, blocking work included
    tasks: Arc<AtomicUsize>,
    /// What is left of operations past their time limit (or given up by their caller), until it returns
    leftovers: Arc<AtomicUsize>,
}

#[derive(Debug)]
pub struct JobGate {
    closed: watch::Sender<bool>,
    counters: Mutex<Counters>,
    /// Work of earlier jobs given up because it could not be ended (it may still reach the storage)
    abandoned: Mutex<Vec<Counters>>,
    handles: Mutex<Vec<AbortHandle>>,
    /// What is left of operations whose caller gave up, running in tasks of their own
    rests: Mutex<Vec<AbortHandle>>,
    /// Validations of a target under way. They belong to no job, so no job waits for them, but none starts meanwhile.
    validations: Arc<AtomicUsize>,
    /// Operations that have ended (successfully or not): how a controller sees progress
    completed: Arc<AtomicU64>,
    /// Operations of the job that passed their time limit (and were set aside as leftovers)
    left_over_in_job: AtomicU64,
    /// Operations cut off by stops, since the agent started
    cut_off: AtomicU64,
    /// Process groups of custom commands that are running
    commands: Mutex<Vec<i32>>,
    /// When the gate was closed
    since: Mutex<Option<Instant>>,
    op_limit_ms: AtomicU64,
    stop_grace_ms: AtomicU64,
    /// For tests (feature `test-hooks`): `op:text` of operations that never answer
    #[cfg_attr(not(any(test, feature = "test-hooks")), allow(dead_code))]
    never_answers: Mutex<Vec<Hook>>,
}

impl Default for JobGate {
    fn default() -> Self {
        Self {
            closed: watch::channel(false).0,
            counters: Mutex::new(Counters::default()),
            abandoned: Mutex::new(Vec::new()),
            handles: Mutex::new(Vec::new()),
            rests: Mutex::new(Vec::new()),
            validations: Arc::new(AtomicUsize::new(0)),
            completed: Arc::new(AtomicU64::new(0)),
            left_over_in_job: AtomicU64::new(0),
            cut_off: AtomicU64::new(0),
            commands: Mutex::new(Vec::new()),
            since: Mutex::new(None),
            op_limit_ms: AtomicU64::new(DEFAULT_OP_TIMEOUT_SECS * 1000),
            stop_grace_ms: AtomicU64::new(JOB_STOP_GRACE.as_millis() as u64),
            never_answers: Mutex::new(Vec::new()),
        }
    }
}

#[derive(Clone, Copy, Debug)]
enum Kind {
    Operation,
    Task,
    Validation,
    Leftover,
}

/// One operation or task, counted until this is dropped (in the counters of the job it was started in)
#[derive(Debug)]
#[must_use]
pub struct Counted {
    counter: Arc<AtomicUsize>,
    /// For an operation: counts it as ended
    completed: Option<Arc<AtomicU64>>,
}

impl Counted {
    fn new(gate: &Arc<JobGate>, kind: Kind) -> Self {
        let counter = gate.counter(kind);
        counter.fetch_add(1, Ordering::SeqCst);
        Self {
            counter,
            completed: matches!(kind, Kind::Operation).then(|| Arc::clone(&gate.completed)),
        }
    }
}

impl Drop for Counted {
    fn drop(&mut self) {
        self.counter.fetch_sub(1, Ordering::SeqCst);
        if let Some(c) = &self.completed {
            c.fetch_add(1, Ordering::SeqCst);
        }
    }
}

impl JobGate {
    fn counter(&self, kind: Kind) -> Arc<AtomicUsize> {
        let c = self.counters.lock().expect("gate");
        match kind {
            Kind::Operation => Arc::clone(&c.operations),
            Kind::Task => Arc::clone(&c.tasks),
            Kind::Leftover => Arc::clone(&c.leftovers),
            Kind::Validation => Arc::clone(&self.validations),
        }
    }

    /// Storage operations of the job under way, those whose caller has given up included (not those given up)
    pub fn operations(&self) -> usize {
        self.counters
            .lock()
            .expect("gate")
            .operations
            .load(Ordering::SeqCst)
    }

    fn tasks(&self) -> usize {
        self.counters
            .lock()
            .expect("gate")
            .tasks
            .load(Ordering::SeqCst)
    }

    /// What is left of operations past their time limit, still under way (each holds what it owns, a buffer)
    pub fn leftovers(&self) -> usize {
        self.counters
            .lock()
            .expect("gate")
            .leftovers
            .load(Ordering::SeqCst)
    }

    /// Operations and tasks of earlier jobs that were given up and have not ended yet
    pub fn abandoned(&self) -> usize {
        let mut a = self.abandoned.lock().expect("gate");
        let left = |c: &Counters| {
            c.operations.load(Ordering::SeqCst)
                + c.tasks.load(Ordering::SeqCst)
                + c.leftovers.load(Ordering::SeqCst)
        };
        a.retain(|c| left(c) > 0);
        a.iter().map(left).sum()
    }

    /// Operations cut off by stops since the agent started (they may go on in the store's own blocking threads)
    pub fn cut_off(&self) -> u64 {
        self.cut_off.load(Ordering::SeqCst)
    }

    /// Operations that have ended since the agent started: progress, as a controller sees it
    pub fn completed(&self) -> u64 {
        self.completed.load(Ordering::SeqCst)
    }

    /// Operations of the job so far that passed their time limit and were set aside
    pub fn left_over_in_job(&self) -> u64 {
        self.left_over_in_job.load(Ordering::SeqCst)
    }

    pub fn op_limit(&self) -> std::time::Duration {
        std::time::Duration::from_millis(self.op_limit_ms.load(Ordering::SeqCst))
    }

    /// The time limit of every storage operation from now on
    pub fn set_op_limit(&self, limit: std::time::Duration) {
        self.op_limit_ms
            .store(limit.as_millis() as u64, Ordering::SeqCst);
    }

    fn stop_grace(&self) -> std::time::Duration {
        std::time::Duration::from_millis(self.stop_grace_ms.load(Ordering::SeqCst))
    }

    /// How long a stopped job's work may take to end before it is cut off
    pub fn set_stop_grace(&self, grace: std::time::Duration) {
        self.stop_grace_ms
            .store(grace.as_millis() as u64, Ordering::SeqCst);
    }

    /// For tests: operations `op:text` (an operation's name and a part of its object) never answer.
    #[cfg(test)]
    pub fn set_never_answers(&self, chosen: &[String]) {
        *self.never_answers.lock().expect("gate") =
            parse_never_answers(&chosen.join(",")).expect("well formed");
    }

    /// For tests: what a chosen operation does instead (never answer, or answer late)
    #[cfg(any(test, feature = "test-hooks"))]
    fn hook(&self, op: &str, what: impl FnOnce() -> String) -> Option<Option<std::time::Duration>> {
        let chosen = self.never_answers.lock().expect("gate");
        if chosen.is_empty() {
            return None;
        }
        let what = what();
        chosen
            .iter()
            .find(|h| h.op == op && what.contains(h.text.as_str()))
            .map(|h| h.late)
    }

    #[cfg(not(any(test, feature = "test-hooks")))]
    fn hook(&self, _: &str, _: impl FnOnce() -> String) -> Option<Option<std::time::Duration>> {
        None
    }

    /// See the function [`blocking_op`].
    pub async fn blocking_op<T: Send + 'static>(
        self: &Arc<Self>,
        op: &'static str,
        what: impl FnOnce() -> String,
        f: impl FnOnce() -> T + Send + 'static,
    ) -> Result<T> {
        // The thread cannot be cut off: it counts as work of the job until it returns (a stop waits for it, then gives
        // it up), apart from the operation, which ends at its limit.
        let thread = Counted::new(self, Kind::Task);
        let (started, has_started) = tokio::sync::oneshot::channel::<()>();
        let work = tokio::task::spawn_blocking(move || {
            let _thread = thread;
            let _in_op = InBlockingOp::set();
            let _ = started.send(());
            f()
        });
        // The time limit starts when the work runs, not while it waits for a thread of the pool.
        let _ = has_started.await;
        self.timed(op, what, async move {
            work.await
                .map_err(|e| anyhow::anyhow!("storage operation {op}: its thread failed: {e}"))
        })
        .await
    }

    /// One storage operation `op` on `what`, within the time limit. Past it, the error names both; what is left of the
    /// operation goes on, counted, in a task of its own.
    async fn timed<T: Send + 'static>(
        self: &Arc<Self>,
        op: &str,
        what: impl FnOnce() -> String,
        work: impl Future<Output = Result<T>> + Send + 'static,
    ) -> Result<T> {
        // The object's name is made only when an error (or a test) needs it.
        let mut what = Some(what);
        let mut name = || what.take().map_or_else(String::new, |w| w());
        let work: Pin<Box<dyn Future<Output = Result<T>> + Send>> = match self.hook(op, &mut name) {
            None => Box::pin(work),
            Some(None) => Box::pin(std::future::pending()),
            Some(Some(late)) => Box::pin(async move {
                tokio::time::sleep(late).await;
                work.await
            }),
        };
        let limit = self.op_limit();
        match tokio::time::timeout(limit, self.operation(work)).await {
            Ok(result) => result,
            Err(_) => {
                let e = timed_out(op, &name(), limit);
                warn!(
                    "{e}: it counts as ended, and what is left of it is set aside until it returns"
                );
                Err(e)
            }
        }
    }

    /// Validations under way
    pub fn validations(&self) -> usize {
        self.validations.load(Ordering::SeqCst)
    }

    /// A validation begins; it has ended when the result is dropped.
    pub fn validation(self: &Arc<Self>) -> Counted {
        Counted::new(self, Kind::Validation)
    }

    pub fn is_closed(&self) -> bool {
        *self.closed.borrow()
    }

    /// Let no further operation start.
    pub fn close(&self) {
        self.since
            .lock()
            .expect("gate")
            .get_or_insert_with(Instant::now);
        self.closed.send_replace(true);
    }

    fn open(&self) {
        *self.since.lock().expect("gate") = None;
        self.closed.send_replace(false);
    }

    /// What a closed gate is still waiting for, in words
    pub fn waiting_for(&self) -> String {
        let seconds = self
            .since
            .lock()
            .expect("gate")
            .map_or(0.0, |t| t.elapsed().as_secs_f64());
        format!(
            "{} storage operation(s), {} left over past its time limit, and {} task(s) of it have not ended, {seconds:.0} s after the stop",
            self.operations(),
            self.leftovers(),
            self.tasks()
        )
    }

    /// Returns when the gate is closed: the job is to stop.
    pub async fn wait_closed(&self) {
        let mut closed = self.closed.subscribe();
        // The sender lives as long as the gate.
        let _ = closed.wait_for(|&c| c).await;
    }

    /// Permission to start one operation. Waits while the gate is closed.
    async fn enter(self: &Arc<Self>) -> Counted {
        loop {
            // Counted first, then looked: whoever closes the gate sees either the count or is seen here.
            let counted = Counted::new(self, Kind::Operation);
            if !self.is_closed() {
                return counted;
            }
            drop(counted);
            let mut closed = self.closed.subscribe();
            let _ = closed.wait_for(|&c| !c).await;
        }
    }

    /// Run one storage operation. It is counted until it returns, even if the caller gives up before that.
    async fn operation<T: Send + 'static>(
        self: &Arc<Self>,
        work: impl Future<Output = T> + Send + 'static,
    ) -> T {
        let counted = self.enter().await;
        Operation {
            work: Some((Box::pin(work), counted)),
            gate: Arc::clone(self),
        }
        .await
    }

    /// See the function [`spawn_blocking`].
    pub fn spawn_blocking<F, R>(self: &Arc<Self>, work: F) -> JoinHandle<R>
    where
        F: FnOnce() -> R + Send + 'static,
        R: Send + 'static,
    {
        // Work of the job, not a storage operation: the stop waits for it, progress does not count it.
        let counted = Counted::new(self, Kind::Task);
        tokio::task::spawn_blocking(move || {
            let _counted = counted;
            work()
        })
    }

    /// See the function [`spawn`].
    pub fn spawn<F>(self: &Arc<Self>, future: F) -> JoinHandle<F::Output>
    where
        F: Future + Send + 'static,
        F::Output: Send + 'static,
    {
        let counted = Counted::new(self, Kind::Task);
        self.ended_with_the_job(tokio::spawn(async move {
            let _counted = counted;
            future.await
        }))
    }

    /// Remember a task, to end it with the job.
    fn ended_with_the_job<T>(&self, handle: JoinHandle<T>) -> JoinHandle<T> {
        let mut handles = self.handles.lock().expect("gate");
        // Prepare starts a task for each object: do not keep the handles of those that have ended.
        if handles.len() == handles.capacity() {
            handles.retain(|h| !h.is_finished());
        }
        handles.push(handle.abort_handle());
        handle
    }

    /// See the function [`spawn_on_own_thread`].
    pub fn spawn_on_own_thread<F>(self: &Arc<Self>, future: F) -> JoinHandle<F::Output>
    where
        F: Future + Send + 'static,
        F::Output: Send + 'static,
    {
        let shared = tokio::runtime::Handle::current();
        let (work, has_work) = std::sync::mpsc::channel();
        let started = std::thread::Builder::new()
            .name("sai3-worker".to_string())
            .spawn(move || {
                let Ok(work) = has_work.recv() else {
                    return;
                };
                // Without the part for the network, which would take open files for each worker.
                let own = tokio::runtime::Builder::new_current_thread()
                    .enable_time()
                    .build();
                let Ok(own) = own else {
                    return shared.block_on(work);
                };
                own.block_on(work);
                // An operation past its time limit goes on in a task of this runtime, which must live as long.
                own.block_on(async {
                    let tasks = tokio::runtime::Handle::current().metrics();
                    while tasks.num_alive_tasks() > 0 {
                        tokio::time::sleep(JOB_STOP_POLL_INTERVAL).await;
                    }
                });
                // Not simply dropped: that would wait for a blocking call that nobody counts, and it may hang.
                own.shutdown_background();
            });
        if let Err(e) = started {
            // This process may have no more threads: the shared ones do the work as well, if not as fast.
            warn!("A worker shares the threads of the others: it cannot have its own ({e})");
            return self.spawn(future);
        }
        let counted = Counted::new(self, Kind::Task);
        let (mut result, outcome) = tokio::sync::oneshot::channel();
        let _ = work.send(async move {
            let _counted = counted;
            let future = std::panic::AssertUnwindSafe(future);
            let done = tokio::select! {
                done = futures::FutureExt::catch_unwind(future) => Some(done),
                // The task that waits for the result was ended, and so this one ends too.
                _ = result.closed() => None,
            };
            if let Some(done) = done {
                let _ = result.send(done);
            }
        });
        // Not counted: the work on the thread is.
        self.ended_with_the_job(tokio::spawn(async move {
            match outcome.await {
                Ok(Ok(value)) => value,
                Ok(Err(panic)) => std::panic::resume_unwind(panic),
                Err(_) => panic!("a worker thread ended without a result"),
            }
        }))
    }

    /// Run the work of a job. If the gate is closed meanwhile, the work is given up as soon as none of its operations is
    /// under way, and the result is None. The gate is closed afterwards in any case: call [`JobGate::finish`] next.
    pub async fn run_job<T>(&self, work: impl Future<Output = T>) -> Option<T> {
        let stopped = async {
            self.wait_closed().await;
            // Operations under way may end, for a while; then the work is given up and `finish` ends the rest. Past
            // the grace the agent says what it still waits for (not left to a race of the report's timer).
            if tokio::time::timeout(self.stop_grace(), self.wait_for_operations())
                .await
                .is_err()
            {
                self.say_what_is_left();
            }
        };
        let result = tokio::select! {
            biased;
            result = work => Some(result),
            _ = stopped => None,
        };
        self.close();
        result
    }

    async fn wait_for_operations(&self) {
        let mut reported = Instant::now();
        // What is left of operations past their limit may still reach the storage: the stop waits for it too.
        while self.operations() + self.leftovers() > 0 {
            tokio::time::sleep(JOB_STOP_POLL_INTERVAL).await;
            self.report(&mut reported);
        }
    }

    fn report(&self, reported: &mut Instant) {
        if reported.elapsed() >= JOB_STOP_REPORT_INTERVAL {
            *reported = Instant::now();
            self.say_what_is_left();
        }
    }

    fn say_what_is_left(&self) {
        warn!(
            "The job is stopping, and the agent stays busy until it has: {}. An operation that never returns needs a restart of the agent.",
            self.waiting_for()
        );
    }

    /// End the job: wait until no operation and no task of it is left, for up to the stop grace; then cut off the
    /// tasks and what is left of operations, and give up work that cannot be cut off. The gate stays closed, see
    /// [`JobGate::reopen`].
    pub async fn finish(&self) {
        self.close();
        let deadline = Instant::now() + self.stop_grace();
        let mut reported = Instant::now();
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            let ended = tokio::time::timeout(left, self.wait_for_operations())
                .await
                .is_ok();
            // Nothing is under way (or the grace is over): ending the tasks cuts off no operation that could still
            // end by itself. A task may have started another one meanwhile, therefore this is repeated.
            for handle in self.handles.lock().expect("gate").drain(..) {
                handle.abort();
            }
            if !ended {
                let rests: Vec<AbortHandle> = self.rests.lock().expect("gate").drain(..).collect();
                let cut = rests.iter().filter(|h| !h.is_finished()).count();
                for handle in rests {
                    handle.abort();
                }
                if cut > 0 {
                    self.cut_off.fetch_add(cut as u64, Ordering::SeqCst);
                    warn!(
                        "The job is stopped: {cut} storage operation(s) that did not end within {:.0} s are cut off. One that runs in a blocking thread of the store may still reach the storage.",
                        self.stop_grace().as_secs_f64()
                    );
                }
            }
            if self.tasks() == 0 && self.operations() + self.leftovers() == 0 {
                return;
            }
            if Instant::now() >= deadline {
                // What was cut off has had a moment to go; what is left cannot be ended.
                tokio::time::sleep(JOB_STOP_POLL_INTERVAL).await;
                if self.tasks() > 0 || self.operations() + self.leftovers() > 0 {
                    self.abandon();
                }
                return;
            }
            tokio::time::sleep(JOB_STOP_POLL_INTERVAL).await;
            self.report(&mut reported);
        }
    }

    /// Give up the work of the job that could not be ended: count it apart, so that it keeps no next job out.
    fn abandon(&self) {
        let old = std::mem::take(&mut *self.counters.lock().expect("gate"));
        let (ops, tasks) = (
            old.operations.load(Ordering::SeqCst) + old.leftovers.load(Ordering::SeqCst),
            old.tasks.load(Ordering::SeqCst),
        );
        warn!(
            "The job is stopped, but {ops} storage operation(s) and {tasks} task(s) of it did not end within {:.0} s and cannot be cut off (blocking work): they are given up and may still reach the storage. The agent takes the next job.",
            self.stop_grace().as_secs_f64()
        );
        self.abandoned.lock().expect("gate").push(old);
    }

    /// Open the gate for the next job.
    pub fn reopen(&self) {
        info!("No operation and no task of the job is left");
        self.open();
    }

    /// Run a command and collect its output. When the gate closes, the command and everything it has started (its process
    /// group) are told to stop, and killed if they do not; they count as an operation until they are gone.
    pub async fn run_command(
        self: &Arc<Self>,
        mut command: tokio::process::Command,
    ) -> std::io::Result<std::process::Output> {
        let _counted = self.enter().await;
        let child = command
            .process_group(0)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()?;
        let group = child.id().expect("a child that was not waited for") as i32;
        self.commands.lock().expect("gate").push(group);
        let output = child.wait_with_output();
        tokio::pin!(output);
        let result = tokio::select! {
            result = &mut output => result,
            _ = self.wait_closed() => {
                signal_group(group, libc::SIGTERM);
                let told = Instant::now();
                let mut killed = false;
                let gone = async {
                    while group_is_alive(group) {
                        if !killed && told.elapsed() >= CUSTOM_COMMAND_KILL_DELAY {
                            killed = true;
                            signal_group(group, libc::SIGKILL);
                        }
                        tokio::time::sleep(JOB_STOP_POLL_INTERVAL).await;
                    }
                };
                // Both: the command is collected, and nothing that it started is left.
                let (result, ()) = tokio::join!(&mut output, gone);
                result
            }
        };
        self.commands.lock().expect("gate").retain(|&g| g != group);
        result
    }

    /// Kill the custom commands that are running: the agent itself is about to end.
    pub fn kill_commands(&self) {
        for group in self.commands.lock().expect("gate").drain(..) {
            signal_group(group, libc::SIGKILL);
        }
    }
}

fn signal_group(group: i32, signal: i32) {
    // SAFETY: killpg has no memory effects. `group` was created by us for the command.
    unsafe { libc::killpg(group, signal) };
}

/// Is a process of the group alive? One that has ended but was not collected yet (a zombie) is not: in a container
/// nobody may ever collect it.
fn group_is_alive(group: i32) -> bool {
    let Ok(processes) = std::fs::read_dir("/proc") else {
        // SAFETY: signal 0 only asks whether the group exists.
        return unsafe { libc::killpg(group, 0) } == 0;
    };
    processes.flatten().any(|process| {
        let Ok(stat) = std::fs::read_to_string(process.path().join("stat")) else {
            return false;
        };
        // pid (name) state parent group ...; the name may contain anything, so look behind the last bracket.
        let Some((_, rest)) = stat.rsplit_once(')') else {
            return false;
        };
        let mut fields = rest.split_whitespace();
        let state = fields.next().unwrap_or("Z");
        let of_group = fields.nth(1).and_then(|g| g.parse().ok()) == Some(group);
        of_group && !matches!(state, "Z" | "X")
    })
}

/// An operation under way. If it is dropped before the end, the rest of it goes on in a task of its own.
type OperationWork<T> = (Pin<Box<dyn Future<Output = T> + Send>>, Counted);

struct Operation<T: Send + 'static> {
    work: Option<OperationWork<T>>,
    gate: Arc<JobGate>,
}

impl<T: Send + 'static> Future for Operation<T> {
    type Output = T;
    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<T> {
        let (work, _) = self.work.as_mut().expect("polled after the end");
        let result = std::task::ready!(work.as_mut().poll(cx));
        self.work = None;
        Poll::Ready(result)
    }
}

impl<T: Send + 'static> Drop for Operation<T> {
    fn drop(&mut self) {
        if let Some((work, counted)) = self.work.take() {
            // Its caller has given up (a time limit, a stop): the operation counts as ended now, and what is left of it
            // is a leftover until it returns.
            drop(counted);
            let leftover = Counted::new(&self.gate, Kind::Leftover);
            self.gate.left_over_in_job.fetch_add(1, Ordering::SeqCst);
            if let Ok(runtime) = tokio::runtime::Handle::try_current() {
                let rest = runtime.spawn(async move {
                    let _ = work.await;
                    drop(leftover);
                });
                // A stopped job cuts it off after its grace (`finish`).
                let mut rests = self.gate.rests.lock().expect("gate");
                if rests.len() == rests.capacity() {
                    rests.retain(|h| !h.is_finished());
                }
                rests.push(rest.abort_handle());
            }
        }
    }
}

/// A store whose operations pass the gate
pub struct GatedStore {
    store: Arc<dyn ObjectStore>,
    gate: Arc<JobGate>,
    /// A local store (`file://`, `direct://`): its calls may block in a system call, so they run in a blocking thread
    local: bool,
}

impl GatedStore {
    pub fn new(store: Box<dyn ObjectStore>, gate: Arc<JobGate>, local: bool) -> Self {
        Self {
            store: Arc::from(store),
            gate,
            local,
        }
    }
}

/// `gated_call!(self, "get", [s, uri = uri.to_string()] s.get(&uri))`: the arguments are owned by the operation.
macro_rules! gated_call {
    ($self:ident, $op:literal, [$store:ident $(, $name:ident = $value:expr)*] $call:expr) => {{
        let $store = Arc::clone(&$self.store);
        // Inside a blocking operation of the gate the call has passed it already.
        if IN_BLOCKING_OP.get() {
            $(let $name = $value;)*
            return $call.await;
        }
        // The object's name, made only when an error needs it
        let what = || -> String {
            let parts: Vec<String> = vec![$(format!("{:?}", &$value).trim_matches('"').to_string()),*];
            parts.join(", ")
        };
        $(let $name = $value;)*
        if $self.local {
            // A local store's call may block its thread in a system call: run it in a blocking thread, so that its
            // time limit can fire.
            let handle = tokio::runtime::Handle::current();
            $self
                .gate
                .blocking_op($op, what, move || handle.block_on(async move { $call.await }))
                .await?
        } else {
            $self.gate.timed($op, what, async move { $call.await }).await
        }
    }};
}

/// The error of an operation past its time limit
fn timed_out(op: &str, what: &str, limit: std::time::Duration) -> anyhow::Error {
    let on = if what.is_empty() {
        String::new()
    } else {
        format!(" on {what}")
    };
    anyhow::anyhow!(
        "storage operation {op}{on} took longer than its time limit of {} s (op_timeout_secs)",
        limit.as_secs_f64()
    )
}

/// The listing of `kind` of `store`
fn listing_of<'a>(
    store: &'a dyn ObjectStore,
    uri: &'a str,
    kind: Listing,
) -> Pin<Box<dyn Stream<Item = Result<String>> + Send + 'a>> {
    match kind {
        Listing::Stream { recursive } => store.list_stream(uri, recursive),
        Listing::WithPrefix => store.list_objects_with_prefix(uri),
    }
}

/// A store of local files (`file://`, `direct://`), whose calls may block their thread
pub(crate) fn store_is_local(uri: &str) -> bool {
    uri.starts_with("file://") || uri.starts_with("direct://")
}

/// The two kinds of listing a store has
#[derive(Clone, Copy)]
enum Listing {
    Stream { recursive: bool },
    WithPrefix,
}

/// A listing. It runs in a task of its own, and each step is one operation: when the reader gives up, the step under way
/// is still counted until it returns.
fn gated_listing<'a>(
    store: &GatedStore,
    uri: &str,
    kind: Listing,
) -> Pin<Box<dyn Stream<Item = Result<String>> + Send + 'a>> {
    use futures::StreamExt;
    let local = store.local;
    let (gate, store, uri) = (
        Arc::clone(&store.gate),
        Arc::clone(&store.store),
        uri.to_string(),
    );
    Box::pin(async_stream::stream! {
        let (send, mut receive) = tokio::sync::mpsc::channel(LISTING_READ_AHEAD);
        let of_task = Arc::clone(&gate);
        gate.spawn(async move {
            let mut items: Pin<Box<dyn Stream<Item = Result<String>> + Send + '_>> = if local {
                // A local listing blocks its thread in system calls: it runs in a blocking thread of the job (which
                // counts until it returns), and each of its steps below has the time limit.
                let (step, steps) = tokio::sync::mpsc::channel(LISTING_READ_AHEAD);
                let (store, uri) = (Arc::clone(&store), uri.clone());
                let handle = tokio::runtime::Handle::current();
                let thread = Counted::new(&of_task, Kind::Task);
                tokio::task::spawn_blocking(move || {
                    let _thread = thread;
                    handle.block_on(async move {
                        let mut items = listing_of(store.as_ref(), &uri, kind);
                        while let Some(item) = items.next().await {
                            if step.send(item).await.is_err() {
                                return;
                            }
                        }
                    })
                });
                Box::pin(tokio_stream::wrappers::ReceiverStream::new(steps))
            } else {
                listing_of(store.as_ref(), &uri, kind)
            };
            loop {
                let counted = of_task.enter().await;
                let limit = of_task.op_limit();
                let item = match tokio::time::timeout(limit, items.next()).await {
                    Ok(item) => item,
                    // Past the limit the listing ends with the error.
                    Err(_) => Some(Err(timed_out("list", &uri, limit))),
                };
                drop(counted);
                // The listing ends at its end, or at its first error.
                let end = !matches!(item, Some(Ok(_)));
                if send.send(item).await.is_err() || end {
                    return;
                }
            }
        });
        loop {
            match receive.recv().await {
                Some(Some(Ok(item))) => yield Ok(item),
                // The first error ends the listing.
                Some(Some(Err(e))) => {
                    yield Err(e);
                    return;
                }
                Some(None) => return,
                // Never to be taken for the end of the listing.
                None => {
                    yield Err(anyhow::anyhow!("the listing was stopped"));
                    return;
                }
            }
        }
    })
}

/// Every method is passed on to the store, those with a default too: the default of a method would hide what the store
/// itself does (a native copy, parallel ranges).
/// The lint makes `cargo clippy` fail if one is missing, for example after an update of the library.
#[async_trait::async_trait]
#[deny(clippy::missing_trait_methods)]
impl ObjectStore for GatedStore {
    async fn get(&self, uri: &str) -> Result<Bytes> {
        gated_call!(self, "get", [s, uri = uri.to_string()] s.get(&uri))
    }

    async fn get_range(&self, uri: &str, offset: u64, length: Option<u64>) -> Result<Bytes> {
        gated_call!(self, "get_range", [s, uri = uri.to_string()] s
            .get_range(&uri, offset, length))
    }

    async fn put(&self, uri: &str, data: Bytes) -> Result<()> {
        gated_call!(self, "put", [s, uri = uri.to_string()] s.put(&uri, data))
    }

    async fn put_with_report(&self, uri: &str, data: Bytes) -> Result<TransferReport> {
        gated_call!(self, "put", [s, uri = uri.to_string()] s.put_with_report(&uri, data))
    }

    async fn put_multipart(&self, uri: &str, data: Bytes, part_size: Option<usize>) -> Result<()> {
        gated_call!(self, "put_multipart", [s, uri = uri.to_string()] s
            .put_multipart(&uri, data, part_size))
    }

    async fn list(&self, uri_prefix: &str, recursive: bool) -> Result<Vec<String>> {
        gated_call!(self, "list", [s, uri = uri_prefix.to_string()] s
            .list(&uri, recursive))
    }

    fn list_stream<'a>(
        &'a self,
        uri_prefix: &'a str,
        recursive: bool,
    ) -> Pin<Box<dyn Stream<Item = Result<String>> + Send + 'a>> {
        gated_listing(self, uri_prefix, Listing::Stream { recursive })
    }

    fn list_objects_with_prefix<'a>(
        &'a self,
        uri_prefix: &'a str,
    ) -> Pin<Box<dyn Stream<Item = Result<String>> + Send + 'a>> {
        gated_listing(self, uri_prefix, Listing::WithPrefix)
    }

    async fn stat(&self, uri: &str) -> Result<ObjectMetadata> {
        gated_call!(self, "stat", [s, uri = uri.to_string()] s.stat(&uri))
    }

    async fn delete(&self, uri: &str) -> Result<()> {
        gated_call!(self, "delete", [s, uri = uri.to_string()] s.delete(&uri))
    }

    async fn delete_batch(&self, uris: &[String]) -> Result<()> {
        gated_call!(self, "delete_batch", [s, uris = uris.to_vec()] s.delete_batch(&uris))
    }

    async fn delete_prefix(&self, uri_prefix: &str) -> Result<()> {
        gated_call!(self, "delete_prefix", [s, uri = uri_prefix.to_string()] s
            .delete_prefix(&uri))
    }

    async fn create_container(&self, name: &str) -> Result<()> {
        gated_call!(self, "create_container", [s, name = name.to_string()] s.create_container(&name))
    }

    async fn delete_container(&self, name: &str) -> Result<()> {
        gated_call!(self, "delete_container", [s, name = name.to_string()] s.delete_container(&name))
    }

    async fn exists(&self, uri: &str) -> Result<bool> {
        gated_call!(self, "exists", [s, uri = uri.to_string()] s.exists(&uri))
    }

    /// The buffer belongs to the caller, so this one ends when the caller gives up.
    /// A local store's read into the caller's buffer cannot be moved to a blocking thread here (the buffer is borrowed):
    /// its caller does that, owning the buffer (`engine_replay::store`, [`blocking_op`]), and then it passes here once.
    async fn get_into(&self, uri: &str, dst: &mut [u8], progress: &ReceiveProgress) -> Result<()> {
        if IN_BLOCKING_OP.get() {
            return self.store.get_into(uri, dst, progress).await;
        }
        let _counted = self.gate.enter().await;
        let hook = self.gate.hook("get_into", || uri.to_string());
        let call = async {
            match hook {
                Some(None) => std::future::pending::<()>().await,
                Some(Some(late)) => tokio::time::sleep(late).await,
                None => {}
            }
            self.store.get_into(uri, dst, progress).await
        };
        let limit = self.gate.op_limit();
        match tokio::time::timeout(limit, call).await {
            Ok(result) => result,
            Err(_) => Err(timed_out("get_into", uri, limit)),
        }
    }

    async fn head(&self, uri: &str) -> Result<Option<HeadMetadata>> {
        gated_call!(self, "head", [s, uri = uri.to_string()] s.head(&uri))
    }

    async fn get_with_validation(
        &self,
        uri: &str,
        expected_checksum: Option<&str>,
    ) -> Result<Bytes> {
        let sum = expected_checksum.map(str::to_string);
        gated_call!(self, "get_with_validation", [s, uri = uri.to_string()] s
            .get_with_validation(&uri, sum.as_deref()))
    }

    async fn get_range_with_validation(
        &self,
        uri: &str,
        offset: u64,
        length: Option<u64>,
        expected_checksum: Option<&str>,
    ) -> Result<Bytes> {
        let sum = expected_checksum.map(str::to_string);
        gated_call!(self, "get_range_with_validation", [s, uri = uri.to_string()] s
            .get_range_with_validation(&uri, offset, length, sum.as_deref()))
    }

    async fn load_checkpoint_with_validation(
        &self,
        checkpoint_uri: &str,
        expected_checksum: Option<&str>,
    ) -> Result<Vec<u8>> {
        let sum = expected_checksum.map(str::to_string);
        gated_call!(self, "load_checkpoint_with_validation", [s, uri = checkpoint_uri.to_string()] s
            .load_checkpoint_with_validation(&uri, sum.as_deref()))
    }

    fn has_native_copy(&self) -> bool {
        self.store.has_native_copy()
    }

    fn has_native_rename(&self) -> bool {
        self.store.has_native_rename()
    }

    async fn seed_size_cache(&self, sizes: &HashMap<String, u64>) {
        self.store.seed_size_cache(sizes).await
    }

    async fn copy(&self, src_uri: &str, dst_uri: &str) -> Result<()> {
        let (from, to) = (src_uri.to_string(), dst_uri.to_string());
        gated_call!(self, "copy", [s] s.copy(&from, &to))
    }

    async fn rename(&self, src_uri: &str, dst_uri: &str) -> Result<()> {
        let (from, to) = (src_uri.to_string(), dst_uri.to_string());
        gated_call!(self, "rename", [s] s.rename(&from, &to))
    }

    /// Only the opening passes the gate, not what is written later: no stage of a job uses writers.
    async fn get_writer(&self, uri: &str) -> Result<Box<dyn ObjectWriter>> {
        gated_call!(self, "get_writer", [s, uri = uri.to_string()] s.get_writer(&uri))
    }

    async fn get_writer_with_compression(
        &self,
        uri: &str,
        compression: CompressionConfig,
    ) -> Result<Box<dyn ObjectWriter>> {
        gated_call!(self, "get_writer_with_compression", [s, uri = uri.to_string()] s
            .get_writer_with_compression(&uri, compression))
    }

    async fn create_writer(
        &self,
        uri: &str,
        options: WriterOptions,
    ) -> Result<Box<dyn ObjectWriter>> {
        gated_call!(self, "create_writer", [s, uri = uri.to_string()] s
            .create_writer(&uri, options))
    }

    async fn get_optimized(&self, uri: &str) -> Result<Bytes> {
        gated_call!(self, "get_optimized", [s, uri = uri.to_string()] s.get_optimized(&uri))
    }

    async fn get_range_optimized(
        &self,
        uri: &str,
        offset: u64,
        length: Option<u64>,
        chunk_size: Option<usize>,
        max_concurrency: Option<usize>,
    ) -> Result<Bytes> {
        gated_call!(self, "get_range_optimized", [s, uri = uri.to_string()] s.get_range_optimized(
            &uri,
            offset,
            length,
            chunk_size,
            max_concurrency
        ))
    }

    /// In pieces, each of them one operation: a stop does not wait for a long list.
    async fn pre_stat_objects(
        &self,
        uris: &[String],
        max_concurrent: usize,
    ) -> Result<HashMap<String, u64>> {
        let mut sizes = HashMap::new();
        for piece in pre_stat_pieces(uris, max_concurrent) {
            sizes.extend(
                gated_call!(self, "pre_stat_objects", [s, uris = piece.to_vec()] s
                .pre_stat_objects(&uris, max_concurrent))?,
            );
        }
        Ok(sizes)
    }

    /// In pieces, like `pre_stat_objects`. The store keeps the sizes itself.
    async fn pre_stat_and_cache(&self, uris: &[String], max_concurrent: usize) -> Result<usize> {
        let mut count = 0;
        for piece in pre_stat_pieces(uris, max_concurrent) {
            count += gated_call!(self, "pre_stat_and_cache", [s, uris = piece.to_vec()] s
                .pre_stat_and_cache(&uris, max_concurrent))?;
        }
        Ok(count)
    }

    async fn mkdir(&self, uri: &str) -> Result<()> {
        gated_call!(self, "mkdir", [s, uri = uri.to_string()] s.mkdir(&uri))
    }

    async fn rmdir(&self, uri: &str, recursive: bool) -> Result<()> {
        gated_call!(self, "rmdir", [s, uri = uri.to_string()] s.rmdir(&uri, recursive))
    }

    async fn update_metadata(&self, uri: &str, metadata: &HashMap<String, String>) -> Result<()> {
        let metadata = metadata.clone();
        gated_call!(self, "update_metadata", [s, uri = uri.to_string()] s.update_metadata(&uri, &metadata))
    }

    async fn update_properties(&self, uri: &str, properties: &ObjectProperties) -> Result<()> {
        let properties = properties.clone();
        gated_call!(self, "update_properties", [s, uri = uri.to_string()] s.update_properties(&uri, &properties))
    }
}

/// The list in pieces of several rounds each, so that the ends of the pieces cost little. An empty list is one piece: the
/// store still checks the other argument.
fn pre_stat_pieces(uris: &[String], max_concurrent: usize) -> Vec<&[String]> {
    if uris.is_empty() {
        return vec![uris];
    }
    let size = max_concurrent.saturating_mul(PRE_STAT_ROUNDS).max(1);
    uris.chunks(size).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn new_gate() -> Arc<JobGate> {
        Arc::new(JobGate::default())
    }

    #[tokio::test]
    async fn a_task_on_its_own_thread_gives_its_result_and_its_panic() {
        let gate = Arc::new(JobGate::default());
        let here = std::thread::current().id();
        let there = gate.spawn_on_own_thread(async {
            tokio::time::sleep(Duration::from_millis(5)).await;
            std::thread::current().id()
        });
        assert_ne!(there.await.unwrap(), here);
        let failed = gate.spawn_on_own_thread(async { panic!("made up") });
        let error = failed.await.unwrap_err();
        assert_eq!(error.into_panic().downcast_ref::<&str>(), Some(&"made up"));
        for _ in 0..200 {
            if gate.tasks() == 0 {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("{} tasks still counted", gate.tasks());
    }

    /// An operation past its time limit goes on and is counted, also when the worker that began it has ended.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_late_operation_outlasts_a_worker_with_its_own_thread() {
        let gate = Arc::new(JobGate::default());
        gate.set_op_limit(Duration::from_millis(50));
        let written = Arc::new(AtomicBool::new(false));
        let (worker_gate, worker_written) = (Arc::clone(&gate), Arc::clone(&written));
        let worker = gate.spawn_on_own_thread(async move {
            let runtime = tokio::runtime::Handle::current();
            worker_gate
                .blocking_op(
                    "write",
                    || "x".into(),
                    move || {
                        // As a local store does it: asynchronous code in a blocking thread, with timers and blocking calls.
                        runtime.block_on(async {
                            tokio::time::sleep(Duration::from_millis(300)).await;
                            tokio::task::spawn_blocking(|| ()).await.unwrap();
                        });
                        worker_written.store(true, Ordering::SeqCst);
                    },
                )
                .await
        });
        assert!(worker.await.unwrap().is_err(), "it was past its limit");
        assert!(!written.load(Ordering::SeqCst));
        assert_eq!(gate.leftovers(), 1);
        for _ in 0..200 {
            if gate.leftovers() == 0 && gate.tasks() == 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(written.load(Ordering::SeqCst), "the write was cut off");
        assert_eq!((gate.leftovers(), gate.tasks()), (0, 0));
    }

    /// The end of a job ends the thread too, although it waits for something that never comes.
    #[tokio::test]
    async fn a_task_on_its_own_thread_ends_with_the_job() {
        struct Ended(Arc<AtomicBool>);
        impl Drop for Ended {
            fn drop(&mut self) {
                self.0.store(true, Ordering::SeqCst);
            }
        }
        let gate = Arc::new(JobGate::default());
        let ended = Arc::new(AtomicBool::new(false));
        let guard = Ended(Arc::clone(&ended));
        let task = gate.spawn_on_own_thread(async move {
            let _guard = guard;
            std::future::pending::<()>().await
        });
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(!ended.load(Ordering::SeqCst));
        gate.finish().await;
        assert!(task.await.unwrap_err().is_cancelled());
        assert!(ended.load(Ordering::SeqCst));
        assert_eq!(gate.tasks(), 0);
    }

    #[tokio::test]
    async fn a_closed_gate_lets_operations_finish_but_starts_none() {
        let gate = new_gate();
        let started = Arc::new(AtomicUsize::new(0));
        let (g, s) = (Arc::clone(&gate), Arc::clone(&started));
        let worker = gate.spawn(async move {
            loop {
                let s = Arc::clone(&s);
                g.operation(async move {
                    s.fetch_add(1, Ordering::SeqCst);
                    tokio::time::sleep(Duration::from_millis(200)).await;
                })
                .await;
            }
        });
        while started.load(Ordering::SeqCst) == 0 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        gate.close();
        let before = started.load(Ordering::SeqCst);
        assert_eq!(gate.operations(), 1, "the one under way is not cut off");
        gate.finish().await;
        assert_eq!(started.load(Ordering::SeqCst), before);
        assert_eq!(gate.operations(), 0);
        assert!(worker.await.unwrap_err().is_cancelled());
    }

    /// The caller of an operation gives up (a timeout), but the operation goes on.
    #[tokio::test]
    async fn an_operation_is_counted_until_it_returns() {
        let gate = new_gate();
        let (tx, rx) = tokio::sync::oneshot::channel::<()>();
        let call = gate.operation(async move {
            let _ = rx.await;
        });
        assert!(tokio::time::timeout(Duration::from_millis(20), call)
            .await
            .is_err());
        // It counts as ended for progress; what is left of it is a leftover (review of B-005, point 2).
        assert_eq!((gate.operations(), gate.leftovers()), (0, 1));
        assert!(
            tokio::time::timeout(Duration::from_millis(100), gate.finish())
                .await
                .is_err(),
            "not finished while it may still reach the storage"
        );
        tx.send(()).unwrap();
        tokio::time::timeout(Duration::from_secs(5), gate.finish())
            .await
            .expect("finished when it has returned");
    }

    #[tokio::test]
    async fn the_next_job_passes_after_the_gate_is_opened_again() {
        let gate = new_gate();
        gate.close();
        let g = Arc::clone(&gate);
        let early = tokio::spawn(async move { g.operation(async { 7 }).await });
        tokio::time::sleep(Duration::from_millis(30)).await;
        assert!(!early.is_finished());
        gate.finish().await;
        gate.reopen();
        assert_eq!(early.await.unwrap(), 7);
        assert!(!gate.is_closed());
    }

    /// A job that waits for something else (a barrier) is given up at once.
    #[tokio::test]
    async fn a_job_that_waits_is_given_up_when_the_gate_closes() {
        let gate = new_gate();
        let g = Arc::clone(&gate);
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(30)).await;
            g.close();
        });
        let result = tokio::time::timeout(
            Duration::from_secs(5),
            gate.run_job(std::future::pending::<()>()),
        )
        .await
        .expect("ends");
        assert!(result.is_none());
        assert_eq!(gate.run_job(async { 3 }).await, Some(3));
        assert!(gate.is_closed(), "closed after every job");
    }

    #[tokio::test]
    async fn blocking_work_is_waited_for() {
        let gate = new_gate();
        let counted = Counted::new(&gate, Kind::Operation);
        let done = Arc::new(AtomicBool::new(false));
        let d = Arc::clone(&done);
        tokio::task::spawn_blocking(move || {
            let _counted = counted;
            std::thread::sleep(Duration::from_millis(100));
            d.store(true, Ordering::SeqCst);
        });
        gate.finish().await;
        assert!(done.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn a_command_gives_its_output() {
        let gate = new_gate();
        let mut command = tokio::process::Command::new("sh");
        command.args(["-c", "echo out; echo err >&2; exit 3"]);
        let output = gate.run_command(command).await.unwrap();
        assert_eq!(output.stdout, b"out\n");
        assert_eq!(output.stderr, b"err\n");
        assert_eq!(output.status.code(), Some(3));
        assert_eq!(gate.operations(), 0);
    }

    /// What the command has started ends with it, also if it ignores the request to stop.
    #[tokio::test]
    async fn a_command_is_stopped_with_everything_it_started() {
        for ignore in ["", "trap '' TERM; "] {
            let dir = tempfile::tempdir().unwrap();
            let file = dir.path().join("written");
            let gate = new_gate();
            let mut command = tokio::process::Command::new("sh");
            command.arg("-c").arg(format!(
                "{ignore}(while true; do echo x >> {}; sleep 0.05; done) & wait; while true; do sleep 1; done",
                file.display()
            ));
            let g = Arc::clone(&gate);
            let job = tokio::spawn(async move { g.run_job(g.run_command(command)).await });
            while !file.exists() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            gate.close();
            tokio::time::timeout(Duration::from_secs(20), gate.finish())
                .await
                .expect("ends");
            let size = std::fs::metadata(&file).unwrap().len();
            tokio::time::sleep(Duration::from_millis(300)).await;
            assert_eq!(std::fs::metadata(&file).unwrap().len(), size, "{ignore:?}");
            job.await.unwrap();
        }
    }

    #[tokio::test]
    async fn a_gated_store_does_what_the_store_does() {
        let dir = tempfile::tempdir().unwrap();
        let base = format!("file://{}/", dir.path().display());
        let gate = new_gate();
        let plain = s3dlio::object_store::store_for_uri(&base).unwrap();
        let (copy, rename) = (plain.has_native_copy(), plain.has_native_rename());
        let store = GatedStore::new(plain, Arc::clone(&gate), false);
        assert_eq!(
            (store.has_native_copy(), store.has_native_rename()),
            (copy, rename)
        );
        let uri = format!("{base}a.dat");
        store
            .put(&uri, Bytes::from_static(b"0123456789"))
            .await
            .unwrap();
        assert_eq!(&store.get(&uri).await.unwrap()[..], b"0123456789");
        assert_eq!(
            &store.get_range(&uri, 2, Some(3)).await.unwrap()[..],
            b"234"
        );
        assert_eq!(store.stat(&uri).await.unwrap().size, 10);
        assert!(store.exists(&uri).await.unwrap());
        assert_eq!(store.list(&base, true).await.unwrap().len(), 1);
        {
            use futures::StreamExt;
            let items: Vec<_> = store.list_stream(&base, true).collect().await;
            assert_eq!(items.len(), 1);
        }
        store.delete(&uri).await.unwrap();
        assert!(!store.exists(&uri).await.unwrap());
        assert_eq!(gate.operations(), 0);
    }

    /// A listing whose reader has gone is counted until its step has returned; a stopped one is not taken for complete.
    #[tokio::test]
    async fn a_listing_is_counted_and_never_silently_cut_short() {
        use futures::StreamExt;
        let dir = tempfile::tempdir().unwrap();
        for i in 0..5 {
            std::fs::write(dir.path().join(format!("{i}.dat")), b"x").unwrap();
        }
        let base = format!("file://{}/", dir.path().display());
        let gate = new_gate();
        let store = GatedStore::new(
            s3dlio::object_store::store_for_uri(&base).unwrap(),
            Arc::clone(&gate),
            false,
        );
        assert_eq!(store.list_stream(&base, true).count().await, 5);
        gate.close();
        let listing = store.list_stream(&base, true).collect::<Vec<_>>();
        let (items, ()) = tokio::join!(listing, async {
            tokio::time::sleep(Duration::from_millis(50)).await;
            gate.finish().await;
        });
        assert_eq!(items.len(), 1);
        assert!(items[0]
            .as_ref()
            .unwrap_err()
            .to_string()
            .contains("stopped"));
    }

    /// A store in which every method says that it was reached; with `blocked`, `get` first waits in a blocking thread
    /// until it is released (an operation that cannot be dropped)
    #[derive(Default)]
    struct Echo {
        sizes: Mutex<Vec<String>>,
        blocked: Option<Arc<(Mutex<bool>, std::sync::Condvar)>>,
        /// `get` blocks the thread it is polled on (like a read of a local file), not a blocking thread of its own
        in_poll: bool,
        /// Listings yield errors
        list_errors: bool,
    }

    /// Releases a blocked `get` of an [`Echo`] when dropped, whatever the test did, so that the test's runtime can shut
    /// down: it waits for its blocking threads.
    struct Release(Arc<(Mutex<bool>, std::sync::Condvar)>);

    impl Drop for Release {
        fn drop(&mut self) {
            *self.0 .0.lock().unwrap() = true;
            self.0 .1.notify_all();
        }
    }

    impl Echo {
        /// An Echo whose `get` never answers until the [`Release`] is dropped
        fn blocking() -> (Self, Release) {
            let b = Arc::new((Mutex::new(false), std::sync::Condvar::new()));
            (
                Self {
                    blocked: Some(Arc::clone(&b)),
                    ..Self::default()
                },
                Release(b),
            )
        }

        /// An Echo whose `get` blocks the thread that polls it until the [`Release`] is dropped
        fn blocking_in_poll() -> (Self, Release) {
            let (mut e, r) = Self::blocking();
            e.in_poll = true;
            (e, r)
        }
    }

    macro_rules! echo {
        ($($name:ident($($arg:ident: $kind:ty),*) -> $result:ty;)*) => {
            #[async_trait::async_trait]
            #[deny(clippy::missing_trait_methods)]
            impl ObjectStore for Echo {
                $(async fn $name(&self, $($arg: $kind),*) -> Result<$result> {
                    $(let _ = $arg;)*
                    if let (Some(b), "get", true) = (&self.blocked, stringify!($name), self.in_poll) {
                        let (m, c) = &**b;
                        let mut released = m.lock().unwrap();
                        while !*released {
                            released = c.wait(released).unwrap();
                        }
                    }
                    if let (Some(b), "get", false) = (&self.blocked, stringify!($name), self.in_poll) {
                        let b = Arc::clone(b);
                        let _ = tokio::task::spawn_blocking(move || {
                            let (m, c) = &*b;
                            let mut released = m.lock().unwrap();
                            while !*released {
                                released = c.wait(released).unwrap();
                            }
                        })
                        .await;
                    }
                    anyhow::bail!(concat!("reached ", stringify!($name)))
                })*
                fn list_stream<'a>(
                    &'a self,
                    _: &'a str,
                    _: bool,
                ) -> Pin<Box<dyn Stream<Item = Result<String>> + Send + 'a>> {
                    if let (Some(b), true) = (&self.blocked, self.in_poll) {
                        let b = Arc::clone(b);
                        return Box::pin(futures::stream::once(async move {
                            let (m, c) = &*b;
                            let mut released = m.lock().unwrap();
                            while !*released {
                                released = c.wait(released).unwrap();
                            }
                            Ok("list_stream".to_string())
                        }));
                    }
                    if self.list_errors {
                        return Box::pin(futures::stream::iter([
                            Err(anyhow::anyhow!("first")),
                            Err(anyhow::anyhow!("second")),
                        ]));
                    }
                    Box::pin(futures::stream::iter([Ok("list_stream".to_string())]))
                }
                fn list_objects_with_prefix<'a>(
                    &'a self,
                    _: &'a str,
                ) -> Pin<Box<dyn Stream<Item = Result<String>> + Send + 'a>> {
                    Box::pin(futures::stream::iter([Ok("with_prefix".to_string())]))
                }
                fn has_native_copy(&self) -> bool {
                    true
                }
                fn has_native_rename(&self) -> bool {
                    true
                }
                async fn seed_size_cache(&self, sizes: &HashMap<String, u64>) {
                    self.sizes.lock().unwrap().extend(sizes.keys().cloned());
                }
                async fn pre_stat_objects(
                    &self,
                    uris: &[String],
                    _: usize,
                ) -> Result<HashMap<String, u64>> {
                    Ok(uris.iter().map(|u| (u.clone(), 5)).collect())
                }
                async fn pre_stat_and_cache(&self, uris: &[String], _: usize) -> Result<usize> {
                    self.sizes.lock().unwrap().extend(uris.iter().cloned());
                    Ok(uris.len())
                }
            }
        };
    }

    echo! {
        get(uri: &str) -> Bytes;
        get_range(uri: &str, offset: u64, length: Option<u64>) -> Bytes;
        put(uri: &str, data: Bytes) -> ();
        put_with_report(uri: &str, data: Bytes) -> TransferReport;
        put_multipart(uri: &str, data: Bytes, part_size: Option<usize>) -> ();
        list(uri: &str, recursive: bool) -> Vec<String>;
        stat(uri: &str) -> ObjectMetadata;
        delete(uri: &str) -> ();
        delete_batch(uris: &[String]) -> ();
        delete_prefix(uri: &str) -> ();
        create_container(name: &str) -> ();
        delete_container(name: &str) -> ();
        exists(uri: &str) -> bool;
        get_into(uri: &str, dst: &mut [u8], progress: &ReceiveProgress) -> ();
        head(uri: &str) -> Option<HeadMetadata>;
        get_with_validation(uri: &str, sum: Option<&str>) -> Bytes;
        get_range_with_validation(uri: &str, offset: u64, length: Option<u64>, sum: Option<&str>) -> Bytes;
        load_checkpoint_with_validation(uri: &str, sum: Option<&str>) -> Vec<u8>;
        copy(from: &str, to: &str) -> ();
        rename(from: &str, to: &str) -> ();
        get_writer(uri: &str) -> Box<dyn ObjectWriter>;
        get_writer_with_compression(uri: &str, compression: CompressionConfig) -> Box<dyn ObjectWriter>;
        create_writer(uri: &str, options: WriterOptions) -> Box<dyn ObjectWriter>;
        get_optimized(uri: &str) -> Bytes;
        get_range_optimized(uri: &str, offset: u64, length: Option<u64>, chunk: Option<usize>, most: Option<usize>) -> Bytes;
        mkdir(uri: &str) -> ();
        rmdir(uri: &str, recursive: bool) -> ();
        update_metadata(uri: &str, metadata: &HashMap<String, String>) -> ();
        update_properties(uri: &str, properties: &ObjectProperties) -> ();
    }

    /// No method may fall back to the default of the trait: that fails, or quietly does something else.
    #[tokio::test(flavor = "multi_thread")]
    async fn every_method_reaches_the_store() {
        for local in [false, true] {
            every_method_reaches_the_store_with(local).await;
        }
    }

    async fn every_method_reaches_the_store_with(local: bool) {
        use futures::StreamExt;
        let echo = Arc::new(Echo::default());
        let gate = new_gate();
        let s = GatedStore {
            store: echo.clone(),
            gate: Arc::clone(&gate),
            local,
        };
        let (u, b) = ("x://u", Bytes::new());
        macro_rules! reached {
            ($($name:ident($($arg:expr),*);)*) => {$(
                let error = s.$name($($arg),*).await.err().expect(stringify!($name));
                assert_eq!(error.to_string(), concat!("reached ", stringify!($name)));
            )*};
        }
        reached! {
            get(u);
            get_range(u, 0, None);
            put(u, b.clone());
            put_with_report(u, b.clone());
            put_multipart(u, b.clone(), None);
            list(u, true);
            stat(u);
            delete(u);
            delete_batch(&[]);
            delete_prefix(u);
            create_container(u);
            delete_container(u);
            exists(u);
            get_into(u, &mut [], &ReceiveProgress::default());
            head(u);
            get_with_validation(u, None);
            get_range_with_validation(u, 0, None, None);
            load_checkpoint_with_validation(u, None);
            copy(u, u);
            rename(u, u);
            get_writer(u);
            get_writer_with_compression(u, CompressionConfig::None);
            create_writer(u, WriterOptions::default());
            get_optimized(u);
            get_range_optimized(u, 0, None, None, None);
            mkdir(u);
            rmdir(u, true);
            update_metadata(u, &HashMap::new());
            update_properties(u, &ObjectProperties::default());
        }
        assert!(s.has_native_copy() && s.has_native_rename());
        let first = |items: Vec<Result<String>>| items.into_iter().next().unwrap().unwrap();
        assert_eq!(first(s.list_stream(u, true).collect().await), "list_stream");
        assert_eq!(
            first(s.list_objects_with_prefix(u).collect().await),
            "with_prefix"
        );

        // Sizes are kept by the store itself, also when the list is taken in several pieces.
        s.seed_size_cache(&HashMap::from([("seeded".to_string(), 1)]))
            .await;
        let uris: Vec<String> = (0..1234).map(|i| format!("x://{i}")).collect();
        assert_eq!(s.pre_stat_and_cache(&uris, 10).await.unwrap(), uris.len());
        assert_eq!(echo.sizes.lock().unwrap().len(), uris.len() + 1);
        assert_eq!(s.pre_stat_objects(&uris, 10).await.unwrap()[&uris[7]], 5);
        assert_eq!(gate.operations(), 0);
    }

    /// Every test of a time limit or a stop fails after this long instead of hanging the suite.
    const TEST_LIMIT: Duration = Duration::from_secs(20);

    /// B-005: an operation that does not end within its time limit fails, naming the operation and its object; what
    /// is left of it is still counted.
    #[tokio::test(flavor = "multi_thread")]
    async fn an_operation_past_its_time_limit_fails_and_names_itself() {
        tokio::time::timeout(TEST_LIMIT, async {
            let (echo, _release) = Echo::blocking();
            let uri = "file:///data/never".to_string();
            let gate = new_gate();
            gate.set_op_limit(Duration::from_millis(200));
            let store = GatedStore::new(Box::new(echo), Arc::clone(&gate), false);
            let t0 = Instant::now();
            let e = store.get(&uri).await.unwrap_err().to_string();
            assert!(t0.elapsed() < Duration::from_secs(5), "{:?}", t0.elapsed());
            assert!(
                e.contains("get on") && e.contains(&uri) && e.contains("time limit of 0.2 s"),
                "{e}"
            );
            assert_eq!(
                (gate.operations(), gate.leftovers()),
                (0, 1),
                "it has ended, but what is left of it may still reach the storage"
            );
        })
        .await
        .expect("within the test's time limit");
    }

    /// B-005: a stopped job gives up an operation that does not end after the grace, the gate says so, and nothing it
    /// abandoned keeps the next job out.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_stop_ends_within_its_grace_and_frees_the_gate() {
        tokio::time::timeout(TEST_LIMIT, async {
            let (echo, _release) = Echo::blocking();
            let uri = "file:///data/never".to_string();
            let gate = new_gate();
            gate.set_stop_grace(Duration::from_millis(300));
            let store = Arc::new(GatedStore::new(Box::new(echo), Arc::clone(&gate), false));
            let (g, s, u) = (Arc::clone(&gate), Arc::clone(&store), uri.clone());
            let job = tokio::spawn(async move { g.run_job(async move { s.get(&u).await }).await });
            while gate.operations() == 0 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            let t0 = Instant::now();
            gate.close();
            assert!(tokio::time::timeout(Duration::from_secs(5), job)
                .await
                .unwrap()
                .unwrap()
                .is_none());
            tokio::time::timeout(Duration::from_secs(5), gate.finish())
                .await
                .expect("a bounded stop");
            assert!(t0.elapsed() < Duration::from_secs(5));
            // Cut off and said so; what is left in the store's own thread is out of the gate's sight.
            assert_eq!(
                (gate.operations(), gate.cut_off(), gate.abandoned()),
                (0, 1, 0)
            );
            gate.reopen();
            assert_eq!(gate.operation(async { 7 }).await, 7);
        })
        .await
        .expect("within the test's time limit");
    }

    /// B-005: blocking work cannot be ended; after the grace it is abandoned the same way.
    #[tokio::test(flavor = "multi_thread")]
    async fn blocking_work_is_abandoned_after_the_grace() {
        tokio::time::timeout(TEST_LIMIT, async {
            let gate = new_gate();
            gate.set_stop_grace(Duration::from_millis(200));
            let (tx, rx) = std::sync::mpsc::channel::<()>();
            let _work = gate.spawn_blocking(move || rx.recv());
            gate.close();
            tokio::time::timeout(Duration::from_secs(5), gate.finish())
                .await
                .expect("a bounded stop");
            assert_eq!((gate.operations(), gate.abandoned()), (0, 1));
            tx.send(()).unwrap();
            tokio::time::sleep(Duration::from_millis(100)).await;
            assert_eq!(gate.abandoned(), 0, "it has ended since");
        })
        .await
        .expect("within the test's time limit");
    }

    /// For tests of the whole program: an operation on a chosen object never answers (and so meets its time limit).
    #[tokio::test]
    async fn a_chosen_operation_never_answers() {
        tokio::time::timeout(TEST_LIMIT, async {
            let dir = tempfile::tempdir().unwrap();
            std::fs::write(dir.path().join("a"), b"x").unwrap();
            let uri = format!("file://{}/a", dir.path().display());
            let gate = new_gate();
            gate.set_op_limit(Duration::from_millis(100));
            gate.set_never_answers(&["get:/a".to_string()]);
            let store = GatedStore::new(
                crate::workload::create_store_for_uri_unlogged(&uri).unwrap(),
                Arc::clone(&gate),
                false,
            );
            assert!(store.stat(&uri).await.is_ok());
            assert!(store
                .get(&uri)
                .await
                .unwrap_err()
                .to_string()
                .contains("time limit"));
        })
        .await
        .expect("within the test's time limit");
    }

    /// Review of B-005, point 1: work of a job in a blocking thread (a host's coordination waits, a whole replay host)
    /// is no storage operation: it does not count for progress, but the stop still waits for it.
    #[tokio::test]
    async fn blocking_job_work_is_no_storage_operation() {
        tokio::time::timeout(TEST_LIMIT, async {
            let gate = new_gate();
            let (tx, rx) = std::sync::mpsc::channel::<()>();
            let work = gate.spawn_blocking(move || rx.recv());
            tokio::time::sleep(Duration::from_millis(50)).await;
            assert_eq!((gate.operations(), gate.tasks()), (0, 1));
            tx.send(()).unwrap();
            let _ = work.await;
        })
        .await
        .expect("within the test's time limit");
    }

    /// Review of B-005, point 2: an operation past its time limit counts as ended at once; what is left of it is a
    /// leftover, counted apart until it returns.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_timed_out_operation_counts_as_ended_and_leaves_a_leftover() {
        tokio::time::timeout(TEST_LIMIT, async {
            let (echo, release) = Echo::blocking();
            let gate = new_gate();
            gate.set_op_limit(Duration::from_millis(200));
            let store = GatedStore::new(Box::new(echo), Arc::clone(&gate), false);
            let before = gate.completed();
            assert!(store.get("s3://b/never").await.is_err());
            assert_eq!(
                (gate.operations(), gate.leftovers(), gate.completed()),
                (0, 1, before + 1)
            );
            drop(release);
            let t0 = Instant::now();
            while gate.leftovers() > 0 {
                assert!(t0.elapsed() < Duration::from_secs(5));
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("within the test's time limit");
    }

    /// Review of B-005, point 3: storage work that blocks in a system call (a local file) runs in a tracked blocking
    /// thread, so its time limit fires; the thread is a leftover until it returns.
    #[tokio::test(flavor = "multi_thread")]
    async fn blocking_storage_work_meets_its_time_limit() {
        tokio::time::timeout(TEST_LIMIT, async {
            let gate = new_gate();
            gate.set_op_limit(Duration::from_millis(200));
            let (tx, rx) = std::sync::mpsc::channel::<()>();
            let t0 = Instant::now();
            let e = gate
                .blocking_op(
                    "read",
                    || "file:///data/x".to_string(),
                    move || rx.recv().is_ok(),
                )
                .await
                .unwrap_err()
                .to_string();
            assert!(t0.elapsed() < Duration::from_secs(5));
            assert!(
                e.contains("read on file:///data/x took longer than its time limit of 0.2 s"),
                "{e}"
            );
            assert_eq!((gate.operations(), gate.leftovers()), (0, 1));
            tx.send(()).unwrap();
            while gate.leftovers() > 0 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("within the test's time limit");
    }

    /// Review of B-005, point 3: a local store's call runs in a tracked blocking thread, so a call that blocks the
    /// thread it runs on still meets its limit.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_local_store_call_meets_its_time_limit() {
        tokio::time::timeout(TEST_LIMIT, async {
            let gate = new_gate();
            gate.set_op_limit(Duration::from_millis(200));
            let (echo, release) = Echo::blocking_in_poll();
            let store = GatedStore::new(Box::new(echo), Arc::clone(&gate), true);
            let t0 = Instant::now();
            assert!(store
                .get("file:///data/x")
                .await
                .unwrap_err()
                .to_string()
                .contains("time limit"));
            assert!(t0.elapsed() < Duration::from_secs(5));
            drop(release);
        })
        .await
        .expect("within the test's time limit");
    }

    /// Review of B-005, point 4: a listing ends at its first error.
    #[tokio::test]
    async fn a_listing_ends_at_its_first_error() {
        use futures::StreamExt;
        tokio::time::timeout(TEST_LIMIT, async {
            let gate = new_gate();
            gate.set_op_limit(Duration::from_millis(100));
            let echo = Echo {
                list_errors: true,
                ..Echo::default()
            };
            let store = GatedStore::new(Box::new(echo), Arc::clone(&gate), false);
            let items: Vec<_> = store.list_stream("s3://b/", true).collect().await;
            assert_eq!(items.len(), 1, "one error, then the end");
            assert!(items[0].is_err());
        })
        .await
        .expect("within the test's time limit");
    }

    /// Review of B-005, point 7: a malformed choice of operations that never answer is an error.
    #[test]
    fn a_malformed_choice_of_operations_is_an_error() {
        assert!(parse_never_answers("get:/a,put:b").is_ok());
        assert!(parse_never_answers("get/a").is_err());
        assert!(parse_never_answers("get:").is_err());
        assert_eq!(
            parse_never_answers("put:x@1.5").unwrap()[0].late,
            Some(Duration::from_millis(1500))
        );
        assert!(parse_never_answers("put:x@soon").is_err());
    }

    /// Verification of 7257eb6, point b: the time limit of blocking work starts when it runs, not while it waits for a
    /// thread of the pool.
    #[test]
    fn the_limit_of_blocking_work_starts_when_it_runs() {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .max_blocking_threads(1)
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            tokio::time::timeout(TEST_LIMIT, async {
                let gate = new_gate();
                gate.set_op_limit(Duration::from_millis(300));
                // The only blocking thread is busy for longer than the limit.
                let busy =
                    tokio::task::spawn_blocking(|| std::thread::sleep(Duration::from_millis(900)));
                tokio::time::sleep(Duration::from_millis(50)).await;
                let r = gate.blocking_op("read", || "file:///x".into(), || 7).await;
                assert_eq!(r.unwrap(), 7);
                busy.await.unwrap();
            })
            .await
            .expect("within the test's time limit");
        });
    }

    /// Verification of 7257eb6, point c: the count of operations set aside is the job's, over all its stages.
    #[test]
    fn the_count_of_operations_set_aside_is_the_jobs() {
        begin_job(None);
        GATE.left_over_in_job.store(3, Ordering::SeqCst);
        set_op_limit_for_job(Some(DEFAULT_OP_TIMEOUT_SECS));
        assert_eq!(GATE.left_over_in_job(), 3, "a stage keeps the job's count");
        begin_job(None);
        assert_eq!(GATE.left_over_in_job(), 0, "the next job begins at 0");
    }

    /// Verification of 7257eb6, point d: the mark of a blocking operation is taken off its thread also by a panic.
    #[test]
    fn a_panic_takes_the_mark_of_a_blocking_operation_off() {
        std::thread::spawn(|| {
            let _ = std::panic::catch_unwind(|| {
                let _in_op = InBlockingOp::set();
                panic!("in the work");
            });
            assert!(!IN_BLOCKING_OP.get());
        })
        .join()
        .unwrap();
    }

    /// Verification of 7257eb6, point d: a local listing whose step blocks its thread meets its time limit.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_local_listing_meets_its_time_limit() {
        use futures::StreamExt;
        tokio::time::timeout(TEST_LIMIT, async {
            let gate = new_gate();
            gate.set_op_limit(Duration::from_millis(200));
            let (echo, release) = Echo::blocking_in_poll();
            let store = GatedStore::new(Box::new(echo), Arc::clone(&gate), true);
            let items: Vec<_> = store.list_stream("file:///data/", true).collect().await;
            assert_eq!(items.len(), 1);
            let e = items[0].as_ref().unwrap_err().to_string();
            assert!(
                e.contains("list on file:///data/") && e.contains("time limit"),
                "{e}"
            );
            drop(release);
        })
        .await
        .expect("within the test's time limit");
    }
}
