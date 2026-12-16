//! Op-log replay functionality for sai3-bench v0.5.0
//!
//! Implements timing-faithful workload replay using s3dlio-oplog streaming reader.
//! This version uses constant memory (~1.5 MB) regardless of op-log size.
//!
//! ## Backpressure System (v0.8.9+)
//!
//! When the target storage cannot sustain the recorded I/O rate, replay switches
//! to "best-effort" mode where timing constraints are abandoned. If mode oscillation
//! (flapping) is detected, replay exits gracefully to prevent endless cycling.

use anyhow::{Context, Result};
use futures::stream::FuturesUnordered;
use futures::StreamExt;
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
    /// Normal mode: operations issued at recorded timing (scaled by speed)
    Normal,
    /// Best-effort mode: timing abandoned, operations issued as fast as possible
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
    /// Maximum transitions per minute before triggering graceful exit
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
    /// Drain timeout when exiting due to flapping
    drain_timeout: Duration,
    /// Total mode transitions during this replay
    total_transitions: u64,
    /// Whether flap limit was exceeded (triggers graceful exit)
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

    /// Update mode based on current lag, returns true if should continue replay
    pub fn update(&mut self, current_lag: Duration) -> bool {
        let old_mode = self.mode;

        match self.mode {
            ReplayMode::Normal => {
                if current_lag > self.lag_threshold {
                    self.mode = ReplayMode::BestEffort;
                    self.total_transitions += 1;

                    info!(
                        "Backpressure: switching to best-effort mode (lag={:?} > threshold={:?})",
                        current_lag, self.lag_threshold
                    );

                    if self.flap_tracker.record_transition() {
                        warn!(
                            "Backpressure: flap limit exceeded ({} transitions/minute), initiating graceful exit",
                            self.flap_tracker.transition_count()
                        );
                        self.flap_limit_exceeded = true;
                        return false; // Stop replay
                    }
                }
            }
            ReplayMode::BestEffort => {
                if current_lag < self.recovery_threshold {
                    self.mode = ReplayMode::Normal;
                    self.total_transitions += 1;

                    info!(
                        "Backpressure: recovering to normal mode (lag={:?} < threshold={:?})",
                        current_lag, self.recovery_threshold
                    );

                    if self.flap_tracker.record_transition() {
                        warn!(
                            "Backpressure: flap limit exceeded ({} transitions/minute), initiating graceful exit",
                            self.flap_tracker.transition_count()
                        );
                        self.flap_limit_exceeded = true;
                        return false; // Stop replay
                    }
                }
            }
        }

        // Log mode changes
        if old_mode != self.mode {
            debug!(
                "Backpressure mode changed: {} -> {} (total transitions: {})",
                old_mode, self.mode, self.total_transitions
            );
        }

        true // Continue replay
    }

    /// Get current replay mode
    pub fn mode(&self) -> ReplayMode {
        self.mode
    }

    /// Check if flap limit was exceeded
    pub fn is_flap_limited(&self) -> bool {
        self.flap_limit_exceeded
    }

    /// Get drain timeout for graceful exit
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
    /// Maximum concurrent operations (to prevent unbounded task growth)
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
            max_concurrent: Some(1000), // Reasonable default to prevent memory issues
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
    /// Whether replay exited due to flap limit
    pub flap_exit: bool,
    /// Peak lag observed during replay
    pub peak_lag: Duration,
    /// Time spent in best-effort mode
    pub best_effort_time: Duration,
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

/// Abort every outstanding replay task and wait for each to finish, so that a strict
/// failure return leaves no scheduled PUT/DELETE running behind it (dropping a
/// `JoinHandle` only detaches its task).
async fn abort_and_drain(tasks: &mut FuturesUnordered<tokio::task::JoinHandle<Result<()>>>) {
    for task in tasks.iter_mut() {
        task.abort();
    }
    while let Some(result) = tasks.next().await {
        // A cancelled task is expected here; any other outcome is already being reported
        // through the error the caller returns.
        if let Err(e) = result {
            if !e.is_cancelled() {
                warn!("Replay task ended abnormally while aborting: {}", e);
            }
        }
    }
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
/// 3. Tasks spawned as we stream, with max_concurrent limit to prevent unbounded growth
///
/// # Backpressure (v0.8.9+)
///
/// When replay falls behind the recorded timing:
/// 1. If lag > lag_threshold (default 5s), switch to best-effort mode
/// 2. If lag < recovery_threshold (default 1s), recover to normal mode
/// 3. If mode flaps > max_flaps_per_minute (default 3), exit gracefully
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
}

