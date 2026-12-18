//! Op-log replay functionality for sai3-bench v0.5.0
//!
//! Implements timing-faithful workload replay using s3dlio-oplog streaming reader.
//! The log is streamed; memory is bounded by the number of unfinished operations
//! (`max_pending`), whatever the size of the log.
//!
//! ## Backpressure System (v0.8.9+)
//!
//! When the target storage cannot sustain the recorded I/O rate, replay switches
//! to "best-effort" mode. The mode is a status that the replay reports (in the log and in
//! the summary): in every mode an operation starts at its scheduled time or, if it is late,
//! at once; no operation ever starts before its scheduled time. If mode oscillation
//! (flapping) is detected, the status stays best-effort for the rest of the log.

use anyhow::{Context, Result};
use bytes::Bytes;
use futures::stream::FuturesUnordered;
use futures::{FutureExt, StreamExt};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tracing::{debug, info, warn};

// Use s3dlio-oplog types instead of our own
pub use s3dlio_oplog::{OpLogEntry, OpLogStreamReader, OpType};

use crate::object_order::{recorded_end, RecordedOrderTracker};
use crate::precise_timer::PreciseTimer;
use crate::remap::{RemapConfig, RemapEngine};
use crate::workload::{
    delete_object_cached_simple,
    get_object_cached_simple,
    list_objects_cached_simple,
    put_object_cached_simple,
    stat_object_cached_simple,
    StoreCache, // v0.8.9: Use shared cache type from workload
};

// =============================================================================
// Backpressure Types (v0.8.9+)
// =============================================================================

/// Replay execution mode for backpressure control
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReplayMode {
    /// The replay keeps up: operations start at their scheduled time
    Normal,
    /// The replay is behind the recording (see `lag_threshold`)
    BestEffort,
}

impl std::fmt::Display for ReplayMode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ReplayMode::Normal => write!(f, "normal"),
            ReplayMode::BestEffort => write!(f, "best-effort"),
        }
    }
}

/// Tracks mode transitions to detect flapping (oscillation)
#[derive(Debug)]
pub struct FlappingTracker {
    /// Timestamps of mode transitions within the current minute window
    transitions: Vec<Instant>,
    /// Maximum transitions per minute before the replay stays in best-effort mode
    max_per_minute: u32,
}

impl FlappingTracker {
    /// Create a new flapping tracker
    pub fn new(max_per_minute: u32) -> Self {
        Self {
            transitions: Vec::with_capacity(max_per_minute as usize + 1),
            max_per_minute,
        }
    }

    /// Record a mode transition and return true if flap limit exceeded
    pub fn record_transition(&mut self) -> bool {
        let now = Instant::now();

        // Remove transitions older than 1 minute
        let one_minute_ago = now - Duration::from_secs(60);
        self.transitions.retain(|&t| t > one_minute_ago);

        // Add current transition
        self.transitions.push(now);

        // Check if we've exceeded the limit
        self.transitions.len() > self.max_per_minute as usize
    }

    /// Get the current count of transitions in the last minute
    pub fn transition_count(&self) -> usize {
        self.transitions.len()
    }
}

/// Controls backpressure behavior during replay
#[derive(Debug)]
pub struct BackpressureController {
    /// Current execution mode
    mode: ReplayMode,
    /// Lag threshold to switch to best-effort mode
    lag_threshold: Duration,
    /// Recovery threshold to switch back to normal mode
    recovery_threshold: Duration,
    /// Tracks mode transitions to detect flapping
    flap_tracker: FlappingTracker,
    /// How long running operations get to finish when the replay ends early
    drain_timeout: Duration,
    /// Total mode transitions during this replay
    total_transitions: u64,
    /// Whether the flap limit was exceeded (the mode is then pinned to best-effort)
    flap_limit_exceeded: bool,
}

impl BackpressureController {
    /// Create a new backpressure controller with given thresholds
    pub fn new(
        lag_threshold: Duration,
        recovery_threshold: Duration,
        max_flaps_per_minute: u32,
        drain_timeout: Duration,
    ) -> Self {
        // Validate thresholds
        if recovery_threshold >= lag_threshold {
            warn!(
                "recovery_threshold ({:?}) should be less than lag_threshold ({:?}) for proper hysteresis",
                recovery_threshold, lag_threshold
            );
        }

        Self {
            mode: ReplayMode::Normal,
            lag_threshold,
            recovery_threshold,
            flap_tracker: FlappingTracker::new(max_flaps_per_minute),
            drain_timeout,
            total_transitions: 0,
            flap_limit_exceeded: false,
        }
    }

    /// Create from YAML backpressure config
    pub fn from_config(config: &crate::config::ReplayConfig) -> Self {
        Self::new(
            config.lag_threshold,
            config.recovery_threshold,
            config.max_flaps_per_minute,
            config.drain_timeout,
        )
    }

    /// Create with default settings
    pub fn default_controller() -> Self {
        Self::new(
            crate::constants::DEFAULT_REPLAY_LAG_THRESHOLD,
            crate::constants::DEFAULT_REPLAY_RECOVERY_THRESHOLD,
            crate::constants::DEFAULT_REPLAY_MAX_FLAPS_PER_MINUTE,
            crate::constants::DEFAULT_REPLAY_DRAIN_TIMEOUT,
        )
    }

    /// Update the mode from the lag of an operation that has just started.
    ///
    /// If this would be one switch too many within a minute (`max_flaps_per_minute`), the
    /// controller stays in best-effort mode for the rest of the replay (and says so once);
    /// the replay does not stop.
    pub fn update(&mut self, current_lag: Duration) {
        if self.flap_limit_exceeded {
            return; // pinned in best-effort mode
        }
        let old_mode = self.mode;
        let next = match old_mode {
            ReplayMode::Normal if current_lag > self.lag_threshold => ReplayMode::BestEffort,
            ReplayMode::BestEffort if current_lag < self.recovery_threshold => ReplayMode::Normal,
            _ => return,
        };

        if self.flap_tracker.record_transition() {
            self.flap_limit_exceeded = true;
            warn!(
                "Backpressure: more than {} mode switches in a minute ({} in the last minute); the replay is reported as best-effort for the rest of the log (operations still never start before their scheduled time)",
                self.flap_tracker.max_per_minute,
                self.flap_tracker.transition_count()
            );
            if old_mode == ReplayMode::Normal {
                self.mode = ReplayMode::BestEffort;
                self.total_transitions += 1;
            }
            return;
        }

        self.mode = next;
        self.total_transitions += 1;
        match next {
            ReplayMode::BestEffort => info!(
                "Backpressure: the replay is behind the recording: best-effort mode (lag={:?} > threshold={:?}); operations still never start before their scheduled time",
                current_lag, self.lag_threshold
            ),
            ReplayMode::Normal => info!(
                "Backpressure: the replay has caught up: normal mode (lag={:?} < threshold={:?})",
                current_lag, self.recovery_threshold
            ),
        }
        debug!(
            "Backpressure mode changed: {} -> {} (total transitions: {})",
            old_mode, self.mode, self.total_transitions
        );
    }

    /// Get current replay mode
    pub fn mode(&self) -> ReplayMode {
        self.mode
    }

    /// Whether the flap limit was exceeded, which keeps the replay in best-effort mode
    pub fn is_flap_limited(&self) -> bool {
        self.flap_limit_exceeded
    }

    /// How long operations already running get to finish when the replay ends early
    pub fn drain_timeout(&self) -> Duration {
        self.drain_timeout
    }

    /// Get total transitions during replay
    pub fn total_transitions(&self) -> u64 {
        self.total_transitions
    }
}

// =============================================================================
// Replay Runtime Configuration
// =============================================================================

/// Replay runtime configuration (distinct from YAML ReplayConfig)
///
/// This struct configures a specific replay execution, while `config::ReplayConfig`
/// controls YAML-based backpressure settings.
#[derive(Debug, Clone)]
pub struct ReplayRunConfig {
    pub op_log_path: PathBuf,
    pub target_uri: Option<String>,
    pub speed: f64,
    pub continue_on_error: bool,
    /// Maximum operations whose I/O is in progress at the same time; operations that only
    /// wait do not count (see `ReplayOptions::max_pending` for the memory bound)
    pub max_concurrent: Option<usize>,
    /// Optional remap configuration for advanced URI transformations
    pub remap_config: Option<RemapConfig>,
    /// Optional backpressure configuration (v0.8.9+)
    /// If None, uses default backpressure settings
    pub backpressure: Option<crate::config::ReplayConfig>,
}

impl Default for ReplayRunConfig {
    fn default() -> Self {
        Self {
            op_log_path: PathBuf::new(),
            target_uri: None,
            speed: 1.0,
            continue_on_error: false,
            max_concurrent: Some(crate::constants::DEFAULT_REPLAY_MAX_CONCURRENT),
            remap_config: None,
            backpressure: None, // Use default backpressure settings
        }
    }
}

/// Statistics from replay execution
#[derive(Debug, Default)]
pub struct ReplayStats {
    pub total_operations: u64,
    pub completed_operations: u64,
    pub failed_operations: u64,
    pub skipped_operations: u64,
    /// Backpressure statistics (v0.8.9+)
    pub mode_transitions: u64,
    /// Whether the mode switched more than `max_flaps_per_minute` times in a minute, so that
    /// the status stayed best-effort for the rest of the log
    pub best_effort_pinned: bool,
    /// Whether the replay ended before the end of the log (an error without
    /// `--continue-on-error`, an unreadable row, a crashed task)
    pub stopped_early: bool,
    /// Operations of the log that were never attempted, when the replay ended early
    pub not_attempted: u64,
    /// Operations still running when the replay ended early, and abandoned after
    /// `drain_timeout`
    pub abandoned_operations: u64,
    /// Operations that started their I/O (the lag below is measured over these)
    pub operations_started: u64,
    /// Lag at the start of an operation's I/O: actual start minus scheduled start, which
    /// includes the time spent waiting for a free place (`max_concurrent`) and for the
    /// operations it follows (the object order). Peak over all operations.
    pub peak_lag: Duration,
    /// Mean of the same lag over all operations that started
    pub mean_lag: Duration,
    /// Time spent in best-effort mode
    pub best_effort_time: Duration,
    /// How long the replay took, from the first operation to the end of the last
    pub replay_time: Duration,
    /// How long the log spans: first start to last recorded end (start + duration), divided
    /// by the speed
    pub log_span: Duration,
}

/// A duration for the summary: seconds from one second up, else milliseconds.
fn fmt_duration(d: Duration) -> String {
    if d >= Duration::from_secs(1) {
        format!("{:.1}s", d.as_secs_f64())
    } else if d >= Duration::from_millis(1) {
        format!("{:.1}ms", d.as_secs_f64() * 1e3)
    } else {
        format!("{}us", d.as_micros())
    }
}

impl ReplayStats {
    /// Replay time divided by the time the log spans, or `None` if the log spans no time.
    pub fn time_ratio(&self) -> Option<f64> {
        (self.log_span > Duration::ZERO)
            .then(|| self.replay_time.as_secs_f64() / self.log_span.as_secs_f64())
    }

    /// The summary the `replay` command prints. The lag statistics are always included.
    pub fn summary(&self) -> String {
        let mut out = String::new();
        out.push_str("Replay Summary:\n");
        out.push_str(&format!("  Total operations: {}\n", self.total_operations));
        out.push_str(&format!("  Completed: {}\n", self.completed_operations));
        out.push_str(&format!("  Failed: {}\n", self.failed_operations));
        out.push_str(&format!("  Skipped: {}\n", self.skipped_operations));
        if self.not_attempted > 0 {
            out.push_str(&format!("  Not attempted: {}\n", self.not_attempted));
        }
        if self.abandoned_operations > 0 {
            out.push_str(&format!(
                "  Abandoned (still running when the replay stopped): {}\n",
                self.abandoned_operations
            ));
        }
        match self.time_ratio().filter(|_| !self.stopped_early) {
            Some(ratio) => out.push_str(&format!(
                "  Replay time: {} vs original {} ({:.1}%)\n",
                fmt_duration(self.replay_time),
                fmt_duration(self.log_span),
                ratio * 100.0
            )),
            None if self.stopped_early => out.push_str(&format!(
                "  Replay time: {} (the replay stopped early)\n",
                fmt_duration(self.replay_time)
            )),
            None => out.push_str(&format!(
                "  Replay time: {} (the log spans no time)\n",
                fmt_duration(self.replay_time)
            )),
        }
        out.push_str("\nBackpressure Statistics:\n");
        out.push_str(&format!(
            "  Operations started: {}\n",
            self.operations_started
        ));
        out.push_str(&format!(
            "  Mean lag at start: {}\n",
            fmt_duration(self.mean_lag)
        ));
        out.push_str(&format!("  Peak lag: {}\n", fmt_duration(self.peak_lag)));
        out.push_str(&format!("  Mode transitions: {}\n", self.mode_transitions));
        out.push_str(&format!(
            "  Time in best-effort mode: {}\n",
            fmt_duration(self.best_effort_time)
        ));
        if self.best_effort_pinned {
            out.push_str(
                "  Stayed in best-effort mode for the rest of the log (more than max_flaps_per_minute mode switches in a minute); operations never started before their scheduled time\n",
            );
        }
        out
    }
}

