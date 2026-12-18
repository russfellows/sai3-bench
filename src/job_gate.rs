//! Stops a distributed job for real, and knows when nothing of it can touch the storage any more.
//!
//! An agent runs one job at a time. Every storage operation of the job passes the gate ([`GatedStore`],
//! [`JobGate::run_command`]), and every task the job starts is started with [`spawn`]. When the job has to stop:
//!
//! 1. the gate closes: no operation starts any more, a task that wants to start one waits at the gate;
//! 2. operations already under way finish, they are not cut off;
//! 3. then the tasks of the job are ended, and only when the last one is gone does the gate open for the next job.
//!
//! There is no time limit anywhere: an operation that never returns keeps the agent busy, because it may still reach
//! the storage in the middle of the next measurement.
//!
//! A future that is dropped (for example after a timeout) does not always end the operation below it: file operations
//! run on in their blocking thread. So the rest of such an operation is moved to a task of its own and counted until it
//! returns.
//!
//! Outside an agent the gate is not used ([`enable`] is never called): stores are returned as they are.

use crate::constants::{
    CUSTOM_COMMAND_KILL_DELAY, JOB_STOP_POLL_INTERVAL, JOB_STOP_REPORT_INTERVAL,
    LISTING_READ_AHEAD, PRE_STAT_ROUNDS,
};
use anyhow::Result;
use bytes::Bytes;
use futures::Stream;
use s3dlio::object_store::{
    CompressionConfig, HeadMetadata, ObjectMetadata, ObjectProperties, ObjectStore, ObjectWriter,
    ReceiveProgress, WriterOptions,
};
use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::task::{Context, Poll};
use std::time::Instant;
use tokio::sync::watch;
use tokio::task::{AbortHandle, JoinHandle};
use tracing::{info, warn};

/// The gate of this process. An agent runs one job at a time, so one is enough.
static GATE: LazyLock<Arc<JobGate>> = LazyLock::new(|| Arc::new(JobGate::default()));
static ENABLED: AtomicBool = AtomicBool::new(false);

/// Use the gate for every store created from now on (called once, when an agent starts).
pub fn enable() {
    ENABLED.store(true, Ordering::SeqCst);
}

/// The gate of this process
pub fn gate() -> &'static Arc<JobGate> {
    &GATE
}

