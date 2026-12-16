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

use crate::object_order::ObjectOrderTracker;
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
/// 4. Each task waits for its time on one shared precise timer (`crate::precise_timer`), not
///    on a thread of its own; with `ReplayOptions::object_order` it then also waits for the
///    earlier operations on its object (`crate::object_order`)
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
#[derive(Debug, Clone, Copy, Default)]
pub struct ReplayOptions {
    /// Keep the order of operations on one object: a read waits for the last earlier write
    /// or delete of the same object to finish, and a write or delete waits for all earlier
    /// operations on it (reads may overlap; a failed operation counts as finished). Off by
    /// default: without it every operation runs at its recorded time whatever else is
    /// running on the same object.
    pub object_order: bool,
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
    tracker: ObjectOrderTracker<String, tokio::sync::watch::Receiver<bool>>,
    registered: usize,
}

/// How many registrations pass between two prunings of finished objects.
const ORDER_PRUNE_INTERVAL: usize = 100_000;

impl OrderState {
    fn new() -> Self {
        Self {
            tracker: ObjectOrderTracker::new(),
            registered: 0,
        }
    }

    /// Register `entry` (entries are registered in recorded order) and return its gate.
    fn gate(&mut self, entry: &OpLogEntry) -> OrderGate {
        let (tx, rx) = tokio::sync::watch::channel(false);
        let is_write = matches!(entry.op, OpType::PUT | OpType::DELETE);
        let key = format!("{}{}", entry.endpoint, entry.file);
        let waits = self.tracker.register(key, is_write, rx, |h| !*h.borrow());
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

/// [`replay_workload_streaming`] with options; see [`ReplayOptions`].
pub async fn replay_workload_streaming_with(
    config: ReplayRunConfig,
    options: ReplayOptions,
) -> Result<ReplayStats> {
    info!("Starting streaming replay with config: {:?}", config);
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

    // v0.8.9: Create shared store cache to avoid per-operation store creation
    let store_cache: StoreCache = Arc::new(std::sync::Mutex::new(HashMap::new()));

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
    let gate = order.as_mut().map(|o| o.gate(&first_entry));
    let task = spawn_operation(
        first_entry,
        replay_epoch,
        Duration::ZERO, // First operation has no delay
        backpressure.mode(),
        config.clone(),
        store_cache.clone(),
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
        let gate = order.as_mut().map(|o| o.gate(&entry));
        let task = spawn_operation(
            entry,
            replay_epoch,
            delay,
            backpressure.mode(),
            config.clone(),
            store_cache.clone(),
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

/// Spawn a single operation at its scheduled time
fn spawn_operation(
    entry: OpLogEntry,
    replay_epoch: Instant,
    delay: Duration,
    mode: ReplayMode,
    config: ReplayRunConfig,
    store_cache: StoreCache,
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

        // Apply URI transformation (priority: remap > simple retargeting)
        let uri = if let Some(ref remap_config) = config.remap_config {
            // Advanced remapping with rules
            let engine = RemapEngine::new(remap_config.clone());
            let original_uri = format!("{}{}", entry.endpoint, entry.file);
            engine
                .remap(&original_uri)
                .context("Failed to apply remap rules")?
        } else if let Some(ref target) = config.target_uri {
            // Simple 1→1 retargeting (legacy behavior)
            translate_uri(&entry.file, &entry.endpoint, target)?
        } else {
            // No transformation
            format!("{}{}", entry.endpoint, entry.file)
        };

        debug!("Executing {:?} on {}", entry.op, uri);

        // Execute operation with cached store (v0.8.9: efficient store reuse)
        execute_operation(&entry, &uri, &store_cache).await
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