/// The error returned when replay stops at a row the reader rejects. The reader's message
/// already names the file line, the row index and the operation (and says an op such as
/// DELETE_PREFIX is "not supported for exact replay"); it is repeated in the outermost
/// message so that it is shown without the error chain being expanded.
fn row_error(e: anyhow::Error) -> anyhow::Error {
    let msg = format!(
        "replay stopped at an unsupported or unreadable op-log row: {e:#} \
         (operations before this row, if any, have already run, and operations already submitted may have changed storage; use --continue-on-error to skip such rows)"
    );
    anyhow::anyhow!(msg)
}

/// The error of a replay that ended before the end of the log: an operation failed without
/// `--continue-on-error`, a row could not be read, or a task crashed. It carries the statistics
/// so far (the `replay` command prints them before it exits with an error); find it with
/// `anyhow::Error::downcast_ref`.
#[derive(Debug)]
pub struct ReplayStopped {
    /// Why the replay stopped
    pub reason: String,
    /// The statistics when it stopped, with `not_attempted` and `abandoned_operations`
    pub stats: ReplayStats,
}

impl std::fmt::Display for ReplayStopped {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{}\nThe replay ended early: {} of {} operations in the log were not attempted",
            self.reason, self.stats.not_attempted, self.stats.total_operations
        )?;
        if self.stats.abandoned_operations > 0 {
            write!(
                f,
                " and {} still running were abandoned after drain_timeout",
                self.stats.abandoned_operations
            )?;
        }
        Ok(())
    }
}

impl std::error::Error for ReplayStopped {}

/// How an operation task ended, when it did not fail.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Outcome {
    /// The operation ran and succeeded
    Done,
    /// The replay ended early before the operation started its I/O
    NotStarted,
}

/// Main replay orchestrator with streaming op-log processing
///
/// This version uses OpLogStreamReader for constant memory usage (~1.5 MB)
/// regardless of op-log file size, supporting multi-GB operation logs.
///
/// # Memory Efficiency
///
/// - **Old (v0.4.0)**: Loads entire op-log into Vec (e.g., 1M ops = ~100 MB)
/// - **New (v0.5.0)**: Streams operations (constant ~1.5 MB via s3dlio-oplog)
///
/// # Timing Model
///
/// Uses on-demand spawning with absolute timeline scheduling:
/// 1. First operation becomes time=0 (epoch)
/// 2. Each subsequent operation scheduled at: epoch + (op.start - first.start) / speed
/// 3. Tasks spawned as we stream, at most `max_pending` unfinished (a memory bound); a task
///    waits for its time and for the operations it follows, then takes one of
///    `max_concurrent` places for its I/O. It waits on one shared precise timer (`crate::precise_timer`), not on a
///    thread of its own, and with `ReplayOptions::object_order` for the earlier operations on its object
///    (`crate::object_order`)
///
/// # Backpressure (v0.8.9+)
///
/// When replay falls behind the recorded timing (lag is measured when an operation's I/O
/// starts, including the wait for a free place and for the operations it follows). The mode
/// is a status: operations never start before their scheduled time in either mode, and a late
/// operation starts at once in either, so the replay catches up whenever the target allows.
/// 1. If the lag exceeds lag_threshold (default 5s), switch to best-effort mode
/// 2. If lag < recovery_threshold (default 1s), recover to normal mode
/// 3. If the mode switches more than max_flaps_per_minute (default 3) times in a minute,
///    stay in best-effort mode and finish the log
///
/// # Example
///
/// ```no_run
/// use sai3_bench::replay_streaming::{ReplayRunConfig, replay_workload_streaming};
/// use std::path::PathBuf;
///
/// # #[tokio::main]
/// # async fn main() -> Result<(), anyhow::Error> {
/// let config = ReplayRunConfig {
///     op_log_path: PathBuf::from("large_workload.tsv.zst"),
///     target_uri: Some("s3://test-bucket/replay/".to_string()),
///     speed: 2.0,  // 2x faster
///     continue_on_error: true,
///     max_concurrent: Some(500),
///     remap_config: None,
///     backpressure: None, // Use default settings
/// };
///
/// let stats = replay_workload_streaming(config).await?;
/// println!("Completed: {}/{}", stats.completed_operations, stats.total_operations);
/// # Ok(())
/// # }
/// ```
pub async fn replay_workload_streaming(config: ReplayRunConfig) -> Result<ReplayStats> {
    replay_workload_streaming_with(config, ReplayOptions::default()).await
}

/// Options of the streaming replay that are not part of [`ReplayRunConfig`].
#[derive(Debug, Clone, Copy)]
pub struct ReplayOptions {
    /// Keep the order of dependent operations on one object (the destination URI, after
    /// `--target` or `--remap`): an operation waits for an earlier one on the same object
    /// only if the log shows that the earlier one had ended when the later one started
    /// (recorded end = start + duration; no duration counts as ended), and at least one of
    /// the two writes or deletes. Reads never wait for reads, operations that overlapped in
    /// the recording stay concurrent, and a failed operation counts as finished. It also
    /// holds in best-effort mode. The default is
    /// [`DEFAULT_REPLAY_OBJECT_ORDER`](crate::constants::DEFAULT_REPLAY_OBJECT_ORDER).
    pub object_order: bool,
    /// How many operations the reader may have submitted that have not finished: those
    /// waiting for their time, for the operations they follow or for a free place, and those
    /// running. It bounds memory only; it does not limit concurrency (that is
    /// `max_concurrent`, which counts operations whose I/O is in progress) and is raised to
    /// `max_concurrent` if it is smaller. The default is
    /// [`DEFAULT_REPLAY_MAX_PENDING`](crate::constants::DEFAULT_REPLAY_MAX_PENDING).
    pub max_pending: usize,
    /// How many of the most recent operations decide the mode: the replay counts as behind
    /// the recording when even the one with the smallest lag among the last `lag_window`
    /// operations that started was late. See
    /// [`DEFAULT_REPLAY_LAG_WINDOW`](crate::constants::DEFAULT_REPLAY_LAG_WINDOW).
    pub lag_window: usize,
}

impl Default for ReplayOptions {
    fn default() -> Self {
        Self {
            object_order: crate::constants::DEFAULT_REPLAY_OBJECT_ORDER,
            max_pending: crate::constants::DEFAULT_REPLAY_MAX_PENDING,
            lag_window: crate::constants::DEFAULT_REPLAY_LAG_WINDOW,
        }
    }
}

/// Completion signal of one operation: set when the operation ends, however it ends
/// (success, failure, panic, abort), because the guard is dropped with the task.
struct DoneGuard(tokio::sync::watch::Sender<bool>);

impl Drop for DoneGuard {
    fn drop(&mut self) {
        self.0.send_replace(true);
    }
}

/// What an operation must wait for before it runs, and the signal it gives when it is done.
struct OrderGate {
    waits: Vec<tokio::sync::watch::Receiver<bool>>,
    done: DoneGuard,
}

/// Per-object ordering state of one replay (only when `ReplayOptions::object_order`).
struct OrderState {
    tracker: RecordedOrderTracker<String, tokio::sync::watch::Receiver<bool>>,
    registered: usize,
}

/// How many registrations pass between two prunings of finished objects.
const ORDER_PRUNE_INTERVAL: usize = 100_000;

impl OrderState {
    fn new() -> Self {
        Self {
            tracker: RecordedOrderTracker::new(),
            registered: 0,
        }
    }

    /// Register `entry` (entries are registered in recorded order) on the object `key` (its
    /// destination URI) and return its gate.
    fn gate(&mut self, entry: &OpLogEntry, key: String) -> OrderGate {
        let (tx, rx) = tokio::sync::watch::channel(false);
        let is_write = matches!(entry.op, OpType::PUT | OpType::DELETE);
        let end = recorded_end(entry.start, entry.duration_ns);
        let waits = self
            .tracker
            .register(key, is_write, rx, entry.start, end, |h| !*h.borrow());
        self.registered += 1;
        if self.registered.is_multiple_of(ORDER_PRUNE_INTERVAL) {
            self.tracker.prune(|h| !*h.borrow());
        }
        OrderGate {
            waits,
            done: DoneGuard(tx),
        }
    }
}

/// Executes one operation against a store. The replay uses [`StoreExecutor`]; tests use a
/// store of their own with delays.
trait OperationExecutor: Send + Sync + 'static {
    /// The data to write, for a PUT. This can take long for a large object, so it is done before
    /// the operation starts and never counts as the store's time.
    fn data_for(&self, entry: &OpLogEntry) -> Option<Bytes>;

    fn execute<'a>(
        &'a self,
        entry: &'a OpLogEntry,
        uri: &'a str,
        data: Option<Bytes>,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<()>> + Send + 'a>>;
}

/// The real stores, through the shared store cache.
struct StoreExecutor {
    cache: StoreCache,
}

impl OperationExecutor for StoreExecutor {
    fn data_for(&self, entry: &OpLogEntry) -> Option<Bytes> {
        // Random data (dedup 1, compress 1), handed to the store without a copy
        (entry.op == OpType::PUT)
            .then(|| crate::data_gen_pool::generate_data_optimized(entry.bytes as usize, 1, 1))
    }

    fn execute<'a>(
        &'a self,
        entry: &'a OpLogEntry,
        uri: &'a str,
        data: Option<Bytes>,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<()>> + Send + 'a>> {
        Box::pin(execute_operation(entry, uri, data, &self.cache))
    }
}

/// The destination of an operation: the URI it runs against after `--remap` or `--target`
/// (priority: remap > simple retargeting), or its own name if neither is given.
fn destination_uri(
    entry: &OpLogEntry,
    remap: Option<&RemapEngine>,
    target: Option<&str>,
) -> Result<String> {
    if let Some(engine) = remap {
        let original_uri = format!("{}{}", entry.endpoint, entry.file);
        engine
            .remap(&original_uri)
            .context("Failed to apply remap rules")
    } else if let Some(target) = target {
        translate_uri(&entry.file, &entry.endpoint, target)
    } else {
        Ok(format!("{}{}", entry.endpoint, entry.file))
    }
}

/// [`replay_workload_streaming`] with options; see [`ReplayOptions`].
pub async fn replay_workload_streaming_with(
    config: ReplayRunConfig,
    options: ReplayOptions,
) -> Result<ReplayStats> {
    // v0.8.9: one shared store cache avoids a store creation per operation
    let store_cache: StoreCache = Arc::new(std::sync::Mutex::new(HashMap::new()));
    // The data generator starts its threads when it is first used. Do that before the clock starts, or the first write
    // would be late by that time.
    drop(crate::data_gen_pool::generate_data_optimized(1, 1, 1));
    replay_engine(
        config,
        options,
        Arc::new(StoreExecutor { cache: store_cache }),
    )
    .await
}

/// State shared by the reader and the operation tasks.
struct Shared {
    inner: std::sync::Mutex<SharedInner>,
    /// Set when the replay ends early: operations that have not started their I/O give up.
    stop_tx: tokio::sync::watch::Sender<bool>,
    /// One permit for each operation whose I/O may be in progress (`max_concurrent`). An
    /// operation takes it only when it is about to start its I/O, after it has waited for its
    /// time and for the operations it follows, so a waiting operation never holds a place.
    permits: tokio::sync::Semaphore,
    /// Memory for write data generated ahead of time, in MiB.
    data_ahead: Arc<tokio::sync::Semaphore>,
}

struct SharedInner {
    controller: BackpressureController,
    started: u64,
    lag_sum_ns: u128,
    peak_lag: Duration,
    best_effort_since: Option<Instant>,
    best_effort_time: Duration,
    /// The lags of the last `lag_window` operations that started
    recent: std::collections::VecDeque<Duration>,
    lag_window: usize,
}