/// Put `store` behind the gate of this process, if the gate is in use.
pub fn gated(store: Box<dyn ObjectStore>) -> Box<dyn ObjectStore> {
    if ENABLED.load(Ordering::SeqCst) {
        Box::new(GatedStore::new(store, Arc::clone(&GATE)))
    } else {
        store
    }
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

/// Like `tokio::task::spawn_blocking`, for work that belongs to the running job. It cannot be ended early, so the job
/// waits for it.
pub fn spawn_blocking<F, R>(work: F) -> JoinHandle<R>
where
    F: FnOnce() -> R + Send + 'static,
    R: Send + 'static,
{
    let counted = Counted::new(&GATE, Kind::Operation);
    tokio::task::spawn_blocking(move || {
        let _counted = counted;
        work()
    })
}

#[derive(Debug)]
pub struct JobGate {
    closed: watch::Sender<bool>,
    /// Storage operations under way
    operations: AtomicUsize,
    /// Tasks of the job that have not ended
    tasks: AtomicUsize,
    handles: Mutex<Vec<AbortHandle>>,
    /// Validations of a target under way. They belong to no job, so no job waits for them, but none starts meanwhile.
    validations: AtomicUsize,
    /// Process groups of custom commands that are running
    commands: Mutex<Vec<i32>>,
    /// When the gate was closed
    since: Mutex<Option<Instant>>,
}

impl Default for JobGate {
    fn default() -> Self {
        Self {
            closed: watch::channel(false).0,
            operations: AtomicUsize::new(0),
            tasks: AtomicUsize::new(0),
            handles: Mutex::new(Vec::new()),
            validations: AtomicUsize::new(0),
            commands: Mutex::new(Vec::new()),
            since: Mutex::new(None),
        }
    }
}

#[derive(Clone, Copy, Debug)]
enum Kind {
    Operation,
    Task,
    Validation,
}

/// One operation or task, counted until this is dropped
#[derive(Debug)]
#[must_use]
pub struct Counted(Arc<JobGate>, Kind);

impl Counted {
    fn new(gate: &Arc<JobGate>, kind: Kind) -> Self {
        gate.counter(kind).fetch_add(1, Ordering::SeqCst);
        Self(Arc::clone(gate), kind)
    }
}

impl Drop for Counted {
    fn drop(&mut self) {
        self.0.counter(self.1).fetch_sub(1, Ordering::SeqCst);
    }
}

impl JobGate {
    fn counter(&self, kind: Kind) -> &AtomicUsize {
        match kind {
            Kind::Operation => &self.operations,
            Kind::Task => &self.tasks,
            Kind::Validation => &self.validations,
        }
    }

    /// Storage operations under way, those whose caller has given up included
    pub fn operations(&self) -> usize {
        self.operations.load(Ordering::SeqCst)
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
            "{} storage operation(s) and {} task(s) of it have not ended, {seconds:.0} s after the stop",
            self.operations(),
            self.tasks.load(Ordering::SeqCst)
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
        }
        .await
    }

    /// See the function [`spawn`].
    pub fn spawn<F>(self: &Arc<Self>, future: F) -> JoinHandle<F::Output>
    where
        F: Future + Send + 'static,
        F::Output: Send + 'static,
    {
        let counted = Counted::new(self, Kind::Task);
        let handle = tokio::spawn(async move {
            let _counted = counted;
            future.await
        });
        let mut handles = self.handles.lock().expect("gate");
        // Prepare starts a task for each object: do not keep the handles of those that have ended.
        if handles.len() == handles.capacity() {
            handles.retain(|h| !h.is_finished());
        }
        handles.push(handle.abort_handle());
        handle
    }

    /// Run the work of a job. If the gate is closed meanwhile, the work is given up as soon as none of its operations is
    /// under way, and the result is None. The gate is closed afterwards in any case: call [`JobGate::finish`] next.
    pub async fn run_job<T>(&self, work: impl Future<Output = T>) -> Option<T> {
        let stopped = async {
            self.wait_closed().await;
            self.wait_for_operations().await;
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
        while self.operations() > 0 {
            tokio::time::sleep(JOB_STOP_POLL_INTERVAL).await;
            self.report(&mut reported);
        }
    }

    fn report(&self, reported: &mut Instant) {
        if reported.elapsed() >= JOB_STOP_REPORT_INTERVAL {
            *reported = Instant::now();
            warn!(
                "The job is stopping, and the agent stays busy until it has: {}. An operation that never returns needs a restart of the agent.",
                self.waiting_for()
            );
        }
    }

    /// Wait until no operation and no task of the job is left. The gate stays closed, see [`JobGate::reopen`].
    pub async fn finish(&self) {
        self.close();
        let mut reported = Instant::now();
        loop {
            self.wait_for_operations().await;
            // Nothing is under way, so ending the tasks cuts off no operation. A task may have started another one
            // meanwhile, therefore this is repeated.
            for handle in self.handles.lock().expect("gate").drain(..) {
                handle.abort();
            }
            if self.tasks.load(Ordering::SeqCst) == 0 && self.operations() == 0 {
                return;
            }
            tokio::time::sleep(JOB_STOP_POLL_INTERVAL).await;
            self.report(&mut reported);
        }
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
            if let Ok(runtime) = tokio::runtime::Handle::try_current() {
                runtime.spawn(async move {
                    let _ = work.await;
                    drop(counted);
                });
            }
        }
    }
}

/// A store whose operations pass the gate
pub struct GatedStore {
    store: Arc<dyn ObjectStore>,
    gate: Arc<JobGate>,
}

impl GatedStore {
    pub fn new(store: Box<dyn ObjectStore>, gate: Arc<JobGate>) -> Self {
        Self {
            store: Arc::from(store),
            gate,
        }
    }
}

/// `gated_call!(self, [s, uri = uri.to_string()] s.get(&uri))`: the arguments are owned by the operation.
macro_rules! gated_call {
    ($self:ident, [$store:ident $(, $name:ident = $value:expr)*] $call:expr) => {{
        let $store = Arc::clone(&$self.store);
        $(let $name = $value;)*
        $self.gate.operation(async move { $call.await }).await
    }};
}