impl Default for ReplayOptions {
    fn default() -> Self {
        Self {
            object_order: crate::constants::DEFAULT_REPLAY_OBJECT_ORDER,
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
        if self.registered % ORDER_PRUNE_INTERVAL == 0 {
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
    fn execute<'a>(
        &'a self,
        entry: &'a OpLogEntry,
        uri: &'a str,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<()>> + Send + 'a>>;
}

/// The real stores, through the shared store cache.
struct StoreExecutor {
    cache: StoreCache,
}

impl OperationExecutor for StoreExecutor {
    fn execute<'a>(
        &'a self,
        entry: &'a OpLogEntry,
        uri: &'a str,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<()>> + Send + 'a>> {
        Box::pin(execute_operation(entry, uri, &self.cache))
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
    replay_engine(
        config,
        options,
        Arc::new(StoreExecutor { cache: store_cache }),
    )
    .await
}

/// The replay itself, against any [`OperationExecutor`].
async fn replay_engine(
    config: ReplayRunConfig,
    options: ReplayOptions,
    executor: Arc<dyn OperationExecutor>,
) -> Result<ReplayStats> {
    info!("Starting streaming replay with config: {:?}", config);
    let remap_engine = config.remap_config.clone().map(RemapEngine::new);
    let mut order = options.object_order.then(OrderState::new);

    // Create streaming reader (constant memory)
    let stream = OpLogStreamReader::from_file(&config.op_log_path)
        .context("Failed to open streaming op-log reader")?;

    let mut stats = ReplayStats::default();
    let mut tasks = FuturesUnordered::new();
    let max_concurrent = config.max_concurrent.unwrap_or(1000);

    // v0.8.9: Create backpressure controller
    let mut backpressure = match &config.backpressure {
        Some(bp_config) => BackpressureController::from_config(bp_config),
        None => BackpressureController::default_controller(),
    };

    // Track time spent in best-effort mode
    let mut best_effort_start: Option<Instant> = None;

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
                    return Err(row_error(e));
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
    let task = spawn_operation(
        first_entry,
        uri,
        replay_epoch,
        Duration::ZERO, // First operation has no delay
        backpressure.mode(),
        executor.clone(),
        gate,
    );
    tasks.push(task);

    // Track previous timestamp for order validation
    let mut prev_time = first_time;

    // Stream remaining operations
    for entry_result in stream_iter {
        let entry = match entry_result {
            Ok(e) => e,
            Err(e) => {
                warn!("Skipping unreadable or unsupported op-log row: {:#}", e);
                stats.skipped_operations += 1;
                if !config.continue_on_error {
                    abort_and_drain(&mut tasks).await;
                    return Err(row_error(e));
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

        // Calculate absolute delay from first operation
        let elapsed = entry.start.signed_duration_since(first_time);
        let delay = match elapsed.to_std() {
            Ok(d) => Duration::from_secs_f64(d.as_secs_f64() / config.speed),
            Err(_) => {
                warn!("Negative timestamp offset detected, using zero delay");
                Duration::ZERO
            }
        };

        // v0.8.9: Calculate current lag and update backpressure
        let now = Instant::now();
        let scheduled_time = replay_epoch + delay;
        let current_lag = if now > scheduled_time {
            now - scheduled_time
        } else {
            Duration::ZERO
        };

        // Track peak lag
        if current_lag > stats.peak_lag {
            stats.peak_lag = current_lag;
        }

        // Update backpressure mode based on lag
        let prev_mode = backpressure.mode();
        if !backpressure.update(current_lag) {
            // Flap limit exceeded - initiate graceful exit
            warn!(
                "Backpressure: flap limit exceeded after {} ops, draining {} in-flight tasks (timeout: {:?})",
                stats.total_operations,
                tasks.len(),
                backpressure.drain_timeout()
            );

            // Drain with timeout
            let drain_start = Instant::now();
            while !tasks.is_empty() && drain_start.elapsed() < backpressure.drain_timeout() {
                if let Ok(Some(result)) =
                    tokio::time::timeout(Duration::from_millis(100), tasks.next()).await
                {
                    handle_task_result(result, &mut stats, true)?; // Always continue on error during drain
                }
            }

            if !tasks.is_empty() {
                warn!(
                    "Backpressure: drain timeout reached, {} tasks still in-flight (abandoned)",
                    tasks.len()
                );
            }

            stats.flap_exit = true;
            break;
        }

        // Track best-effort mode time
        let current_mode = backpressure.mode();
        if prev_mode != current_mode {
            match current_mode {
                ReplayMode::BestEffort => {
                    best_effort_start = Some(Instant::now());
                }
                ReplayMode::Normal => {
                    if let Some(start) = best_effort_start.take() {
                        stats.best_effort_time += start.elapsed();
                    }
                }
            }
        }

        // Spawn operation with current mode
        let uri = destination_uri(&entry, remap_engine.as_ref(), config.target_uri.as_deref());
        let gate = order
            .as_mut()
            .map(|o| o.gate(&entry, order_key(&entry, &uri)));
        let task = spawn_operation(
            entry,
            uri,
            replay_epoch,
            delay,
            backpressure.mode(),
            executor.clone(),
            gate,
        );
        tasks.push(task);

        // Poll completed tasks to prevent unbounded growth
        while tasks.len() >= max_concurrent {
            if let Some(result) = tasks.next().await {
                if let Err(e) = handle_task_result(result, &mut stats, config.continue_on_error) {
                    abort_and_drain(&mut tasks).await;
                    return Err(e);
                }
            }
        }

        // Log progress periodically
        if stats.total_operations % 1000 == 0 {
            debug!(
                "Progress: {} operations processed, {} tasks active, mode={}, lag={:?}",
                stats.total_operations,
                tasks.len(),
                backpressure.mode(),
                current_lag
            );
        }
    }

    // Finalize best-effort time if still in that mode
    if let Some(start) = best_effort_start {
        stats.best_effort_time += start.elapsed();
    }

    info!(
        "Finished streaming {} operations, waiting for {} remaining tasks",
        stats.total_operations,
        tasks.len()
    );

    // Wait for all remaining tasks to complete
    while let Some(result) = tasks.next().await {
        if let Err(e) = handle_task_result(result, &mut stats, config.continue_on_error) {
            abort_and_drain(&mut tasks).await;
            return Err(e);
        }
    }

    // Record backpressure stats
    stats.mode_transitions = backpressure.total_transitions();

    info!(
        "Replay complete: {} total, {} completed, {} failed, {} skipped",
        stats.total_operations,
        stats.completed_operations,
        stats.failed_operations,
        stats.skipped_operations
    );

    if stats.mode_transitions > 0 || stats.peak_lag > Duration::ZERO {
        info!(
            "Backpressure stats: {} mode transitions, peak_lag={:?}, best_effort_time={:?}, flap_exit={}",
            stats.mode_transitions,
            stats.peak_lag,
            stats.best_effort_time,
            stats.flap_exit
        );
    }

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

/// Spawn a single operation at its scheduled time
fn spawn_operation(
    entry: OpLogEntry,
    uri: Result<String>,
    replay_epoch: Instant,
    delay: Duration,
    mode: ReplayMode,
    executor: Arc<dyn OperationExecutor>,
    gate: Option<OrderGate>,
) -> tokio::task::JoinHandle<Result<()>> {
    tokio::spawn(async move {
        // Only apply timing in Normal mode
        if mode == ReplayMode::Normal {
            // Calculate absolute target time
            let target_time = replay_epoch + delay;
            let now = Instant::now();

            // Wait until the target time on the shared precise timer: one thread serves all
            // waiting operations, so they use no blocking-pool threads and a waiting
            // operation never holds up one that is due.
            if target_time > now {
                PreciseTimer::global().sleep_until(target_time).await;
            }
        }
        // In BestEffort mode, skip timing and execute immediately

        // Order per object (only with ReplayOptions::object_order): wait for the operations
        // this one must follow. A sender that is gone counts as finished, so a failed or
        // aborted operation never holds up the ones behind it. `_done` is dropped (and
        // signals) when this task ends.
        let _done = match gate {
            Some(gate) => {
                for mut wait in gate.waits {
                    let _ = wait.wait_for(|finished| *finished).await;
                }
                Some(gate.done)
            }
            None => None,
        };

        let uri = uri?;
        debug!("Executing {:?} on {}", entry.op, uri);

        // Execute operation with cached store (v0.8.9: efficient store reuse)
        executor.execute(&entry, &uri).await
    })
}

/// Handle task result and update statistics
fn handle_task_result(
    result: Result<Result<()>, tokio::task::JoinError>,
    stats: &mut ReplayStats,
    continue_on_error: bool,
) -> Result<()> {
    match result {
        Ok(Ok(())) => {
            stats.completed_operations += 1;
        }
        Ok(Err(e)) => {
            stats.failed_operations += 1;
            if continue_on_error {
                warn!("Operation failed (continuing): {}", e);
            } else {
                return Err(e).context("Operation failed");
            }
        }
        Err(e) => {
            stats.failed_operations += 1;
            if continue_on_error {
                warn!("Task panicked (continuing): {}", e);
            } else {
                return Err(e.into());
            }
        }
    }
    Ok(())
}

/// Execute a single operation using cached store (v0.8.9: efficient store reuse)
async fn execute_operation(entry: &OpLogEntry, uri: &str, cache: &StoreCache) -> Result<()> {
    match entry.op {
        OpType::GET => {
            get_object_cached_simple(uri, cache).await?;
        }
        OpType::PUT => {
            // Generate data with s3dlio (dedup=1, compress=1 for random)
            // OPTIMIZED v0.8.20+: Use cached generator pool for 50+ GB/s
            // Returns Bytes directly - zero-copy
            let data = crate::data_gen_pool::generate_data_optimized(entry.bytes as usize, 1, 1);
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
        assert!(controller.update(Duration::from_secs(2)));
        assert_eq!(controller.mode(), ReplayMode::Normal);
        assert_eq!(controller.total_transitions(), 0);

        // High lag - should switch to BestEffort
        assert!(controller.update(Duration::from_secs(6)));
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

    #[test]
    fn test_backpressure_controller_flap_exit() {
        let mut controller = BackpressureController::new(
            Duration::from_secs(5),
            Duration::from_secs(1),
            2, // Only allow 2 transitions per minute
            Duration::from_secs(10),
        );

        // First cycle: Normal -> BestEffort
        assert!(controller.update(Duration::from_secs(6)));
        assert_eq!(controller.mode(), ReplayMode::BestEffort);

        // Second transition: BestEffort -> Normal
        assert!(controller.update(Duration::from_millis(500)));
        assert_eq!(controller.mode(), ReplayMode::Normal);

        // Third transition should trigger flap exit
        let should_continue = controller.update(Duration::from_secs(6));
        assert!(!should_continue);
        assert!(controller.is_flap_limited());
    }

    #[test]
    fn test_backpressure_controller_from_config() {
        let config = crate::config::ReplayConfig {
            lag_threshold: Duration::from_secs(10),
            recovery_threshold: Duration::from_secs(2),
            max_flaps_per_minute: 5,
            drain_timeout: Duration::from_secs(30),
            max_concurrent: 500,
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
        assert!(!stats.flap_exit);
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
        let stats = run_replay(log, ReplayOptions { object_order: true })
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
        let stats = run_replay_continue(log, ReplayOptions { object_order: true });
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
    }

    impl FakeStore {
        fn new(read_delay_ms: u64) -> Arc<Self> {
            Arc::new(Self {
                objects: Default::default(),
                seen: Default::default(),
                read_delay: Duration::from_millis(read_delay_ms),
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
        fn execute<'a>(
            &'a self,
            entry: &'a OpLogEntry,
            uri: &'a str,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<()>> + Send + 'a>> {
            Box::pin(async move {
                let started = Instant::now();
                let result = match entry.op {
                    OpType::PUT => {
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
            replay_engine(cfg, ReplayOptions { object_order }, executor),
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
            c.max_concurrent = Some(4);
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
        let stats = replay_on(&store, &write_then_read_rows(12), true, |c| {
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

    /// With room for one operation only, a replay of writes, reads and deletes of the same
    /// objects must still finish: a waiting operation never holds the place the operation it
    /// waits for needs, because the log order guarantees that operation was submitted first.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn one_place_is_enough_for_dependent_operations() {
        let store = FakeStore::new(2);
        let mut rows = Vec::new();
        for i in 0..20 {
            let t = i as f64;
            let name = format!("o{}", i % 3);
            rows.push(row(t * 4.0, "PUT", &name, 5, Some(1.0)));
            rows.push(row(t * 4.0 + 2.0, "GET", &name, 0, Some(1.0)));
            rows.push(row(t * 4.0 + 3.0, "PUT", &name, 5, Some(1.0)));
        }
        let stats = replay_on(&store, &rows, true, |c| c.max_concurrent = Some(1))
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