impl Shared {
    fn new(controller: BackpressureController, max_concurrent: usize, lag_window: usize) -> Self {
        let (stop_tx, _) = tokio::sync::watch::channel(false);
        Self {
            inner: std::sync::Mutex::new(SharedInner {
                controller,
                started: 0,
                lag_sum_ns: 0,
                peak_lag: Duration::ZERO,
                best_effort_since: None,
                best_effort_time: Duration::ZERO,
                recent: std::collections::VecDeque::new(),
                lag_window: lag_window.max(1),
            }),
            stop_tx,
            permits: tokio::sync::Semaphore::new(max_concurrent),
            data_ahead: Arc::new(tokio::sync::Semaphore::new(
                crate::constants::REPLAY_DATA_AHEAD_MIB,
            )),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, SharedInner> {
        // The state is consistent after every statement; a panic in another task while the
        // lock was held must not stop the replay.
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// An operation is about to start its I/O, `lag` after it was scheduled to.
    fn record_start(&self, lag: Duration) {
        let mut g = self.lock();
        g.started += 1;
        g.lag_sum_ns += lag.as_nanos();
        if lag > g.peak_lag {
            g.peak_lag = lag;
        }
        // The mode follows the smallest lag among the last few operations that started: the
        // replay is behind when even the best-placed recent operation was late. Operations
        // run in parallel, so a punctual one and a late one (for example one that waited for
        // a slow object) alternate; a single late operation is not a reason to switch.
        let window = g.lag_window;
        g.recent.push_back(lag);
        while g.recent.len() > window {
            g.recent.pop_front();
        }
        let behind_by = g.recent.iter().copied().min().unwrap_or(lag);
        let before = g.controller.mode();
        g.controller.update(behind_by);
        let after = g.controller.mode();
        if before != after {
            match after {
                ReplayMode::BestEffort => g.best_effort_since = Some(Instant::now()),
                ReplayMode::Normal => {
                    if let Some(since) = g.best_effort_since.take() {
                        g.best_effort_time += since.elapsed();
                    }
                }
            }
        }
    }

    fn drain_timeout(&self) -> Duration {
        self.lock().controller.drain_timeout()
    }

    /// Copy the lag and mode statistics into `stats`.
    fn finish(&self, stats: &mut ReplayStats) {
        let mut g = self.lock();
        if let Some(since) = g.best_effort_since.take() {
            g.best_effort_time += since.elapsed();
        }
        stats.mode_transitions = g.controller.total_transitions();
        stats.best_effort_pinned = g.controller.is_flap_limited();
        stats.operations_started = g.started;
        stats.peak_lag = g.peak_lag;
        stats.mean_lag = match g.started {
            0 => Duration::ZERO,
            n => Duration::from_nanos((g.lag_sum_ns / n as u128).min(u64::MAX as u128) as u64),
        };
        stats.best_effort_time = g.best_effort_time;
    }
}

type Tasks = FuturesUnordered<tokio::task::JoinHandle<Result<Outcome>>>;

/// End the replay early because of `reason`.
///
/// Operations that have not started their I/O give up at once (they are not attempted);
/// operations already running get `drain_timeout` to finish, then are abandoned. The rest of
/// the log is counted (not read into memory) so that the error can say how many operations
/// were not attempted. Returns the error to return from the replay: a [`ReplayStopped`].
async fn stop_early(
    reason: anyhow::Error,
    tasks: &mut Tasks,
    shared: &Shared,
    rest: impl Iterator<Item = Result<OpLogEntry>>,
    mut stats: ReplayStats,
    started_at: Option<Instant>,
) -> anyhow::Error {
    let reason = format!("{reason:#}");
    warn!("Replay stopping early: {reason}");
    shared.stop_tx.send_replace(true);

    // Let the operations that are running finish, for at most drain_timeout
    let deadline = Instant::now() + shared.drain_timeout();
    while !tasks.is_empty() {
        let left = deadline.saturating_duration_since(Instant::now());
        match tokio::time::timeout(left, tasks.next()).await {
            Ok(Some(result)) => {
                // The replay is ending anyway: further failures are only reported
                let _ = handle_task_result(result, &mut stats, true);
            }
            Ok(None) | Err(_) => break,
        }
    }
    if !tasks.is_empty() {
        warn!(
            "Replay stopping: {} operations still running after drain_timeout ({:?}) are abandoned",
            tasks.len(),
            shared.drain_timeout()
        );
        for task in tasks.iter_mut() {
            task.abort();
        }
        while let Some(result) = tasks.next().await {
            let _ = handle_task_result(result, &mut stats, true);
        }
    }

    // Count the rest of the log: those operations were not attempted
    for row in rest {
        match row {
            Ok(_) => stats.total_operations += 1,
            Err(_) => stats.skipped_operations += 1,
        }
    }
    stats.not_attempted = stats
        .total_operations
        .saturating_sub(stats.completed_operations + stats.failed_operations)
        .saturating_sub(stats.abandoned_operations);
    stats.stopped_early = true;
    shared.finish(&mut stats);
    stats.replay_time = started_at.map(|t| t.elapsed()).unwrap_or(Duration::ZERO);
    anyhow::Error::new(ReplayStopped { reason, stats })
}

/// The replay itself, against any [`OperationExecutor`].
///
/// The reader submits one task for each row, at most `max_pending` unfinished at a time. A
/// task waits for its scheduled time (in every mode), then for
/// the operations it follows, then takes one of `max_concurrent` places, measures its lag
/// and runs its I/O. A task holds no place while it waits, and everything it waits for was
/// submitted before it (the log order), so the waits cannot form a cycle.
///
/// If the replay ends early (see [`ReplayStopped`]) it returns that error.
async fn replay_engine(
    config: ReplayRunConfig,
    options: ReplayOptions,
    executor: Arc<dyn OperationExecutor>,
) -> Result<ReplayStats> {
    info!("Starting streaming replay with config: {:?}", config);
    let remap_engine = config
        .remap_config
        .clone()
        .map(RemapEngine::try_new)
        .transpose()?;
    let mut order = options.object_order.then(OrderState::new);

    // Create streaming reader (constant memory)
    let stream = OpLogStreamReader::from_file(&config.op_log_path)
        .context("Failed to open streaming op-log reader")?;

    let mut stats = ReplayStats::default();
    let mut tasks: Tasks = FuturesUnordered::new();
    let max_concurrent = config
        .max_concurrent
        .unwrap_or(crate::constants::DEFAULT_REPLAY_MAX_CONCURRENT)
        .max(1);
    let max_pending = options.max_pending.max(max_concurrent);

    // v0.8.9: Create backpressure controller
    let backpressure = match &config.backpressure {
        Some(bp_config) => BackpressureController::from_config(bp_config),
        None => BackpressureController::default_controller(),
    };
    let shared = Arc::new(Shared::new(
        backpressure,
        max_concurrent,
        options.lag_window,
    ));

    // First pass: Get the first operation to establish epoch.
    //
    // A row the reader rejects (an op s3dlio-oplog does not model, e.g. DELETE_PREFIX, or a
    // malformed row) is handled here exactly like the same row later in the log: with
    // `--continue-on-error` it is warned about, counted in `skipped_operations` and replay
    // goes on with the next row; without it replay stops with an error naming the row.
    // There is deliberately no pre-scan: operations before a later rejected row have
    // already run when replay stops there.
    let mut stream_iter = stream;
    let first_entry = loop {
        match stream_iter.next() {
            Some(Ok(entry)) => break entry,
            Some(Err(e)) => {
                warn!("Skipping unreadable or unsupported op-log row: {:#}", e);
                stats.skipped_operations += 1;
                if !config.continue_on_error {
                    return Err(stop_early(
                        row_error(e),
                        &mut tasks,
                        &shared,
                        stream_iter,
                        stats,
                        None,
                    )
                    .await);
                }
            }
            None => {
                info!("Empty op-log file (no replayable rows)");
                return Ok(stats);
            }
        }
    };

    let first_time = first_entry.start;
    let replay_epoch = Instant::now();
    // The latest recorded end of any operation read so far
    let mut last_end = recorded_end(first_entry.start, first_entry.duration_ns);

    info!(
        "Replay epoch established. First operation: {:?} at {}",
        first_entry.op, first_entry.start
    );

    // Process first entry
    stats.total_operations += 1;
    let uri = destination_uri(
        &first_entry,
        remap_engine.as_ref(),
        config.target_uri.as_deref(),
    );
    let gate = order
        .as_mut()
        .map(|o| o.gate(&first_entry, order_key(&first_entry, &uri)));
    tasks.push(spawn_operation(
        first_entry,
        uri,
        replay_epoch,
        Duration::ZERO, // First operation has no delay
        shared.clone(),
        executor.clone(),
        gate,
    ));

    // Track previous timestamp for order validation
    let mut prev_time = first_time;

    // Stream remaining operations. `stopped` is why the replay ends early, if it does.
    let stopped: Option<anyhow::Error> = 'run: {
        for entry_result in stream_iter.by_ref() {
            // Take the results of operations that have finished, so that a failure is
            // noticed while the log is still being read
            while let Some(Some(result)) = tasks.next().now_or_never() {
                if let Err(e) = handle_task_result(result, &mut stats, config.continue_on_error) {
                    break 'run Some(e);
                }
            }

            let entry = match entry_result {
                Ok(e) => e,
                Err(e) => {
                    warn!("Skipping unreadable or unsupported op-log row: {:#}", e);
                    stats.skipped_operations += 1;
                    if !config.continue_on_error {
                        break 'run Some(row_error(e));
                    }
                    continue;
                }
            };

            stats.total_operations += 1;

            // Validate chronological order
            if entry.start < prev_time {
                let time_delta = prev_time.signed_duration_since(entry.start);
                warn!(
                    "Out-of-order op-log entry detected during replay: operation #{} has start={}, previous={} (went back by {:?})",
                    stats.total_operations,
                    entry.start,
                    prev_time,
                    time_delta
                );
                // Continue anyway - we'll execute immediately (delay will be negative/zero)
            }
            prev_time = entry.start;
            last_end = last_end.max(recorded_end(entry.start, entry.duration_ns));

            // Calculate absolute delay from first operation
            let elapsed = entry.start.signed_duration_since(first_time);
            let delay = match elapsed.to_std() {
                Ok(d) => Duration::from_secs_f64(d.as_secs_f64() / config.speed),
                Err(_) => {
                    warn!("Negative timestamp offset detected, using zero delay");
                    Duration::ZERO
                }
            };

            // Spawn the operation; it measures its own lag when its I/O starts
            let uri = destination_uri(&entry, remap_engine.as_ref(), config.target_uri.as_deref());
            let gate = order
                .as_mut()
                .map(|o| o.gate(&entry, order_key(&entry, &uri)));
            tasks.push(spawn_operation(
                entry,
                uri,
                replay_epoch,
                delay,
                shared.clone(),
                executor.clone(),
                gate,
            ));

            // Bound how far the reader runs ahead (memory only; not a concurrency limit)
            while tasks.len() >= max_pending {
                if let Some(result) = tasks.next().await {
                    if let Err(e) = handle_task_result(result, &mut stats, config.continue_on_error)
                    {
                        break 'run Some(e);
                    }
                }
            }

            // Log progress periodically
            if stats.total_operations % 1000 == 0 {
                debug!(
                    "Progress: {} operations processed, {} tasks pending, mode={}",
                    stats.total_operations,
                    tasks.len(),
                    shared.lock().controller.mode()
                );
            }
        }

        info!(
            "Finished streaming {} operations, waiting for {} remaining tasks",
            stats.total_operations,
            tasks.len()
        );

        // Wait for all remaining tasks to complete
        while let Some(result) = tasks.next().await {
            if let Err(e) = handle_task_result(result, &mut stats, config.continue_on_error) {
                break 'run Some(e);
            }
        }
        None
    };

    if let Some(reason) = stopped {
        return Err(stop_early(
            reason,
            &mut tasks,
            &shared,
            stream_iter,
            stats,
            Some(replay_epoch),
        )
        .await);
    }

    // Record the lag and backpressure statistics
    shared.finish(&mut stats);
    stats.replay_time = replay_epoch.elapsed();
    stats.log_span = (last_end - first_time)
        .to_std()
        .map(|d| Duration::from_secs_f64(d.as_secs_f64() / config.speed))
        .unwrap_or(Duration::ZERO);

    info!(
        "Replay complete: {} total, {} completed, {} failed, {} skipped",
        stats.total_operations,
        stats.completed_operations,
        stats.failed_operations,
        stats.skipped_operations
    );
    info!(
        "Replay time {:?} vs original {:?}; lag at start: mean {:?}, peak {:?}; {} mode transitions, best_effort_time={:?}, best_effort_pinned={}",
        stats.replay_time,
        stats.log_span,
        stats.mean_lag,
        stats.peak_lag,
        stats.mode_transitions,
        stats.best_effort_time,
        stats.best_effort_pinned
    );

    Ok(stats)
}

/// The name an operation is ordered by: its destination URI, or (when the destination cannot
/// be computed, which fails the operation itself) its recorded name.
fn order_key(entry: &OpLogEntry, uri: &Result<String>) -> String {
    match uri {
        Ok(uri) => uri.clone(),
        Err(_) => format!("{}{}", entry.endpoint, entry.file),
    }
}

/// Wait for `fut` unless the replay ends early first (then `None`).
async fn unless_stopped<F: std::future::Future>(
    stop: &mut tokio::sync::watch::Receiver<bool>,
    fut: F,
) -> Option<F::Output> {
    tokio::select! {
        biased;
        _ = stop.wait_for(|stopped| *stopped) => None,
        out = fut => Some(out),
    }
}

/// The data of a write (None for other operations). Large data is generated on a blocking thread, because it takes long;
/// small data is a slice of a buffer that each thread keeps, so it is taken here.
async fn generate(
    executor: &Arc<dyn OperationExecutor>,
    entry: &OpLogEntry,
) -> Result<Option<Bytes>> {
    if entry.op != OpType::PUT {
        return Ok(None);
    }
    if entry.bytes <= crate::constants::REPLAY_SMALL_WRITE_BYTES {
        return Ok(executor.data_for(entry));
    }
    let (executor, entry) = (Arc::clone(executor), entry.clone());
    tokio::task::spawn_blocking(move || executor.data_for(&entry))
        .await
        .context("generating the data of a write crashed")
}

/// Spawn a single operation: it waits for its scheduled time, for the operations it follows
/// and for a free place, then runs. It never starts before its scheduled time. See [`replay_engine`]. If the replay ends early before
/// its I/O has started, it gives up ([`Outcome::NotStarted`]).
fn spawn_operation(
    entry: OpLogEntry,
    uri: Result<String>,
    replay_epoch: Instant,
    delay: Duration,
    shared: Arc<Shared>,
    executor: Arc<dyn OperationExecutor>,
    gate: Option<OrderGate>,
) -> tokio::task::JoinHandle<Result<Outcome>> {
    tokio::spawn(async move {
        let target_time = replay_epoch + delay;
        let mut stop = shared.stop_tx.subscribe();

        // Order per object (only with ReplayOptions::object_order): what this operation must
        // wait for, and the signal it gives when it ends. A sender that is gone counts as
        // finished, so a failed or aborted operation never holds up the ones behind it.
        // `_done` is dropped (and signals) when this task ends, however it ends.
        let (waits, _done) = match gate {
            Some(gate) => (gate.waits, Some(gate.done)),
            None => (Vec::new(), None),
        };

        // The data of a write, generated a little before it is scheduled if there is memory for it. It is only tried, never
        // waited for: an operation that waits for another one must not hold what that one needs.
        let mut data: Option<(Bytes, tokio::sync::OwnedSemaphorePermit)> = None;
        if entry.op == OpType::PUT {
            let begin = target_time
                .checked_sub(crate::constants::REPLAY_DATA_LEAD)
                .unwrap_or(target_time);
            if begin > Instant::now()
                && unless_stopped(&mut stop, PreciseTimer::global().sleep_until(begin))
                    .await
                    .is_none()
            {
                return Ok(Outcome::NotStarted);
            }
            let mib = u32::try_from(entry.bytes.div_ceil(1024 * 1024)).unwrap_or(u32::MAX);
            if let Ok(memory) = Arc::clone(&shared.data_ahead).try_acquire_many_owned(mib) {
                if let Some(bytes) = generate(&executor, &entry).await? {
                    data = Some((bytes, memory));
                }
            }
        }

        // Wait for the scheduled time on the shared precise timer (one thread serves all
        // waiting operations, so they use no blocking-pool threads). This is the same in
        // every mode: an operation never starts before its scheduled time, and one that is
        // late starts at once.
        if target_time > Instant::now()
            && unless_stopped(&mut stop, PreciseTimer::global().sleep_until(target_time))
                .await
                .is_none()
        {
            return Ok(Outcome::NotStarted);
        }

        // Wait for the operations this one must follow
        for mut wait in waits {
            if unless_stopped(&mut stop, wait.wait_for(|finished| *finished))
                .await
                .is_none()
            {
                return Ok(Outcome::NotStarted);
            }
        }

        let uri = uri?;

        // Take a place only now: operations that wait for their time or for other
        // operations do not use up `max_concurrent`.
        let Some(place) = unless_stopped(&mut stop, shared.permits.acquire()).await else {
            return Ok(Outcome::NotStarted);
        };
        let _place = place.ok();

        // No memory for it before: generate the data now. The operation starts later for it, and that shows as lag.
        let (data, _memory) = match data {
            Some((bytes, memory)) => (Some(bytes), Some(memory)),
            None => (generate(&executor, &entry).await?, None),
        };

        // The lag of this operation: when its I/O starts against when it was scheduled,
        // including all the waiting above
        shared.record_start(Instant::now().saturating_duration_since(target_time));

        debug!("Executing {:?} on {}", entry.op, uri);
        executor.execute(&entry, &uri, data).await?;
        Ok(Outcome::Done)
    })
}

/// Handle task result and update statistics
fn handle_task_result(
    result: Result<Result<Outcome>, tokio::task::JoinError>,
    stats: &mut ReplayStats,
    continue_on_error: bool,
) -> Result<()> {
    match result {
        Ok(Ok(Outcome::Done)) => {
            stats.completed_operations += 1;
        }
        // Gave up because the replay ended early: counted as not attempted by the caller
        Ok(Ok(Outcome::NotStarted)) => {}
        Ok(Err(e)) => {
            stats.failed_operations += 1;
            if continue_on_error {
                warn!("Operation failed (continuing): {}", e);
            } else {
                return Err(e).context("Operation failed");
            }
        }
        // Aborted after drain_timeout, while running
        Err(e) if e.is_cancelled() => {
            stats.abandoned_operations += 1;
        }
        Err(e) => {
            stats.failed_operations += 1;
            if continue_on_error {
                warn!("Task panicked (continuing): {}", e);
            } else {
                return Err(anyhow::Error::new(e).context("An operation task crashed"));
            }
        }
    }
    Ok(())
}

/// Execute a single operation using cached store (v0.8.9: efficient store reuse)
async fn execute_operation(
    entry: &OpLogEntry,
    uri: &str,
    data: Option<Bytes>,
    cache: &StoreCache,
) -> Result<()> {
    match entry.op {
        OpType::GET => {
            get_object_cached_simple(uri, cache).await?;
        }
        OpType::PUT => {
            let data = data.context("a write without data")?;
            put_object_cached_simple(uri, data, cache).await?; // Bytes passed directly
        }
        OpType::DELETE => {
            delete_object_cached_simple(uri, cache).await?;
        }
        OpType::LIST => {
            list_objects_cached_simple(uri, cache).await?;
        }
        OpType::STAT => {
            stat_object_cached_simple(uri, cache).await?;
        }
    }
    Ok(())
}

/// Simple 1:1 URI translation from original endpoint to target
fn translate_uri(file: &str, endpoint: &str, target: &str) -> Result<String> {
    // Remove endpoint prefix from file path
    let relative = file.strip_prefix(endpoint).unwrap_or(file);
    let clean = relative.trim_start_matches('/');

    // Construct new URI with target
    let target_clean = target.trim_end_matches('/');
    Ok(format!("{}/{}", target_clean, clean))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_translate_uri() {
        let file = "/bucket/data/file.bin";
        let endpoint = "/bucket/";
        let target = "s3://newbucket";

        let result = translate_uri(file, endpoint, target).unwrap();
        assert_eq!(result, "s3://newbucket/data/file.bin");
    }

    #[test]
    fn test_translate_uri_with_scheme() {
        let file = "file:///tmp/test/data.bin";
        let endpoint = "file://";
        let target = "s3://bucket/prefix";

        let result = translate_uri(file, endpoint, target).unwrap();
        assert_eq!(result, "s3://bucket/prefix/tmp/test/data.bin");
    }

    // ==========================================================================
    // Backpressure Tests (v0.8.9+)
    // ==========================================================================

    #[test]
    fn test_replay_mode_display() {
        assert_eq!(format!("{}", ReplayMode::Normal), "normal");
        assert_eq!(format!("{}", ReplayMode::BestEffort), "best-effort");
    }

    #[test]
    fn test_replay_mode_equality() {
        assert_eq!(ReplayMode::Normal, ReplayMode::Normal);
        assert_eq!(ReplayMode::BestEffort, ReplayMode::BestEffort);
        assert_ne!(ReplayMode::Normal, ReplayMode::BestEffort);
    }

    #[test]
    fn test_flapping_tracker_no_flapping() {
        let mut tracker = FlappingTracker::new(3);

        // First transition should be OK
        assert!(!tracker.record_transition());
        assert_eq!(tracker.transition_count(), 1);

        // Second transition should be OK
        assert!(!tracker.record_transition());
        assert_eq!(tracker.transition_count(), 2);

        // Third transition should be OK
        assert!(!tracker.record_transition());
        assert_eq!(tracker.transition_count(), 3);
    }

    #[test]
    fn test_flapping_tracker_flap_limit() {
        let mut tracker = FlappingTracker::new(3);

        // 3 transitions should be OK
        assert!(!tracker.record_transition());
        assert!(!tracker.record_transition());
        assert!(!tracker.record_transition());

        // 4th transition should trigger flap limit
        assert!(tracker.record_transition());
        assert_eq!(tracker.transition_count(), 4);
    }

    #[test]
    fn test_backpressure_controller_initial_state() {
        let controller = BackpressureController::default_controller();
        assert_eq!(controller.mode(), ReplayMode::Normal);
        assert!(!controller.is_flap_limited());
        assert_eq!(controller.total_transitions(), 0);
    }

    #[test]
    fn test_backpressure_controller_switch_to_best_effort() {
        let mut controller = BackpressureController::new(
            Duration::from_secs(5),  // lag threshold
            Duration::from_secs(1),  // recovery threshold
            3,                       // max flaps
            Duration::from_secs(10), // drain timeout
        );

        // Low lag - should stay in Normal mode
        controller.update(Duration::from_secs(2));
        assert_eq!(controller.mode(), ReplayMode::Normal);
        assert_eq!(controller.total_transitions(), 0);

        // High lag - should switch to BestEffort
        controller.update(Duration::from_secs(6));
        assert_eq!(controller.mode(), ReplayMode::BestEffort);
        assert_eq!(controller.total_transitions(), 1);
    }

    #[test]
    fn test_backpressure_controller_recovery() {
        let mut controller = BackpressureController::new(
            Duration::from_secs(5),
            Duration::from_secs(1),
            10, // High flap limit so we don't trigger it
            Duration::from_secs(10),
        );

        // Switch to BestEffort
        controller.update(Duration::from_secs(6));
        assert_eq!(controller.mode(), ReplayMode::BestEffort);

        // Still above recovery threshold - stay in BestEffort
        controller.update(Duration::from_secs(2));
        assert_eq!(controller.mode(), ReplayMode::BestEffort);

        // Below recovery threshold - switch back to Normal
        controller.update(Duration::from_millis(500));
        assert_eq!(controller.mode(), ReplayMode::Normal);
        assert_eq!(controller.total_transitions(), 2);
    }

    /// After more switches than `max_flaps_per_minute` in a minute the controller stays in
    /// best-effort mode, however low the lag gets afterwards.
    #[test]
    fn test_backpressure_controller_stays_in_best_effort_after_the_flap_limit() {
        let mut controller = BackpressureController::new(
            Duration::from_secs(5),
            Duration::from_secs(1),
            2, // Only allow 2 transitions per minute
            Duration::from_secs(10),
        );

        // First cycle: Normal -> BestEffort
        controller.update(Duration::from_secs(6));
        assert_eq!(controller.mode(), ReplayMode::BestEffort);

        // Second transition: BestEffort -> Normal
        controller.update(Duration::from_millis(500));
        assert_eq!(controller.mode(), ReplayMode::Normal);
        assert!(!controller.is_flap_limited());

        // The third switch is one too many: best-effort for good
        controller.update(Duration::from_secs(6));
        assert!(controller.is_flap_limited());
        assert_eq!(controller.mode(), ReplayMode::BestEffort);
        assert_eq!(controller.total_transitions(), 3);

        // No lag brings it back
        controller.update(Duration::ZERO);
        controller.update(Duration::ZERO);
        assert_eq!(controller.mode(), ReplayMode::BestEffort);
        assert_eq!(controller.total_transitions(), 3);
    }

    /// The switch that exceeds the limit may be the one back to normal mode: it is not made.
    #[test]
    fn test_backpressure_controller_the_switch_back_over_the_limit_is_not_made() {
        let mut controller = BackpressureController::new(
            Duration::from_secs(5),
            Duration::from_secs(1),
            1,
            Duration::from_secs(10),
        );
        controller.update(Duration::from_secs(6)); // transition 1: best-effort
        controller.update(Duration::ZERO); // transition 2 would exceed the limit
        assert!(controller.is_flap_limited());
        assert_eq!(controller.mode(), ReplayMode::BestEffort);
        assert_eq!(controller.total_transitions(), 1);
    }

    #[test]
    fn test_backpressure_controller_from_config() {
        let config = crate::config::ReplayConfig {
            lag_threshold: Duration::from_secs(10),
            recovery_threshold: Duration::from_secs(2),
            max_flaps_per_minute: 5,
            drain_timeout: Duration::from_secs(30),
            max_concurrent: 500,
            max_pending: 5000,
        };

        let controller = BackpressureController::from_config(&config);
        assert_eq!(controller.drain_timeout(), Duration::from_secs(30));
        assert_eq!(controller.mode(), ReplayMode::Normal);
    }

    #[test]
    fn test_replay_stats_default() {
        let stats = ReplayStats::default();
        assert_eq!(stats.total_operations, 0);
        assert_eq!(stats.completed_operations, 0);
        assert_eq!(stats.failed_operations, 0);
        assert_eq!(stats.skipped_operations, 0);
        assert_eq!(stats.mode_transitions, 0);
        assert!(!stats.best_effort_pinned);
        assert!(!stats.stopped_early);
        assert_eq!(stats.not_attempted, 0);
        assert_eq!(stats.peak_lag, Duration::ZERO);
        assert_eq!(stats.best_effort_time, Duration::ZERO);
    }

    /// A scratch directory under the build's target directory.
    fn scratch_dir() -> tempfile::TempDir {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("target/test-tmp");
        std::fs::create_dir_all(&root).unwrap();
        tempfile::Builder::new().tempdir_in(root).unwrap()
    }

    /// Operations that wait for a far time must not hold up one that is due soon: with one
    /// blocking-pool thread per waiting operation, 600 waiters take every one of the 512
    /// threads of the pool and the operation due after 300 ms never starts.
    #[test]
    fn many_waiting_operations_do_not_delay_one_that_is_due() {
        let dir = scratch_dir();
        let data_dir = dir.path().join("data");
        std::fs::create_dir_all(&data_dir).unwrap();
        let base = chrono::DateTime::parse_from_rfc3339("2030-01-01T00:00:00Z").unwrap();
        let row = |idx: usize, offset_ms: i64, name: &str| {
            let start = base + chrono::Duration::milliseconds(offset_ms);
            format!(
                "{idx}\t0\tPUT\tc\t1\t16\tfile://\t{}/{name}\t\t{}\t\t\t1000",
                data_dir.display(),
                start.to_rfc3339_opts(chrono::SecondsFormat::Nanos, true)
            )
        };
        let mut text = String::from(
            "idx\tthread\top\tclient_id\tn_objects\tbytes\tendpoint\tfile\terror\tstart\tfirst_byte\tend\tduration_ns\n",
        );
        text.push_str(&row(0, 0, "first.bin"));
        text.push('\n');
        for i in 0..600 {
            text.push_str(&row(i + 1, 3_600_000, &format!("far-{i}.bin")));
            text.push('\n');
        }
        // Out of order on purpose: it is read after the waiting ones, and is due 300 ms in.
        text.push_str(&row(601, 300, "soon.bin"));
        text.push('\n');
        let log = dir.path().join("trace.tsv");
        std::fs::write(&log, text).unwrap();

        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(4)
            .enable_all()
            .build()
            .unwrap();
        let config = ReplayRunConfig {
            op_log_path: log,
            ..ReplayRunConfig::default()
        };
        let replay = rt.spawn(replay_workload_streaming(config));
        let soon = data_dir.join("soon.bin");
        let deadline = Instant::now() + Duration::from_secs(10);
        while !soon.exists() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        let created = soon.exists();
        replay.abort();
        // Waiters are still pending (an hour out); do not wait for them.
        rt.shutdown_background();
        assert!(
            created,
            "the operation due after 300 ms did not run within 10 s"
        );
        assert!(!data_dir.join("far-0.bin").exists());
    }

    /// Rows of a made-up trace: (offset in microseconds, op, object name, bytes).
    fn write_trace(
        path: &std::path::Path,
        data_dir: &std::path::Path,
        rows: &[(i64, &str, String, u64)],
    ) {
        let base = chrono::DateTime::parse_from_rfc3339("2030-01-01T00:00:00Z").unwrap();
        let mut text = String::from(
            "idx\tthread\top\tclient_id\tn_objects\tbytes\tendpoint\tfile\terror\tstart\tfirst_byte\tend\tduration_ns\n",
        );
        for (idx, (offset_us, op, name, bytes)) in rows.iter().enumerate() {
            let start = base + chrono::Duration::microseconds(*offset_us);
            text.push_str(&format!(
                "{idx}\t0\t{op}\tc\t1\t{bytes}\tfile://\t{}/{name}\t\t{}\t\t\t1000\n",
                data_dir.display(),
                start.to_rfc3339_opts(chrono::SecondsFormat::Nanos, true)
            ));
        }
        std::fs::write(path, text).unwrap();
    }

    /// Run a replay on its own runtime.
    fn run_replay(log: std::path::PathBuf, options: ReplayOptions) -> Result<ReplayStats> {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(4)
            .enable_all()
            .build()
            .unwrap();
        let config = ReplayRunConfig {
            op_log_path: log,
            ..ReplayRunConfig::default()
        };
        rt.block_on(replay_workload_streaming_with(config, options))
    }

    /// Each object is written, read 1 us later and deleted 2 us later. In recorded timing the
    /// three overlap; with the object order the read waits for the write and the delete waits
    /// for both, so a strict replay (the first failed operation is an error) succeeds.
    #[test]
    fn object_order_makes_a_read_wait_for_the_write_and_a_delete_for_both() {
        let dir = scratch_dir();
        let data_dir = dir.path().join("data");
        std::fs::create_dir_all(&data_dir).unwrap();
        let mut rows = Vec::new();
        for i in 0..60i64 {
            let name = format!("obj-{i}");
            rows.push((i * 1000, "PUT", name.clone(), 4096));
            rows.push((i * 1000 + 1, "GET", name.clone(), 4096));
            rows.push((i * 1000 + 2, "DELETE", name, 0));
        }
        let log = dir.path().join("trace.tsv");
        write_trace(&log, &data_dir, &rows);
        let stats = run_replay(
            log,
            ReplayOptions {
                object_order: true,
                ..ReplayOptions::default()
            },
        )
        .expect("a strict replay with the object order must not fail");
        assert_eq!(stats.completed_operations, 180);
        assert_eq!(stats.failed_operations, 0);
        // all deleted at the end
        assert_eq!(std::fs::read_dir(&data_dir).unwrap().count(), 0);
    }

    /// A failed write does not hold up the operations behind it (it counts as finished).
    #[test]
    fn object_order_treats_a_failed_operation_as_finished() {
        let dir = scratch_dir();
        let data_dir = dir.path().join("data");
        std::fs::create_dir_all(&data_dir).unwrap();
        // Deleting an object that does not exist fails; the write after it must still run.
        let rows = vec![
            (0, "DELETE", "never-written".to_string(), 0),
            (10, "PUT", "never-written".to_string(), 128),
        ];
        let log = dir.path().join("trace.tsv");
        write_trace(&log, &data_dir, &rows);
        let stats = run_replay_continue(
            log,
            ReplayOptions {
                object_order: true,
                ..ReplayOptions::default()
            },
        );
        assert_eq!(stats.failed_operations + stats.completed_operations, 2);
        assert!(data_dir.join("never-written").exists());
    }

    fn run_replay_continue(log: std::path::PathBuf, options: ReplayOptions) -> ReplayStats {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(4)
            .enable_all()
            .build()
            .unwrap();
        let config = ReplayRunConfig {
            op_log_path: log,
            continue_on_error: true,
            ..ReplayRunConfig::default()
        };
        rt.block_on(replay_workload_streaming_with(config, options))
            .unwrap()
    }

    // ==========================================================================
    // Order of dependent operations, against a store with delays (no files)
    // ==========================================================================

    /// An operation with this `bytes` makes the fake store panic (a crashed task).
    const CRASH: u64 = 999_999;

    /// One operation the fake store saw.
    #[derive(Debug, Clone)]
    struct Seen {
        op: OpType,
        uri: String,
        started: Instant,
        ended: Instant,
    }

    /// A store in memory. A write takes as many milliseconds as its `bytes` column says, a
    /// read or delete `read_delay`. An object exists from the moment its write ENDS; reading
    /// or deleting an object that does not exist fails ("not found").
    struct FakeStore {
        objects: std::sync::Mutex<std::collections::HashSet<String>>,
        seen: std::sync::Mutex<Vec<Seen>>,
        read_delay: Duration,
        /// Writes use this one after the other (a store that is limited by its bandwidth)
        write_lock: Option<tokio::sync::Mutex<()>>,
        /// How long the data of one write takes to generate
        data_delay: Duration,
    }

    impl FakeStore {
        fn new(read_delay_ms: u64) -> Arc<Self> {
            Arc::new(Self {
                objects: Default::default(),
                seen: Default::default(),
                read_delay: Duration::from_millis(read_delay_ms),
                write_lock: None,
                data_delay: Duration::ZERO,
            })
        }

        /// A store that takes its writes one after the other.
        fn serial(read_delay_ms: u64) -> Arc<Self> {
            Arc::new(Self {
                objects: Default::default(),
                seen: Default::default(),
                read_delay: Duration::from_millis(read_delay_ms),
                write_lock: Some(tokio::sync::Mutex::new(())),
                data_delay: Duration::ZERO,
            })
        }

        fn seen(&self) -> Vec<Seen> {
            self.seen.lock().unwrap().clone()
        }

        /// The operations of kind `op` on the object whose URI ends with `name`, by start.
        fn all(&self, op: OpType, name: &str) -> Vec<Seen> {
            let mut found: Vec<Seen> = self
                .seen()
                .into_iter()
                .filter(|s| s.op == op && s.uri.ends_with(name))
                .collect();
            found.sort_by_key(|s| s.started);
            found
        }

        fn one(&self, op: OpType, name: &str) -> Seen {
            let found = self.all(op, name);
            assert_eq!(found.len(), 1, "{op:?} {name}: {found:?}");
            found[0].clone()
        }
    }

    impl OperationExecutor for FakeStore {
        fn data_for(&self, _: &OpLogEntry) -> Option<Bytes> {
            std::thread::sleep(self.data_delay);
            Some(Bytes::new())
        }

        fn execute<'a>(
            &'a self,
            entry: &'a OpLogEntry,
            uri: &'a str,
            _data: Option<Bytes>,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<()>> + Send + 'a>> {
            Box::pin(async move {
                let started = Instant::now();
                if entry.bytes == CRASH {
                    panic!("the store crashed");
                }
                let result = match entry.op {
                    OpType::PUT => {
                        let _turn = match &self.write_lock {
                            Some(lock) => Some(lock.lock().await),
                            None => None,
                        };
                        tokio::time::sleep(Duration::from_millis(entry.bytes)).await;
                        self.objects.lock().unwrap().insert(uri.to_string());
                        Ok(())
                    }
                    OpType::GET | OpType::STAT => {
                        tokio::time::sleep(self.read_delay).await;
                        if self.objects.lock().unwrap().contains(uri) {
                            Ok(())
                        } else {
                            Err(anyhow::anyhow!("not found: {uri}"))
                        }
                    }
                    OpType::DELETE => {
                        tokio::time::sleep(self.read_delay).await;
                        if self.objects.lock().unwrap().remove(uri) {
                            Ok(())
                        } else {
                            Err(anyhow::anyhow!("not found: {uri}"))
                        }
                    }
                    OpType::LIST => Ok(()),
                };
                self.seen.lock().unwrap().push(Seen {
                    op: entry.op,
                    uri: uri.to_string(),
                    started,
                    ended: Instant::now(),
                });
                result
            })
        }
    }

    /// A row of a made-up log.
    struct Row {
        /// start, ms after the first row
        at_ms: f64,
        op: &'static str,
        /// `endpoint` and `file` columns
        endpoint: &'static str,
        file: String,
        /// `bytes` column: for a write, its real time in the fake store, in ms
        bytes: u64,
        /// recorded duration in ms (none: the column is empty)
        dur_ms: Option<f64>,
    }

    fn row(at_ms: f64, op: &'static str, name: &str, bytes: u64, dur_ms: Option<f64>) -> Row {
        Row {
            at_ms,
            op,
            endpoint: "mem://",
            file: format!("/{name}"),
            bytes,
            dur_ms,
        }
    }

    fn write_log(path: &std::path::Path, rows: &[Row]) {
        let base = chrono::DateTime::parse_from_rfc3339("2030-01-01T00:00:00Z").unwrap();
        let mut text = String::from(
            "idx\tthread\top\tclient_id\tn_objects\tbytes\tendpoint\tfile\terror\tstart\tfirst_byte\tend\tduration_ns\n",
        );
        for (idx, r) in rows.iter().enumerate() {
            let start = base + chrono::Duration::microseconds((r.at_ms * 1000.0) as i64);
            let dur = r
                .dur_ms
                .map(|d| ((d * 1_000_000.0) as u64).to_string())
                .unwrap_or_default();
            text.push_str(&format!(
                "{idx}\t1\t{}\t\t1\t{}\t{}\t{}\t\t{}\t\t\t{dur}\n",
                r.op,
                r.bytes,
                r.endpoint,
                r.file,
                start.to_rfc3339_opts(chrono::SecondsFormat::Nanos, true)
            ));
        }
        std::fs::write(path, text).unwrap();
    }

    /// Run the replay against `store`; the test fails if it takes more than 30 s (a hang).
    async fn replay_on(
        store: &Arc<FakeStore>,
        rows: &[Row],
        object_order: bool,
        config: impl FnOnce(&mut ReplayRunConfig),
    ) -> Result<ReplayStats> {
        let options = ReplayOptions {
            object_order,
            ..ReplayOptions::default()
        };
        replay_with(store, rows, options, config).await
    }

    async fn replay_with(
        store: &Arc<FakeStore>,
        rows: &[Row],
        options: ReplayOptions,
        config: impl FnOnce(&mut ReplayRunConfig),
    ) -> Result<ReplayStats> {
        let dir = scratch_dir();
        let log = dir.path().join("trace.tsv");
        write_log(&log, rows);
        let mut cfg = ReplayRunConfig {
            op_log_path: log,
            target_uri: Some("mem://t".to_string()),
            ..ReplayRunConfig::default()
        };
        config(&mut cfg);
        let executor: Arc<dyn OperationExecutor> = store.clone();
        tokio::time::timeout(
            Duration::from_secs(30),
            replay_engine(cfg, options, executor),
        )
        .await
        .expect("the replay hung")
    }

    /// The log of the issue in small: each object is written (10 ms in the recording) and
    /// read 10 ms after the write ended, but the store takes 120 ms for a write. The replay
    /// falls behind at once.
    fn write_then_read_rows(objects: usize) -> Vec<Row> {
        let mut rows = Vec::new();
        for i in 0..objects {
            let t = 5.0 * i as f64;
            rows.push(row(t, "PUT", &format!("obj{i}"), 120, Some(10.0)));
            rows.push(row(t + 20.0, "GET", &format!("obj{i}"), 0, Some(10.0)));
        }
        rows
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_read_never_runs_before_the_write_it_follows_in_normal_mode() {
        let store = FakeStore::new(5);
        let stats = replay_on(&store, &write_then_read_rows(12), true, |c| {
            c.max_concurrent = Some(4)
        })
        .await
        .expect("a strict replay must not fail");
        assert_eq!(stats.completed_operations, 24);
        assert_eq!(stats.failed_operations, 0);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn without_the_object_order_the_same_log_fails_reads() {
        // The control: the object order is what prevents the failures above.
        let store = FakeStore::new(5);
        let stats = replay_on(&store, &write_then_read_rows(12), false, |c| {
            c.continue_on_error = true;
        })
        .await
        .unwrap();
        assert!(stats.failed_operations > 0, "{stats:?}");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_read_never_runs_before_the_write_it_follows_in_best_effort_mode() {
        // Thresholds so low that the replay is in best-effort mode almost at once.
        let store = FakeStore::new(5);
        let stats = replay_with(&store, &write_then_read_rows(12), mode_options(), |c| {
            c.max_concurrent = Some(4);
            c.backpressure = Some(crate::config::ReplayConfig {
                lag_threshold: Duration::from_millis(1),
                recovery_threshold: Duration::from_micros(10),
                max_flaps_per_minute: 1_000,
                ..crate::config::ReplayConfig::default()
            });
        })
        .await
        .expect("a strict replay must not fail");
        assert_eq!(stats.failed_operations, 0);
        assert_eq!(stats.completed_operations, 24);
        assert!(
            stats.mode_transitions > 0,
            "the replay never switched to best-effort mode: {stats:?}"
        );
    }

    #[test]
    fn the_object_order_is_on_by_default() {
        assert!(ReplayOptions::default().object_order);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn operations_that_overlapped_in_the_recording_stay_concurrent() {
        // The write ran 0..100 ms in the recording and the read started at 50 ms: they
        // overlapped, so the read need not wait (here it fails, as the object does not
        // exist yet, which is what the recording allows).
        let store = FakeStore::new(5);
        let rows = [
            row(0.0, "PUT", "a", 300, Some(100.0)),
            row(50.0, "GET", "a", 0, Some(10.0)),
        ];
        replay_on(&store, &rows, true, |c| c.continue_on_error = true)
            .await
            .unwrap();
        let write = store.one(OpType::PUT, "/a");
        let read = store.one(OpType::GET, "/a");
        assert!(
            read.started < write.ended,
            "the read waited for a write it overlapped in the recording"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn an_operation_waits_for_an_earlier_write_that_is_not_the_last_one() {
        // Write 1 ran 0..10 ms in the recording (real time 100 ms), write 2 ran 5..105 ms
        // (real time 500 ms) and overlapped it, the read started at 20 ms. The read follows
        // write 1 and overlapped write 2: it waits for write 1 and not for write 2.
        let store = FakeStore::new(5);
        let rows = [
            row(0.0, "PUT", "x", 100, Some(10.0)),
            row(5.0, "PUT", "x", 500, Some(100.0)),
            row(20.0, "GET", "x", 0, Some(5.0)),
        ];
        replay_on(&store, &rows, true, |c| c.continue_on_error = true)
            .await
            .unwrap();
        let puts = store.all(OpType::PUT, "/x");
        let read = store.one(OpType::GET, "/x");
        let (first, second) = (&puts[0], &puts[1]);
        assert!(
            read.started >= first.ended,
            "the read did not wait for write 1"
        );
        assert!(read.started < second.ended, "the read waited for write 2");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn reads_do_not_wait_for_reads_but_a_write_waits_for_the_reads_that_ended() {
        let store = FakeStore::new(200);
        let rows = [
            row(0.0, "PUT", "r", 1, Some(1.0)),
            row(10.0, "GET", "r", 0, Some(5.0)),
            row(30.0, "GET", "r", 0, Some(5.0)),
            // starts after both reads ended in the recording
            row(60.0, "PUT", "r", 1, Some(1.0)),
        ];
        replay_on(&store, &rows, true, |_| {}).await.unwrap();
        let reads = store.all(OpType::GET, "/r");
        assert!(
            reads[1].started < reads[0].ended,
            "a read waited for a read"
        );
        let write2 = &store.all(OpType::PUT, "/r")[1];
        assert!(write2.started >= reads[0].ended && write2.started >= reads[1].ended);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn an_operation_with_no_recorded_duration_counts_as_ended() {
        let store = FakeStore::new(5);
        let rows = [
            row(0.0, "PUT", "n", 150, None),
            row(30.0, "GET", "n", 0, None),
        ];
        let stats = replay_on(&store, &rows, true, |_| {}).await.unwrap();
        assert_eq!(stats.failed_operations, 0);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn the_order_follows_the_destination_name_not_the_recorded_name() {
        // Two recorded names that --target maps to one destination.
        let store = FakeStore::new(5);
        let mut read = row(40.0, "GET", "same", 0, Some(5.0));
        read.endpoint = "other://";
        let rows = [row(0.0, "PUT", "same", 150, Some(10.0)), read];
        let stats = replay_on(&store, &rows, true, |_| {}).await.unwrap();
        assert_eq!(stats.failed_operations, 0);
        assert_eq!(stats.completed_operations, 2);

        // And two operations on the same recorded name that go to different destinations
        // are independent: with a --remap rule that sends the endpoint "mem://" elsewhere
        // nothing is shared, so the read of the other object does not wait.
        let store = FakeStore::new(5);
        let rows = [
            row(0.0, "PUT", "a", 300, Some(10.0)),
            row(40.0, "GET", "b", 0, Some(5.0)),
        ];
        replay_on(&store, &rows, true, |c| c.continue_on_error = true)
            .await
            .unwrap();
        let write = store.one(OpType::PUT, "/a");
        let read = store.one(OpType::GET, "/b");
        assert!(
            read.started < write.ended,
            "an unrelated object was waited for"
        );
    }

    fn slow_data(data_ms: u64) -> Arc<FakeStore> {
        Arc::new(FakeStore {
            objects: Default::default(),
            seen: Default::default(),
            read_delay: Duration::ZERO,
            write_lock: None,
            data_delay: Duration::from_millis(data_ms),
        })
    }

    /// The data of a write takes 200 ms to generate. It is ready when the write is scheduled, so the write starts on time.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn write_data_is_generated_before_the_write_is_scheduled() {
        let store = slow_data(200);
        let rows: Vec<Row> = std::iter::once(row(0.0, "LIST", "l", 0, Some(1.0)))
            .chain((0..4).map(|i| row(500.0 + i as f64, "PUT", &format!("w{i}"), 1, Some(1.0))))
            .collect();
        let stats = replay_on(&store, &rows, true, |_| {}).await.unwrap();
        assert_eq!(stats.completed_operations, 5);
        assert!(
            stats.peak_lag < Duration::from_millis(100),
            "the data was generated when the write was due: {:?}",
            stats.peak_lag
        );
    }

    /// A write that is larger than the memory for data ahead of time generates its data when it is its turn. That is the
    /// client's time: it must show as lag and not as a slow write.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn data_that_is_generated_late_shows_as_lag() {
        let store = slow_data(200);
        // The fake store takes `bytes` as milliseconds, so this write fails to end in time; only its start counts.
        let huge = (crate::constants::REPLAY_DATA_AHEAD_MIB as u64 + 1) << 20;
        let entry = |at_ms: f64| row(at_ms, "PUT", "huge", huge, Some(1.0));
        let rows = [row(0.0, "LIST", "l", 0, Some(1.0)), entry(300.0)];
        let dir = scratch_dir();
        let log = dir.path().join("trace.tsv");
        write_log(&log, &rows);
        let shared = Arc::new(Shared::new(
            BackpressureController::default_controller(),
            4,
            1,
        ));
        let epoch = Instant::now();
        let written = OpLogStreamReader::from_file(&log)
            .unwrap()
            .map(|e| e.unwrap())
            .nth(1)
            .unwrap();
        let executor: Arc<dyn OperationExecutor> = store.clone();
        let task = spawn_operation(
            written,
            Ok("mem://t/huge".to_string()),
            epoch,
            Duration::from_millis(300),
            shared.clone(),
            executor,
            None,
        );
        while shared.lock().started == 0 {
            assert!(
                epoch.elapsed() < Duration::from_secs(20),
                "it never started"
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        task.abort();
        let lag = shared.lock().peak_lag;
        assert!(lag >= Duration::from_millis(190), "{lag:?}");
    }

    /// Six writes to two targets in turn, in the order of the log (#100): the engine that counts is the same for all of them.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn round_robin_uses_every_target_in_the_order_of_the_log() {
        let store = FakeStore::new(1);
        let rows: Vec<Row> = (0..6)
            .map(|i| {
                let mut r = row(10.0 * i as f64, "PUT", &format!("data/o{i}"), 1, Some(1.0));
                r.endpoint = "s3://src";
                r
            })
            .collect();
        let rules = "rules:\n  - match: {bucket: src}\n    map_to_many:\n      targets: [{bucket: a}, {bucket: b}]\n      strategy: round_robin\n";
        let stats = replay_on(&store, &rows, true, |c| {
            c.target_uri = None;
            c.remap_config = Some(serde_yaml::from_str(rules).unwrap());
        })
        .await
        .unwrap();
        assert_eq!(stats.completed_operations, 6);
        let mut seen = store.seen();
        seen.sort_by(|x, y| x.uri.rsplit('/').next().cmp(&y.uri.rsplit('/').next()));
        let buckets: Vec<&str> = seen
            .iter()
            .map(|s| s.uri.split('/').nth(2).unwrap())
            .collect();
        assert_eq!(buckets, ["a", "b", "a", "b", "a", "b"]);
    }

    /// A rule that cannot work is an error before the first operation, not at the first one that meets it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn an_invalid_regex_rule_stops_the_replay_before_it_starts() {
        let store = FakeStore::new(1);
        let rows = [row(0.0, "PUT", "a", 1, Some(1.0))];
        let rules = "rules:\n  - match: {bucket: t}\n    map_to: {bucket: t}\n  - regex: \"(\"\n    replace: x\n";
        let error = replay_on(&store, &rows, true, |c| {
            c.remap_config = Some(serde_yaml::from_str(rules).unwrap());
            c.continue_on_error = true;
        })
        .await
        .unwrap_err();
        assert!(format!("{error:#}").contains("Invalid regex"), "{error:#}");
        assert!(store.seen().is_empty(), "something was replayed");
    }

    /// Writes and reads of the same three objects that overlap and follow each other.
    fn dependent_rows() -> Vec<Row> {
        let mut rows = Vec::new();
        for i in 0..20 {
            let t = i as f64;
            let name = format!("o{}", i % 3);
            rows.push(row(t * 4.0, "PUT", &name, 5, Some(1.0)));
            rows.push(row(t * 4.0 + 2.0, "GET", &name, 0, Some(1.0)));
            rows.push(row(t * 4.0 + 3.0, "PUT", &name, 5, Some(1.0)));
        }
        rows
    }

    /// With room for one operation only, a replay of writes, reads and deletes of the same
    /// objects must still finish: a waiting operation never holds the place the operation it
    /// waits for needs, because it takes a place only when everything it waits for is done.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn one_place_is_enough_for_dependent_operations() {
        let store = FakeStore::new(2);
        let stats = replay_on(&store, &dependent_rows(), true, |c| {
            c.max_concurrent = Some(1)
        })
        .await
        .unwrap();
        assert_eq!(stats.completed_operations, 60);
        // one at a time
        let mut seen = store.seen();
        seen.sort_by_key(|s| s.started);
        for pair in seen.windows(2) {
            assert!(
                pair[1].started >= pair[0].ended,
                "two operations ran at once"
            );
        }
    }

    /// The reader must not wait for a free place while only waiting operations fill the room
    /// of those they wait for. The log order guarantees that an operation was submitted
    /// before any operation that follows it, so even with room for one pending operation
    /// (the reader reads the next row only when nothing else is unfinished) and for two,
    /// with one place, the replay finishes and every read finds its object.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn the_reader_never_waits_for_a_place_taken_by_operations_that_wait() {
        for max_pending in [1, 2, 3, 5] {
            let store = FakeStore::new(2);
            let options = ReplayOptions {
                object_order: true,
                max_pending,
                ..ReplayOptions::default()
            };
            let stats = replay_with(&store, &dependent_rows(), options, |c| {
                c.max_concurrent = Some(1)
            })
            .await
            .unwrap_or_else(|e| panic!("max_pending {max_pending}: {e:#}"));
            assert_eq!(stats.completed_operations, 60, "max_pending {max_pending}");
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_failed_write_does_not_hold_up_the_read_behind_it() {
        // Deleting an object that does not exist fails; the write after it must still run
        // and the read after that must see it.
        let store = FakeStore::new(5);
        let rows = [
            row(0.0, "DELETE", "gone", 0, Some(5.0)),
            row(20.0, "PUT", "gone", 20, Some(5.0)),
            row(60.0, "GET", "gone", 0, Some(5.0)),
        ];
        let stats = replay_on(&store, &rows, true, |c| c.continue_on_error = true)
            .await
            .unwrap();
        assert_eq!(stats.failed_operations, 1);
        assert_eq!(stats.completed_operations, 2);
    }

    // ==========================================================================
    // Lag at the start of an operation, and the replay's total time
    // ==========================================================================

    /// The case of the issue in small: 20 writes, one every 10 ms, each recorded as taking
    /// 10 ms, none near any limit, so every operation starts on time. The store takes its
    /// writes one after the other and 40 ms each, four times too slow. The summary must show
    /// it: the replay takes about four times as long as the log spans.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_storage_that_is_too_slow_shows_in_the_replay_time_although_every_operation_starts_on_time(
    ) {
        let store = FakeStore::serial(5);
        let rows: Vec<Row> = (0..20)
            .map(|i| row(10.0 * i as f64, "PUT", &format!("o{i}"), 40, Some(10.0)))
            .collect();
        let stats = replay_on(&store, &rows, true, |_| {}).await.unwrap();
        assert_eq!(stats.completed_operations, 20);
        // the log spans 10 ms * 19 + 10 ms
        assert_eq!(stats.log_span, Duration::from_millis(200));
        let ratio = stats.time_ratio().unwrap();
        assert!(
            ratio > 3.0,
            "replay time {:?}, ratio {ratio}",
            stats.replay_time
        );
        let summary = stats.summary();
        assert!(summary.contains("Replay time: "), "{summary}");
        assert!(summary.contains("vs original 200.0ms"), "{summary}");
        assert!(summary.contains("%)"), "{summary}");
    }

    #[test]
    fn the_summary_always_has_the_lag_statistics_and_the_replay_time() {
        let stats = ReplayStats {
            total_operations: 200,
            completed_operations: 200,
            operations_started: 200,
            mean_lag: Duration::from_micros(40),
            peak_lag: Duration::from_millis(3),
            replay_time: Duration::from_millis(8900),
            log_span: Duration::from_millis(2000),
            ..ReplayStats::default()
        };
        let summary = stats.summary();
        assert!(summary.contains("Total operations: 200"), "{summary}");
        assert!(
            summary.contains("Replay time: 8.9s vs original 2.0s (445.0%)"),
            "{summary}"
        );
        assert!(summary.contains("Operations started: 200"), "{summary}");
        assert!(summary.contains("Mean lag at start: 40us"), "{summary}");
        assert!(summary.contains("Peak lag: 3.0ms"), "{summary}");
        assert!(summary.contains("Mode transitions: 0"), "{summary}");
        assert!(
            summary.contains("Time in best-effort mode: 0us"),
            "{summary}"
        );
        // a log that spans no time has no ratio
        let flat = ReplayStats::default().summary();
        assert!(flat.contains("the log spans no time"), "{flat}");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn the_time_the_log_spans_runs_to_the_last_recorded_end_divided_by_the_speed() {
        let store = FakeStore::new(1);
        // first start 0, last start 100 ms, last end 100 + 20 = 120 ms; but the earlier row
        // ends last: 0 + 200 ms
        let rows = [
            row(0.0, "PUT", "a", 1, Some(200.0)),
            row(100.0, "PUT", "b", 1, Some(20.0)),
        ];
        let stats = replay_on(&store, &rows, true, |c| c.speed = 2.0)
            .await
            .unwrap();
        assert_eq!(stats.log_span, Duration::from_millis(100));
        let stats = replay_on(&FakeStore::new(1), &rows[1..], true, |_| {})
            .await
            .unwrap();
        assert_eq!(stats.log_span, Duration::from_millis(20));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn the_wait_for_a_free_place_counts_as_lag() {
        // One place; ten writes, one every 5 ms, each taking 30 ms. The last one is
        // scheduled at 45 ms and starts at about 270 ms.
        let store = FakeStore::new(1);
        let rows: Vec<Row> = (0..10)
            .map(|i| row(5.0 * i as f64, "PUT", &format!("o{i}"), 30, Some(5.0)))
            .collect();
        let stats = replay_on(&store, &rows, true, |c| c.max_concurrent = Some(1))
            .await
            .unwrap();
        assert_eq!(stats.operations_started, 10);
        assert!(
            stats.peak_lag >= Duration::from_millis(150),
            "peak lag {:?}",
            stats.peak_lag
        );
        assert!(
            stats.mean_lag > Duration::from_millis(50),
            "{:?}",
            stats.mean_lag
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn the_wait_for_an_earlier_operation_counts_as_lag() {
        // The read follows the write in the recording (starts 30 ms after the write started,
        // 20 ms after it ended) but the store takes 200 ms for the write.
        let store = FakeStore::new(1);
        let rows = [
            row(0.0, "PUT", "w", 200, Some(10.0)),
            row(30.0, "GET", "w", 0, Some(5.0)),
        ];
        let stats = replay_on(&store, &rows, true, |_| {}).await.unwrap();
        assert!(
            stats.peak_lag >= Duration::from_millis(120),
            "peak lag {:?}",
            stats.peak_lag
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn an_operation_that_starts_on_time_has_almost_no_lag() {
        let store = FakeStore::new(1);
        let rows: Vec<Row> = (0..10)
            .map(|i| row(20.0 * i as f64, "PUT", &format!("o{i}"), 2, Some(2.0)))
            .collect();
        let stats = replay_on(&store, &rows, true, |_| {}).await.unwrap();
        assert!(
            stats.peak_lag < Duration::from_millis(15),
            "{:?}",
            stats.peak_lag
        );
        assert_eq!(stats.mode_transitions, 0);
    }

    /// An operation that only waits for its time does not use up one of the `max_concurrent`
    /// places. The log (out of order on purpose) has a first write, then an operation due
    /// after 800 ms, then one due after 50 ms. With one place, the one due at 50 ms must
    /// still run at 50 ms and not wait behind the far one.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn operations_that_wait_for_their_time_do_not_use_up_max_concurrent() {
        let store = FakeStore::new(1);
        let rows = [
            row(0.0, "PUT", "first", 5, Some(5.0)),
            row(800.0, "PUT", "far", 5, Some(5.0)),
            row(50.0, "PUT", "soon", 5, Some(5.0)),
        ];
        let epoch = Instant::now();
        replay_on(&store, &rows, true, |c| c.max_concurrent = Some(1))
            .await
            .unwrap();
        let soon = store.one(OpType::PUT, "/soon");
        assert!(
            soon.started.duration_since(epoch) < Duration::from_millis(400),
            "the operation due at 50 ms started {:?} after the start",
            soon.started.duration_since(epoch)
        );
    }

    /// The reader runs ahead of the clock only as far as `max_pending` allows. The same log
    /// as above with room for one unfinished operation: the one due at 50 ms is not even
    /// read before the far one has run.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn the_reader_runs_ahead_only_as_far_as_max_pending_allows() {
        let store = FakeStore::new(1);
        let rows = [
            row(0.0, "PUT", "first", 5, Some(5.0)),
            row(800.0, "PUT", "far", 5, Some(5.0)),
            row(50.0, "PUT", "soon", 5, Some(5.0)),
        ];
        let dir = scratch_dir();
        let log = dir.path().join("trace.tsv");
        write_log(&log, &rows);
        let cfg = ReplayRunConfig {
            op_log_path: log,
            target_uri: Some("mem://t".to_string()),
            max_concurrent: Some(1),
            ..ReplayRunConfig::default()
        };
        let executor: Arc<dyn OperationExecutor> = store.clone();
        let epoch = Instant::now();
        replay_engine(
            cfg,
            ReplayOptions {
                max_pending: 1,
                ..ReplayOptions::default()
            },
            executor,
        )
        .await
        .unwrap();
        let soon = store.one(OpType::PUT, "/soon");
        assert!(
            soon.started.duration_since(epoch) >= Duration::from_millis(700),
            "the reader ran ahead of max_pending: {:?}",
            soon.started.duration_since(epoch)
        );
    }

    // ==========================================================================
    // Stopping early, and staying in best-effort mode
    // ==========================================================================

    /// Capture what the tracing macros write while `f` runs on this thread.
    fn captured_log(f: impl FnOnce()) -> String {
        #[derive(Clone, Default)]
        struct Sink(Arc<std::sync::Mutex<Vec<u8>>>);
        impl std::io::Write for Sink {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(buf);
                Ok(buf.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for Sink {
            type Writer = Sink;
            fn make_writer(&'a self) -> Sink {
                self.clone()
            }
        }
        let sink = Sink::default();
        let subscriber = tracing_subscriber::fmt()
            .with_writer(sink.clone())
            .with_ansi(false)
            .finish();
        tracing::subscriber::with_default(subscriber, f);
        let bytes = sink.0.lock().unwrap().clone();
        String::from_utf8(bytes).unwrap()
    }

    #[test]
    fn the_controller_says_once_that_it_stays_in_best_effort_mode() {
        let log = captured_log(|| {
            let mut controller = BackpressureController::new(
                Duration::from_secs(5),
                Duration::from_secs(1),
                1,
                Duration::from_secs(10),
            );
            controller.update(Duration::from_secs(6));
            for _ in 0..50 {
                controller.update(Duration::ZERO);
                controller.update(Duration::from_secs(9));
            }
            assert!(controller.is_flap_limited());
        });
        assert_eq!(
            log.matches("reported as best-effort for the rest of the log")
                .count(),
            1,
            "{log}"
        );
    }

    /// The `stop` log of the issue in small, run with room for one operation (max_concurrent 1
    /// and `one_pending`) so that
    /// the sequence is the same every time: a slow write, then an operation that starts late
    /// (best-effort mode), then one that is due much later and starts at once (back to normal
    /// mode); two rounds make four switches, which is one more than allowed. Then 30 small
    /// writes and one due after 2.5 s.
    fn flapping_rows() -> Vec<Row> {
        let mut rows = Vec::new();
        for round in 0..2 {
            let t = 1000.0 * round as f64;
            rows.push(row(t, "PUT", &format!("slow{round}"), 80, Some(5.0)));
            rows.push(row(t + 10.0, "PUT", &format!("late{round}"), 1, Some(5.0)));
            rows.push(row(
                t + 500.0,
                "PUT",
                &format!("quiet{round}"),
                1,
                Some(5.0),
            ));
        }
        for i in 0..30 {
            rows.push(row(
                2000.0 + 5.0 * i as f64,
                "PUT",
                &format!("rest{i}"),
                1,
                Some(1.0),
            ));
        }
        rows.push(row(2500.0, "PUT", "last", 1, Some(1.0)));
        rows
    }

    fn flapping_config(c: &mut ReplayRunConfig) {
        c.max_concurrent = Some(1);
        c.backpressure = Some(crate::config::ReplayConfig {
            lag_threshold: Duration::from_millis(30),
            recovery_threshold: Duration::from_millis(10),
            max_flaps_per_minute: 3,
            ..crate::config::ReplayConfig::default()
        });
    }

    /// Options for the mode tests: the lag of each operation decides the mode on its own.
    fn mode_options() -> ReplayOptions {
        ReplayOptions {
            lag_window: 1,
            ..ReplayOptions::default()
        }
    }

    fn one_pending() -> ReplayOptions {
        ReplayOptions {
            object_order: true,
            max_pending: 1,
            lag_window: 1,
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn after_too_many_mode_switches_the_replay_stays_in_best_effort_mode_and_finishes_the_log(
    ) {
        let store = FakeStore::new(1);
        let rows = flapping_rows();
        let stats = replay_with(&store, &rows, one_pending(), flapping_config)
            .await
            .expect("the replay must not stop at the flap limit");
        assert_eq!(stats.total_operations, rows.len() as u64);
        assert_eq!(stats.completed_operations, rows.len() as u64);
        assert_eq!(stats.not_attempted, 0);
        assert!(stats.best_effort_pinned, "{stats:?}");
        assert!(!stats.stopped_early);
        assert_eq!(stats.mode_transitions, 3, "{stats:?}");
        assert!(stats.summary().contains("Stayed in best-effort mode"));
        // pinned in best-effort mode, timing is still kept: the last operation, due after
        // 2.5 s, did not start earlier
        assert!(
            stats.replay_time >= Duration::from_millis(2400),
            "the replay ended before the log's last operation was due: {:?}",
            stats.replay_time
        );
    }

    /// The control: with the limit not reached, normal mode comes back and the last
    /// operation waits for its time (shortened here to 1.5 s after the rest).
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn below_the_flap_limit_normal_mode_comes_back_and_timing_is_kept() {
        let store = FakeStore::new(1);
        let mut rows = flapping_rows();
        rows.pop();
        rows.push(row(3500.0, "PUT", "last2", 1, Some(1.0)));
        let stats = replay_with(&store, &rows, one_pending(), |c| {
            c.max_concurrent = Some(1);
            c.backpressure = Some(crate::config::ReplayConfig {
                lag_threshold: Duration::from_millis(30),
                recovery_threshold: Duration::from_millis(10),
                max_flaps_per_minute: 100,
                ..crate::config::ReplayConfig::default()
            })
        })
        .await
        .unwrap();
        assert!(!stats.best_effort_pinned);
        assert_eq!(stats.mode_transitions, 4);
        assert!(
            stats.replay_time >= Duration::from_millis(3000),
            "{:?}",
            stats.replay_time
        );
    }

    fn downcast_stopped(e: &anyhow::Error) -> &ReplayStopped {
        e.downcast_ref::<ReplayStopped>()
            .unwrap_or_else(|| panic!("not a ReplayStopped: {e:#}"))
    }

    /// An operation fails (the read of an object nobody wrote) without --continue-on-error:
    /// the replay ends early with an error that says how many operations were not attempted,
    /// and the ones due later do not run.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_failed_operation_ends_the_replay_with_the_count_of_operations_not_attempted() {
        let store = FakeStore::new(1);
        let mut rows = vec![
            row(0.0, "PUT", "a", 1, Some(1.0)),
            row(10.0, "PUT", "b", 1, Some(1.0)),
            row(20.0, "PUT", "c", 1, Some(1.0)),
            row(30.0, "GET", "missing", 0, Some(1.0)),
        ];
        for i in 0..5 {
            rows.push(row(
                3000.0 + i as f64,
                "PUT",
                &format!("later{i}"),
                1,
                Some(1.0),
            ));
        }
        // room for two pending operations only: most of the log is not even read when the
        // operation fails, and is counted afterwards
        let options = ReplayOptions {
            object_order: true,
            max_pending: 2,
            ..ReplayOptions::default()
        };
        let err = replay_with(&store, &rows, options, |_| {})
            .await
            .expect_err("a strict replay must stop at the failed operation");
        let stopped = downcast_stopped(&err);
        let stats = &stopped.stats;
        assert!(stats.stopped_early);
        assert_eq!(stats.total_operations, 9, "the whole log is counted");
        assert_eq!(stats.completed_operations, 3);
        assert_eq!(stats.failed_operations, 1);
        assert_eq!(stats.not_attempted, 5);
        let shown = err.to_string();
        assert!(shown.contains("5 of 9 operations"), "{shown}");
        assert!(shown.contains("not attempted"), "{shown}");
        assert!(shown.contains("not found"), "the reason is shown: {shown}");
        assert!(store.all(OpType::PUT, "/later0").is_empty());
        assert!(stats.summary().contains("Not attempted: 5"));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn an_unreadable_row_ends_the_replay_and_the_rest_of_the_log_is_counted() {
        let store = FakeStore::new(1);
        let rows = [
            row(0.0, "PUT", "a", 1, Some(1.0)),
            row(10.0, "PUT", "b", 1, Some(1.0)),
            // not an operation the replay supports
            row(20.0, "DELETE_PREFIX", "dir", 0, Some(1.0)),
            row(3000.0, "PUT", "c", 1, Some(1.0)),
            row(3010.0, "PUT", "d", 1, Some(1.0)),
            row(3020.0, "PUT", "e", 1, Some(1.0)),
        ];
        let err = replay_on(&store, &rows, true, |_| {})
            .await
            .expect_err("a strict replay must stop at an unsupported row");
        let stopped = downcast_stopped(&err);
        let stats = &stopped.stats;
        assert_eq!(stats.total_operations, 5, "five rows are operations");
        assert_eq!(stats.skipped_operations, 1);
        assert!(stats.not_attempted >= 3, "{stats:?}");
        assert_eq!(
            stats.not_attempted + stats.completed_operations + stats.failed_operations,
            5
        );
        assert!(err.to_string().contains("DELETE_PREFIX"));
        assert!(store.all(OpType::PUT, "/c").is_empty());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn an_unreadable_first_row_also_reports_the_operations_not_attempted() {
        let store = FakeStore::new(1);
        let rows = [
            row(0.0, "DELETE_PREFIX", "dir", 0, Some(1.0)),
            row(10.0, "PUT", "a", 1, Some(1.0)),
            row(20.0, "PUT", "b", 1, Some(1.0)),
        ];
        let err = replay_on(&store, &rows, true, |_| {}).await.unwrap_err();
        let stats = &downcast_stopped(&err).stats;
        assert_eq!(stats.not_attempted, 2);
        assert_eq!(stats.total_operations, 2);
        assert!(store.seen().is_empty());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_crashed_task_ends_the_replay_unless_it_continues_on_error() {
        let store = FakeStore::new(1);
        let rows = [
            row(0.0, "PUT", "a", 1, Some(1.0)),
            row(10.0, "PUT", "crash", CRASH, Some(1.0)),
            row(3000.0, "PUT", "b", 1, Some(1.0)),
        ];
        let err = replay_on(&store, &rows, true, |_| {}).await.unwrap_err();
        let stats = &downcast_stopped(&err).stats;
        assert_eq!(stats.failed_operations, 1);
        assert_eq!(stats.not_attempted, 1);
        assert!(err.to_string().contains("crashed"), "{err:#}");

        let store = FakeStore::new(1);
        let stats = replay_on(&store, &rows, true, |c| c.continue_on_error = true)
            .await
            .unwrap();
        assert_eq!(stats.failed_operations, 1);
        assert_eq!(stats.completed_operations, 2);
    }

    /// `drain_timeout` is how long an early end waits for operations that are running. A write
    /// that takes 400 ms is running when another operation fails: with a drain_timeout of 5 s
    /// it finishes, with one of 20 ms it is abandoned.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn drain_timeout_is_how_long_running_operations_get_when_the_replay_ends_early() {
        let rows = [
            row(0.0, "PUT", "slow", 400, Some(1.0)),
            row(20.0, "GET", "missing", 0, Some(1.0)),
            row(3000.0, "PUT", "later", 1, Some(1.0)),
        ];
        let with_drain = |drain: Duration| {
            move |c: &mut ReplayRunConfig| {
                c.backpressure = Some(crate::config::ReplayConfig {
                    drain_timeout: drain,
                    ..crate::config::ReplayConfig::default()
                })
            }
        };

        let store = FakeStore::new(1);
        let err = replay_on(&store, &rows, true, with_drain(Duration::from_secs(5)))
            .await
            .unwrap_err();
        let stats = &downcast_stopped(&err).stats;
        assert_eq!(stats.abandoned_operations, 0);
        assert_eq!(stats.completed_operations, 1, "the running write finished");
        assert_eq!(stats.not_attempted, 1);
        assert_eq!(store.all(OpType::PUT, "/slow").len(), 1);

        let store = FakeStore::new(1);
        let err = replay_on(&store, &rows, true, with_drain(Duration::from_millis(20)))
            .await
            .unwrap_err();
        let stats = &downcast_stopped(&err).stats;
        assert_eq!(stats.abandoned_operations, 1, "{stats:?}");
        assert_eq!(stats.completed_operations, 0);
        assert!(err.to_string().contains("abandoned"), "{err:#}");
        assert!(
            store.all(OpType::PUT, "/slow").is_empty(),
            "it never finished"
        );
    }

    /// With --continue-on-error the replay runs to the end and reports failures in the stats
    /// (the command then exits non-zero).
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn with_continue_on_error_the_replay_runs_to_the_end() {
        let store = FakeStore::new(1);
        let rows = [
            row(0.0, "GET", "missing", 0, Some(1.0)),
            row(10.0, "PUT", "a", 1, Some(1.0)),
        ];
        let stats = replay_on(&store, &rows, true, |c| c.continue_on_error = true)
            .await
            .unwrap();
        assert_eq!(stats.failed_operations, 1);
        assert_eq!(stats.completed_operations, 1);
        assert!(!stats.stopped_early);
    }

    // ==========================================================================
    // No operation starts before its scheduled time, in any mode
    // ==========================================================================

    /// A slow phase (three writes of 100 ms with one place, so two start late), a quiet gap,
    /// then more operations. Whatever the mode, no operation may start before its scheduled
    /// time, everything runs, and the replay does not end before the log's span.
    fn slow_phase_gap_rows() -> Vec<(&'static str, f64)> {
        vec![
            ("s0", 0.0),
            ("s1", 5.0),
            ("s2", 10.0),
            ("q0", 700.0),
            ("q1", 750.0),
            ("q2", 800.0),
            ("q3", 1200.0),
        ]
    }

    async fn assert_no_operation_starts_early(
        configure: impl FnOnce(&mut ReplayRunConfig),
        expect_mode_change: bool,
    ) {
        let rows = slow_phase_gap_rows();
        let log: Vec<Row> = rows
            .iter()
            .map(|(name, at)| {
                let bytes = if name.starts_with('s') { 100 } else { 1 };
                row(*at, "PUT", name, bytes, Some(5.0))
            })
            .collect();
        let store = FakeStore::new(1);
        let t0 = Instant::now();
        let stats = replay_with(&store, &log, mode_options(), |c| {
            c.max_concurrent = Some(1);
            configure(c);
        })
        .await
        .unwrap();
        assert_eq!(stats.completed_operations, rows.len() as u64);
        for (name, at) in &rows {
            let seen = store.one(OpType::PUT, &format!("/{name}"));
            let due = t0 + Duration::from_micros((at * 1000.0) as u64);
            assert!(
                seen.started >= due,
                "{name} started {:?} before its scheduled time",
                due.saturating_duration_since(seen.started)
            );
        }
        assert!(
            stats.replay_time + Duration::from_millis(5) >= stats.log_span,
            "the replay ({:?}) ended before the log's span ({:?})",
            stats.replay_time,
            stats.log_span
        );
        if expect_mode_change {
            assert!(
                stats.mode_transitions >= 1,
                "the mode never changed: {stats:?}"
            );
        }
    }

    fn quick_thresholds(max_flaps: u32) -> impl FnOnce(&mut ReplayRunConfig) {
        move |c| {
            c.backpressure = Some(crate::config::ReplayConfig {
                lag_threshold: Duration::from_millis(30),
                recovery_threshold: Duration::from_millis(10),
                max_flaps_per_minute: max_flaps,
                ..crate::config::ReplayConfig::default()
            })
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn in_normal_mode_no_operation_starts_before_its_scheduled_time() {
        assert_no_operation_starts_early(|_| {}, false).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn in_best_effort_mode_no_operation_starts_before_its_scheduled_time() {
        assert_no_operation_starts_early(quick_thresholds(100), true).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn in_permanent_best_effort_mode_no_operation_starts_before_its_scheduled_time() {
        assert_no_operation_starts_early(quick_thresholds(0), true).await;
    }

    /// Punctual operations with a few late ones among them, in parallel: three reads that
    /// wait for a slow write while 60 other operations start on time. The mode follows the
    /// smallest lag of the last few operations, so these outliers do not switch it; with a
    /// window of one operation (the lag of each operation alone) the mode flaps.
    fn outlier_rows() -> Vec<Row> {
        let mut rows = Vec::new();
        for i in 0..60 {
            rows.push(row(10.0 * i as f64, "PUT", &format!("p{i}"), 1, Some(5.0)));
        }
        for k in [5, 25, 45] {
            let t = 10.0 * k as f64 + 2.0;
            rows.push(row(t, "PUT", &format!("slow{k}"), 200, Some(5.0)));
            rows.push(row(t + 20.0, "GET", &format!("slow{k}"), 0, Some(5.0)));
        }
        rows.sort_by(|a, b| a.at_ms.partial_cmp(&b.at_ms).unwrap());
        rows
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn one_slow_object_among_punctual_operations_does_not_flap_the_mode() {
        let store = FakeStore::new(1);
        let stats = replay_on(&store, &outlier_rows(), true, quick_thresholds(100))
            .await
            .unwrap();
        assert_eq!(stats.completed_operations, 66);
        assert!(
            stats.peak_lag >= Duration::from_millis(100),
            "the reads did not wait: {:?}",
            stats.peak_lag
        );
        assert_eq!(stats.mode_transitions, 0, "{stats:?}");
        assert!(!stats.best_effort_pinned);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn judging_each_operation_alone_would_flap_the_mode_on_the_same_log() {
        // The control for the test above: a window of one operation.
        let store = FakeStore::new(1);
        let stats = replay_with(
            &store,
            &outlier_rows(),
            mode_options(),
            quick_thresholds(100),
        )
        .await
        .unwrap();
        assert!(stats.mode_transitions >= 2, "{stats:?}");
    }

    /// When the replay really is behind, every recent operation is late and the mode changes.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_replay_that_is_behind_switches_the_mode_with_the_default_window() {
        let store = FakeStore::new(1);
        let rows: Vec<Row> = (0..40)
            .map(|i| row(2.0 * i as f64, "PUT", &format!("o{i}"), 20, Some(1.0)))
            .collect();
        let stats = replay_on(&store, &rows, true, |c| {
            c.max_concurrent = Some(1);
            quick_thresholds(100)(c);
        })
        .await
        .unwrap();
        assert!(stats.mode_transitions >= 1, "{stats:?}");
    }

    #[test]
    fn test_replay_run_config_default() {
        let config = ReplayRunConfig::default();
        assert_eq!(config.speed, 1.0);
        assert!(!config.continue_on_error);
        assert_eq!(config.max_concurrent, Some(1000));
        assert!(config.remap_config.is_none());
        assert!(config.backpressure.is_none());
    }
}