/// The two kinds of listing a store has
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
    let (gate, store, uri) = (
        Arc::clone(&store.gate),
        Arc::clone(&store.store),
        uri.to_string(),
    );
    Box::pin(async_stream::stream! {
        let (send, mut receive) = tokio::sync::mpsc::channel(LISTING_READ_AHEAD);
        let of_task = Arc::clone(&gate);
        gate.spawn(async move {
            let mut items = match kind {
                Listing::Stream { recursive } => store.list_stream(&uri, recursive),
                Listing::WithPrefix => store.list_objects_with_prefix(&uri),
            };
            loop {
                let counted = of_task.enter().await;
                let item = items.next().await;
                drop(counted);
                let end = item.is_none();
                if send.send(item).await.is_err() || end {
                    return;
                }
            }
        });
        loop {
            match receive.recv().await {
                Some(Some(item)) => yield item,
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
        gated_call!(self, [s, uri = uri.to_string()] s.get(&uri))
    }

    async fn get_range(&self, uri: &str, offset: u64, length: Option<u64>) -> Result<Bytes> {
        gated_call!(self, [s, uri = uri.to_string()] s
            .get_range(&uri, offset, length))
    }

    async fn put(&self, uri: &str, data: Bytes) -> Result<()> {
        gated_call!(self, [s, uri = uri.to_string()] s.put(&uri, data))
    }

    async fn put_multipart(&self, uri: &str, data: Bytes, part_size: Option<usize>) -> Result<()> {
        gated_call!(self, [s, uri = uri.to_string()] s
            .put_multipart(&uri, data, part_size))
    }

    async fn list(&self, uri_prefix: &str, recursive: bool) -> Result<Vec<String>> {
        gated_call!(self, [s, uri = uri_prefix.to_string()] s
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
        gated_call!(self, [s, uri = uri.to_string()] s.stat(&uri))
    }

    async fn delete(&self, uri: &str) -> Result<()> {
        gated_call!(self, [s, uri = uri.to_string()] s.delete(&uri))
    }

    async fn delete_batch(&self, uris: &[String]) -> Result<()> {
        gated_call!(self, [s, uris = uris.to_vec()] s.delete_batch(&uris))
    }

    async fn delete_prefix(&self, uri_prefix: &str) -> Result<()> {
        gated_call!(self, [s, uri = uri_prefix.to_string()] s
            .delete_prefix(&uri))
    }

    async fn create_container(&self, name: &str) -> Result<()> {
        gated_call!(self, [s, name = name.to_string()] s.create_container(&name))
    }

    async fn delete_container(&self, name: &str) -> Result<()> {
        gated_call!(self, [s, name = name.to_string()] s.delete_container(&name))
    }

    async fn exists(&self, uri: &str) -> Result<bool> {
        gated_call!(self, [s, uri = uri.to_string()] s.exists(&uri))
    }

    /// The buffer belongs to the caller, so this one ends when the caller gives up.
    async fn get_into(&self, uri: &str, dst: &mut [u8], progress: &ReceiveProgress) -> Result<()> {
        let _counted = self.gate.enter().await;
        self.store.get_into(uri, dst, progress).await
    }

    async fn head(&self, uri: &str) -> Result<Option<HeadMetadata>> {
        gated_call!(self, [s, uri = uri.to_string()] s.head(&uri))
    }

    async fn get_with_validation(
        &self,
        uri: &str,
        expected_checksum: Option<&str>,
    ) -> Result<Bytes> {
        let sum = expected_checksum.map(str::to_string);
        gated_call!(self, [s, uri = uri.to_string()] s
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
        gated_call!(self, [s, uri = uri.to_string()] s
            .get_range_with_validation(&uri, offset, length, sum.as_deref()))
    }

    async fn load_checkpoint_with_validation(
        &self,
        checkpoint_uri: &str,
        expected_checksum: Option<&str>,
    ) -> Result<Vec<u8>> {
        let sum = expected_checksum.map(str::to_string);
        gated_call!(self, [s, uri = checkpoint_uri.to_string()] s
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
        gated_call!(self, [s] s.copy(&from, &to))
    }

    async fn rename(&self, src_uri: &str, dst_uri: &str) -> Result<()> {
        let (from, to) = (src_uri.to_string(), dst_uri.to_string());
        gated_call!(self, [s] s.rename(&from, &to))
    }

    /// Only the opening passes the gate, not what is written later: no stage of a job uses writers.
    async fn get_writer(&self, uri: &str) -> Result<Box<dyn ObjectWriter>> {
        gated_call!(self, [s, uri = uri.to_string()] s.get_writer(&uri))
    }

    async fn get_writer_with_compression(
        &self,
        uri: &str,
        compression: CompressionConfig,
    ) -> Result<Box<dyn ObjectWriter>> {
        gated_call!(self, [s, uri = uri.to_string()] s
            .get_writer_with_compression(&uri, compression))
    }

    async fn create_writer(
        &self,
        uri: &str,
        options: WriterOptions,
    ) -> Result<Box<dyn ObjectWriter>> {
        gated_call!(self, [s, uri = uri.to_string()] s
            .create_writer(&uri, options))
    }

    async fn get_optimized(&self, uri: &str) -> Result<Bytes> {
        gated_call!(self, [s, uri = uri.to_string()] s.get_optimized(&uri))
    }

    async fn get_range_optimized(
        &self,
        uri: &str,
        offset: u64,
        length: Option<u64>,
        chunk_size: Option<usize>,
        max_concurrency: Option<usize>,
    ) -> Result<Bytes> {
        gated_call!(self, [s, uri = uri.to_string()] s.get_range_optimized(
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
            sizes.extend(gated_call!(self, [s, uris = piece.to_vec()] s
                .pre_stat_objects(&uris, max_concurrent))?);
        }
        Ok(sizes)
    }

    /// In pieces, like `pre_stat_objects`. The store keeps the sizes itself.
    async fn pre_stat_and_cache(&self, uris: &[String], max_concurrent: usize) -> Result<usize> {
        let mut count = 0;
        for piece in pre_stat_pieces(uris, max_concurrent) {
            count += gated_call!(self, [s, uris = piece.to_vec()] s
                .pre_stat_and_cache(&uris, max_concurrent))?;
        }
        Ok(count)
    }

    async fn mkdir(&self, uri: &str) -> Result<()> {
        gated_call!(self, [s, uri = uri.to_string()] s.mkdir(&uri))
    }

    async fn rmdir(&self, uri: &str, recursive: bool) -> Result<()> {
        gated_call!(self, [s, uri = uri.to_string()] s.rmdir(&uri, recursive))
    }

    async fn update_metadata(&self, uri: &str, metadata: &HashMap<String, String>) -> Result<()> {
        let metadata = metadata.clone();
        gated_call!(self, [s, uri = uri.to_string()] s.update_metadata(&uri, &metadata))
    }

    async fn update_properties(&self, uri: &str, properties: &ObjectProperties) -> Result<()> {
        let properties = properties.clone();
        gated_call!(self, [s, uri = uri.to_string()] s.update_properties(&uri, &properties))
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
        assert_eq!(gate.operations(), 1);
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
        let store = GatedStore::new(plain, Arc::clone(&gate));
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

    /// A store in which every method says that it was reached
    #[derive(Default)]
    struct Echo {
        sizes: Mutex<Vec<String>>,
    }

    macro_rules! echo {
        ($($name:ident($($arg:ident: $kind:ty),*) -> $result:ty;)*) => {
            #[async_trait::async_trait]
            #[deny(clippy::missing_trait_methods)]
            impl ObjectStore for Echo {
                $(async fn $name(&self, $($arg: $kind),*) -> Result<$result> {
                    $(let _ = $arg;)*
                    anyhow::bail!(concat!("reached ", stringify!($name)))
                })*
                fn list_stream<'a>(
                    &'a self,
                    _: &'a str,
                    _: bool,
                ) -> Pin<Box<dyn Stream<Item = Result<String>> + Send + 'a>> {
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
    #[tokio::test]
    async fn every_method_reaches_the_store() {
        use futures::StreamExt;
        let echo = Arc::new(Echo::default());
        let gate = new_gate();
        let s = GatedStore {
            store: echo.clone(),
            gate: Arc::clone(&gate),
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
}
