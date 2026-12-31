// src/constants.rs
//
// Central location for all constants used throughout sai3-bench
// This makes tuning and maintenance easier by having all magic numbers in one place

use std::time::Duration;

// =============================================================================
// Error Handling Defaults (v0.8.0+)
// =============================================================================

/// Maximum total errors before aborting workload
/// User can override via config: error_handling.max_total_errors
pub const DEFAULT_MAX_ERRORS: u64 = 100;

/// Error rate threshold (errors/sec) to trigger backoff
/// User can override via config: error_handling.error_rate_threshold
pub const DEFAULT_ERROR_RATE_THRESHOLD: f64 = 5.0;

/// Duration to back off when error rate threshold is hit
/// User can override via config: error_handling.backoff_duration
pub const DEFAULT_BACKOFF_DURATION: Duration = Duration::from_secs(5);

/// Window for calculating error rate (seconds)
/// User can override via config: error_handling.error_rate_window
pub const DEFAULT_ERROR_RATE_WINDOW: f64 = 1.0;

/// Maximum retries per operation (only used if retry_on_error=true)
/// User can override via config: error_handling.max_retries
pub const DEFAULT_MAX_RETRIES: u32 = 3;

/// Whether to retry failed operations or skip them
/// User can override via config: error_handling.retry_on_error
pub const DEFAULT_RETRY_ON_ERROR: bool = false;

/// Maximum consecutive errors before aborting (v0.8.13)
/// Prevents runaway failures when backend is completely down
/// User can override via config: error_handling.max_consecutive_errors
pub const DEFAULT_MAX_CONSECUTIVE_ERRORS: u64 = 10;

// =============================================================================
// Retry with Exponential Backoff (v0.8.13)
// =============================================================================

/// Initial delay before first retry (milliseconds)
/// User can override via config: error_handling.initial_retry_delay_ms
pub const DEFAULT_INITIAL_RETRY_DELAY_MS: u64 = 100;

/// Maximum delay between retries (milliseconds)
/// Caps exponential growth to prevent excessive waits
/// User can override via config: error_handling.max_retry_delay_ms
pub const DEFAULT_MAX_RETRY_DELAY_MS: u64 = 5000;

/// Multiplier for exponential backoff (delay * multiplier each retry)
/// 2.0 means delay doubles: 100ms -> 200ms -> 400ms -> 800ms -> ...
/// User can override via config: error_handling.retry_backoff_multiplier
pub const DEFAULT_RETRY_BACKOFF_MULTIPLIER: f64 = 2.0;

/// Jitter factor for retry delays (0.0 = no jitter, 1.0 = full jitter)
/// Adds randomness to prevent thundering herd on retries
/// User can override via config: error_handling.retry_jitter_factor
pub const DEFAULT_RETRY_JITTER_FACTOR: f64 = 0.25;

// =============================================================================
// Prepare Phase Error Handling (v0.8.13)
// =============================================================================

/// Maximum total errors during prepare phase before aborting
/// Similar to workload error handling, but for object creation
pub const DEFAULT_PREPARE_MAX_ERRORS: u64 = 100;

/// How many objects whose write failed are looked up before a prepare is declared failed for want of any object
pub const PREPARE_EXISTING_PROBE_LIMIT: usize = 10;

/// Maximum consecutive errors during prepare before aborting
/// Indicates backend is completely unreachable
pub const DEFAULT_PREPARE_MAX_CONSECUTIVE_ERRORS: u64 = 10;

// =============================================================================
// Listing Phase Error Handling (v0.8.14)
// =============================================================================

/// Maximum total errors during listing phase before aborting
/// LIST operations can fail on transient network issues
pub const DEFAULT_LISTING_MAX_ERRORS: u64 = 50;

/// Maximum consecutive errors during listing before aborting
/// Indicates backend is completely unreachable
pub const DEFAULT_LISTING_MAX_CONSECUTIVE_ERRORS: u64 = 5;

/// Progress update interval for listing (number of files between updates)
/// Balances visibility with performance overhead
pub const LISTING_PROGRESS_INTERVAL: u64 = 1000;

// =============================================================================
// Workload Execution Defaults
// =============================================================================

/// Default workload duration if not specified
pub const DEFAULT_DURATION_SECS: u64 = 60;

/// Default concurrency (number of worker tasks) if not specified
pub const DEFAULT_CONCURRENCY: usize = 16;

/// Time limit of every storage operation (GET, PUT, STAT, DELETE, LIST, an engine replay's reads and writes), unless a
/// job sets `op_timeout_secs`.
///
/// An operation past it fails with an error that names it and its object, handled like any other failure (the job's
/// error handling; an engine replay fails). It prevents a stalled channel or a store that never answers from freezing a
/// stage or a whole run (B-005). Generous, so that a slow but working store is never cut off.
pub const DEFAULT_OP_TIMEOUT_SECS: u64 = 300;

/// Margin above the operation time limit for the time workers may take to finish after the workload deadline fires (the
/// "drain" phase): any operation under way has ended or failed by then. Workers that still have not finished are
/// aborted and their partial stats are discarded.
pub const WORKER_DRAIN_MARGIN_SECS: u64 = 30;

/// Optimal chunk size for direct:// reads (4 MiB)
/// Based on testing: 4M chunks achieve 1.73 GiB/s vs 0.01 GiB/s for whole-file
pub const DIRECT_IO_CHUNK_SIZE: usize = 4 * 1024 * 1024; // 4 MiB

/// Threshold for using chunked reads vs whole-file reads
/// Files larger than this will use chunked reads for direct://
pub const CHUNKED_READ_THRESHOLD: u64 = 8 * 1024 * 1024; // 8 MiB

// =============================================================================
// RangeEngine Defaults (s3dlio configuration)
// =============================================================================

/// Default chunk size for RangeEngine (64 MiB)
/// User can override via config: range_engine.chunk_size
pub const DEFAULT_CHUNK_SIZE: u64 = 64 * 1024 * 1024;

/// Default maximum concurrent chunks (16)
/// User can override via config: range_engine.max_concurrent
pub const DEFAULT_MAX_CONCURRENT: usize = 16;

/// Default minimum split size (16 MiB)
/// User can override via config: range_engine.min_split_size
pub const DEFAULT_MIN_SPLIT_SIZE: u64 = 16 * 1024 * 1024;

/// Default range request timeout (30 seconds)
/// User can override via config: range_engine.range_timeout
pub const DEFAULT_RANGE_TIMEOUT_SECS: u64 = 30;

// =============================================================================
// Metrics and Histogram Configuration
// =============================================================================

/// Number of size buckets for latency histograms
/// Each operation type (GET/PUT/META) uses these buckets
pub const NUM_BUCKETS: usize = 9;

/// Human-readable labels for size buckets
/// Must match NUM_BUCKETS length
pub const BUCKET_LABELS: [&str; NUM_BUCKETS] = [
    "zero",         // 0 bytes (metadata ops)
    "1B-8KiB",      // Bucket 0
    "8KiB-64KiB",   // Bucket 1
    "64KiB-512KiB", // Bucket 2
    "512KiB-4MiB",  // Bucket 3
    "4MiB-32MiB",   // Bucket 4
    "32MiB-256MiB", // Bucket 5
    "256MiB-2GiB",  // Bucket 6
    ">2GiB",        // Bucket 7
];

/// Size bucket boundaries (in bytes)
/// Used by bucket_index() to map object sizes to histogram buckets
pub const BUCKET_BOUNDARIES: [u64; NUM_BUCKETS] = [
    0,                      // zero bucket (metadata ops)
    8 * 1024,               // 8 KiB
    64 * 1024,              // 64 KiB
    512 * 1024,             // 512 KiB
    4 * 1024 * 1024,        // 4 MiB
    32 * 1024 * 1024,       // 32 MiB
    256 * 1024 * 1024,      // 256 MiB
    2 * 1024 * 1024 * 1024, // 2 GiB
    u64::MAX,               // >2 GiB
];

// =============================================================================
// Progress Bar Configuration
// =============================================================================

/// Progress bar update interval (milliseconds)
pub const PROGRESS_UPDATE_INTERVAL_MS: u64 = 100;

/// Progress bar stats display update interval (seconds)
/// Live stats (ops/sec, MiB/sec, latency) update at this frequency
pub const PROGRESS_STATS_UPDATE_INTERVAL_SECS: f64 = 0.5;

/// Dry-run sample size for path/size generation (v0.8.62+)
/// Used to validate large configs before running
pub const DRY_RUN_SAMPLE_SIZE: usize = 100_000;

// =============================================================================
// Performance Log Defaults (v0.8.15+)
// =============================================================================

/// Default perf-log sampling interval (1 second)
/// User can override via config: perf_log.interval
pub const DEFAULT_PERF_LOG_INTERVAL_SECS: u64 = 1;

/// Controller perf-log update interval (milliseconds)
/// v0.8.19: Always 1000ms for precise timing - uses dedicated timer with MissedTickBehavior::Burst
/// This ensures perf_log.tsv entries are written at EXACTLY 1-second intervals
pub const CONTROLLER_PERF_LOG_INTERVAL_MS: u64 = 1000;

/// Controller display update interval (milliseconds)
/// v0.8.19: Display updates (console, progress bar) use cached aggregate from perf_log timer
/// This can be faster than perf_log updates without affecting precision
pub const CONTROLLER_DISPLAY_UPDATE_INTERVAL_MS: u64 = 500;

/// Perf-log flush interval (10 seconds)
/// Ensures data is written to disk periodically to minimize data loss on crash
pub const PERF_LOG_FLUSH_INTERVAL_SECS: u64 = 10;

/// TSV header for perf-log files (28 columns)
/// See docs/PERF_LOG_FORMAT.md for complete column specification
///
/// Columns by group:
/// - Identity (1): agent_id
/// - Timing (3): timestamp_epoch_ms, elapsed_s, stage
/// - GET metrics (7): ops, bytes, iops, mbps, p50_us, p90_us, p99_us
/// - PUT metrics (7): ops, bytes, iops, mbps, p50_us, p90_us, p99_us
/// - META metrics (5): ops, iops, p50_us, p90_us, p99_us
/// - CPU metrics (3): cpu_user_pct, cpu_system_pct, cpu_iowait_pct
/// - Status (2): errors, is_warmup
pub const PERF_LOG_HEADER: &str = "agent_id\ttimestamp_epoch_ms\telapsed_s\tstage\tget_ops\tget_bytes\tget_iops\tget_mbps\tget_mean_us\tget_p50_us\tget_p90_us\tget_p99_us\tput_ops\tput_bytes\tput_iops\tput_mbps\tput_mean_us\tput_p50_us\tput_p90_us\tput_p99_us\tmeta_ops\tmeta_iops\tmeta_mean_us\tmeta_p50_us\tmeta_p90_us\tmeta_p99_us\tcpu_user_pct\tcpu_system_pct\tcpu_iowait_pct\terrors";

// =============================================================================
// Distributed Testing Defaults
// =============================================================================

/// Default gRPC port for agents.
/// NOTE: Changed from 7761 to 7167 in v0.8.88 to avoid potential conflicts
/// with other benchmark tools that also use port 7761.
pub const DEFAULT_AGENT_PORT: u16 = 7167;

/// Default coordinated start delay (seconds)
/// User can override via config: distributed.start_delay
pub const DEFAULT_START_DELAY_SECS: u64 = 5;

/// Default coordinated start delay (max seconds agents will wait)
pub const DEFAULT_MAX_START_DELAY_SECS: u64 = 60;

/// Default SSH timeout (seconds)
/// User can override via config: distributed.ssh_timeout
pub const DEFAULT_SSH_TIMEOUT_SECS: u64 = 10;

/// Default partition overlap (0.3 = 30%)
/// User can override via config: distributed.partition_overlap
pub const DEFAULT_PARTITION_OVERLAP: f64 = 0.3;

/// Agent startup timeout (seconds)
/// Controller waits this long for all agents to become ready
pub const DEFAULT_AGENT_STARTUP_TIMEOUT_SECS: u64 = 60;

/// Agent heartbeat interval (seconds)
/// Agents send live stats at this frequency during workload execution
pub const DEFAULT_AGENT_HEARTBEAT_SECS: u64 = 1;

// =============================================================================
// Bidirectional Streaming Timeouts (v0.8.4+)
// =============================================================================

// NOTE: IDLE state has NO timeout - agents wait indefinitely for controllers.
// This allows agents to run as long-lived services that accept connections on demand.

/// Agent READY state timeout (seconds)
/// Agent must receive coordinated START command within this time after becoming READY
/// If exceeded, agent returns to IDLE state and is ready for new connections
pub const AGENT_READY_TIMEOUT_SECS: u64 = 60;

/// How often a stopping job looks whether its last operations and tasks have ended
pub const JOB_STOP_POLL_INTERVAL: std::time::Duration = std::time::Duration::from_millis(2);

/// How often a job that has not stopped yet says what it is waiting for
pub const JOB_STOP_REPORT_INTERVAL: std::time::Duration = std::time::Duration::from_secs(10);

/// A controller ended by a signal exits with this plus the signal's number, as a shell gives a program ended by it:
/// 130 for SIGINT (Ctrl-C), 143 for SIGTERM, 129 for SIGHUP, in every phase (B-006)
pub const SIGNAL_EXIT_BASE: i32 = 128;

/// The exit status of a run whose results are complete, but whose post-processing after them failed (a summary, a
/// cleanup step that panicked or returned an error); the ending says what failed (B-006)
pub const CONTROLLER_POST_FAILED_EXIT: i32 = 5;

/// After a first signal in the post-processing, how long the results still being written may take before the run ends
/// as interrupted (once they are written, the rest of the post-processing is skipped at once)
pub const POST_RESULTS_GRACE: std::time::Duration = std::time::Duration::from_secs(30);

/// The exit status of a controller whose run panicked, as Rust gives a program that panics (B-006)
pub const CONTROLLER_CRASHED_EXIT: i32 = 101;

/// The metadata of a results folder
pub const METADATA_FILE: &str = "metadata.json";

/// The folder of the agents' own results in a results folder
pub const AGENTS_DIR: &str = "agents";

/// The file of a run's ending in its results folder (B-006)
pub const ENDING_FILE: &str = "run_ending.json";

/// The status file of a results folder; its first line is `STATUS_LINE_PREFIX` and the outcome
pub const STATUS_FILE: &str = "STATUS.txt";
pub const STATUS_LINE_PREFIX: &str = "TEST STATUS: ";
pub const STATUS_SUCCESS: &str = "SUCCESS";
pub const STATUS_FAILURE: &str = "FAILURE";
/// The outcome of a run whose results are complete but not valid (followed by why)
pub const STATUS_COMPLETE_NOT_VALID: &str = "COMPLETE, NOT VALID";

/// The heading of the section of `STATUS_FILE` that says how the run ended
pub const ENDING_SECTION: &str = "=== How the run ended ===";

/// The line added to every results TSV of a run that did not complete
pub const INCOMPLETE_TSV_MARK: &str = "# INCOMPLETE";

/// How long writing the report of a run's ending may take; past it the controller says so and exits as the ending says
pub const ENDING_WRITE_LIMIT: std::time::Duration = std::time::Duration::from_secs(10);

/// How long making the data of one prefill write may take: generous, it is no storage operation, and only guards
/// against a generator that never delivers
pub const DATA_GENERATION_LIMIT: std::time::Duration = std::time::Duration::from_secs(3600);

/// How long the cleanup of agents deployed over SSH may take when a run ends
pub const DEPLOY_CLEANUP_LIMIT: std::time::Duration = std::time::Duration::from_secs(60);

/// For tests of the whole program only (feature `test-hooks`): the controller does something chosen, at a chosen point,
/// and leaves a file `HOOK.reached` in its working folder when it gets there.
pub const CONTROLLER_HOOK_ENV: &str = "SAI3_TEST_ONLY_CONTROLLER_HOOK";
/// Pause in the post-processing, after the results are written
pub const HOOK_PAUSE_IN_POST: &str = "pause_in_post";
/// A cleanup after a stop that takes very long
pub const HOOK_SLOW_CLEANUP: &str = "slow_cleanup";
/// A panic in the run's main future, once the run has begun
pub const HOOK_PANIC_IN_RUN: &str = "panic_in_run";
/// A panic in a task of the run, once the run has begun
pub const HOOK_PANIC_IN_TASK: &str = "panic_in_task";
/// A panic in the post-processing, once the results are written
pub const HOOK_PANIC_IN_POST: &str = "panic_in_post";
/// A panic in a task, once the results are written
pub const HOOK_PANIC_IN_POST_TASK: &str = "panic_in_post_task";
/// How long the slow cleanup of the test hooks may take before it is given up
pub const HOOK_CLEANUP_LIMIT: std::time::Duration = std::time::Duration::from_secs(3);
/// How long the pause and the slow cleanup of the test hooks last
pub const HOOK_PAUSE: std::time::Duration = std::time::Duration::from_secs(60);
pub const HOOK_SLOW_CLEANUP_TIME: std::time::Duration = std::time::Duration::from_secs(120);

/// A controller fails an agent with storage operations under way and none ended for longer than the operation time
/// limit plus this margin (seconds; B-005)
pub const LIVENESS_MARGIN_SECS: u64 = 10;

/// A stopped job's operations and tasks get this long to end; then those left are cut off, and work that cannot be
/// cut off (a blocking thread) is given up: the agent says so and takes the next job (B-005).
pub const JOB_STOP_GRACE: std::time::Duration = std::time::Duration::from_secs(10);

/// For tests of the whole program only (feature `test-hooks`): `OP:TEXT,...` makes every storage operation OP (get, put,
/// stat, delete, list, get_into, read, ...) on an object whose name contains TEXT never answer, so that it meets its time
/// limit; `OP:TEXT@SECS` makes it answer SECS seconds late instead.
pub const NEVER_ANSWERS_ENV: &str = "SAI3_TEST_ONLY_NEVER_ANSWERS";

/// The result of a finished job is reported without waiting longer than this for operations it has given up (timeouts)
pub const JOB_RESULT_GRACE: std::time::Duration = std::time::Duration::from_secs(1);

/// Sizes of objects are asked for in pieces of this many times the number of requests at once; a stop waits for one piece
pub const PRE_STAT_ROUNDS: usize = 10;

/// A new job waits this long for the last operations of a validation before it is turned away
pub const VALIDATION_END_WAIT: std::time::Duration = std::time::Duration::from_secs(2);

/// Entries of a listing that are fetched ahead of their reader
pub const LISTING_READ_AHEAD: usize = 1000;

/// A custom command that was told to stop is killed after this time
pub const CUSTOM_COMMAND_KILL_DELAY: std::time::Duration = std::time::Duration::from_secs(5);

/// Controller connection timeout (seconds)
/// Controller waits this long for gRPC connection to agent
pub const CONTROLLER_CONNECTION_TIMEOUT_SECS: u64 = 5;

/// Controller connection retry count
/// Number of times to retry failed connections with exponential backoff
pub const CONTROLLER_CONNECTION_RETRIES: u32 = 3;

/// Controller prepare phase timeout (seconds)
/// Controller waits this long for all agents to send READY
pub const CONTROLLER_PREPARE_TIMEOUT_SECS: u64 = 30;

/// Controller coordinated start timeout (seconds)
/// Controller waits this long for all agents to send first RUNNING after START(timestamp)
pub const CONTROLLER_START_TIMEOUT_SECS: u64 = 10;

/// Controller PING timeout (seconds)
/// Controller waits this long for ACKNOWLEDGE after sending PING
pub const CONTROLLER_PING_TIMEOUT_SECS: u64 = 5;

/// Controller PING retry count
/// Number of times to retry PING before marking agent as failed
pub const CONTROLLER_PING_RETRIES: u32 = 3;

/// Controller no-stats timeout (seconds)
/// If no stats received for this long, controller sends PING
pub const CONTROLLER_NO_STATS_PING_THRESHOLD_SECS: u64 = 10;

/// Controller agent hang timeout (seconds)
/// If no stats received for this long (after PING retries), mark agent as failed
pub const CONTROLLER_AGENT_HANG_TIMEOUT_SECS: u64 = 60;

/// Controller: longest an accepted, running agent may stay silent (seconds).
/// A running agent reports about every second, also while it waits at a barrier. Silence this
/// long means the agent is gone or stuck, and the run is stopped with an error naming the agent.
/// The limit is on SILENCE, not on the length of a stage: a stage of any length is fine while
/// the agent keeps reporting. Generous because a very large prepare can block an agent's
/// reports for minutes (seen: 379 s).
pub const CONTROLLER_AGENT_SILENCE_TIMEOUT_SECS: u64 = 600;

/// Controller startup wait for all agents to answer READY or ERROR: base (seconds).
/// The wait is `max(base + per_agent * agents, agent_ready_timeout + margin)`, so the
/// per-agent `distributed.agent_ready_timeout` (which names the slow agent) is what ends it.
pub const CONTROLLER_STARTUP_BASE_SECS: u64 = 30;

/// Controller startup wait: extra seconds for each agent (see `CONTROLLER_STARTUP_BASE_SECS`).
pub const CONTROLLER_STARTUP_PER_AGENT_SECS: u64 = 5;

/// Controller startup wait: seconds added to `agent_ready_timeout` (see `CONTROLLER_STARTUP_BASE_SECS`).
pub const CONTROLLER_STARTUP_MARGIN_SECS: u64 = 10;

/// Agent: HTTP/2 keepalive PING interval on the controller's connection (seconds).
/// Lets a running agent notice a controller that vanished without closing the connection
/// (network partition, powered off) instead of waiting for it for ever. Pings are only sent
/// while a job's stream is open; an idle agent is not pinged.
pub const AGENT_GRPC_KEEPALIVE_INTERVAL_SECS: u64 = 30;

/// Agent: how long to wait for the answer to such a PING before the connection is dropped (seconds).
pub const AGENT_GRPC_KEEPALIVE_TIMEOUT_SECS: u64 = 10;

/// Timeout monitor check interval (seconds)
/// How often to check for timeouts in agent control reader
pub const TIMEOUT_MONITOR_INTERVAL_SECS: u64 = 5;

/// Error message flush delay (seconds)
/// After sending critical messages (ERROR, COMPLETED, ABORTED), agent waits
/// this long before transitioning to Idle to ensure gRPC stream has time to
/// transmit the message to the controller. Prevents race condition where
/// stream closes before controller receives the error.
pub const AGENT_ERROR_FLUSH_DELAY_SECS: u64 = 5;

// =============================================================================
// Prepare Phase Defaults
// =============================================================================

/// Default minimum object size (1 MiB)
/// User can override via config: prepare.min_size
pub const DEFAULT_MIN_SIZE: u64 = 1024 * 1024;

/// Default maximum object size (1 MiB)
/// User can override via config: prepare.max_size
pub const DEFAULT_MAX_SIZE: u64 = 1024 * 1024;

/// Default deduplication factor (1 = all unique)
/// User can override via config: prepare.dedup_factor
pub const DEFAULT_DEDUP_FACTOR: usize = 1;

/// Default compression factor (1 = uncompressible)
/// User can override via config: prepare.compress_factor
pub const DEFAULT_COMPRESS_FACTOR: usize = 1;

/// Default post-prepare delay (seconds)
/// After creating objects, wait this long before starting workload
/// Helps ensure object metadata is fully propagated in distributed storage
pub const DEFAULT_POST_PREPARE_DELAY_SECS: u64 = 15;

/// Default directory tree width (subdirectories per level)
pub const DEFAULT_TREE_WIDTH: usize = 10;

/// Default directory tree depth (levels)
pub const DEFAULT_TREE_DEPTH: usize = 3;

/// Default files per directory
pub const DEFAULT_FILES_PER_DIR: usize = 100;

// =============================================================================
// I/O Rate Control Defaults
// =============================================================================

/// Default I/O rate (ops/sec) when not specified
/// None = unlimited (current behavior)
pub const DEFAULT_IO_RATE_OPS_SEC: Option<f64> = None;

// =============================================================================
// Replay Backpressure Defaults (v0.8.9+)
// =============================================================================

/// Lag threshold before switching to best-effort mode
/// When the lag exceeds this the replay reports best-effort mode (a status: operations never
/// start before their scheduled time in any mode)
/// User can override via config: replay.lag_threshold
pub const DEFAULT_REPLAY_LAG_THRESHOLD: Duration = Duration::from_secs(5);

/// Recovery threshold for switching back to normal mode
/// Must be below lag_threshold to prevent flapping (hysteresis)
/// User can override via config: replay.recovery_threshold
pub const DEFAULT_REPLAY_RECOVERY_THRESHOLD: Duration = Duration::from_secs(1);

/// Maximum mode transitions per minute before the replay stays in best-effort mode
/// Prevents oscillation between normal and best-effort modes; the replay then finishes the log
/// User can override via config: replay.max_flaps_per_minute
pub const DEFAULT_REPLAY_MAX_FLAPS_PER_MINUTE: u32 = 3;

/// How long operations already running get to finish when the replay ends early
/// (an error without --continue-on-error, an unreadable row, a crashed task)
/// User can override via config: replay.drain_timeout
pub const DEFAULT_REPLAY_DRAIN_TIMEOUT: Duration = Duration::from_secs(10);

/// Maximum concurrent operations for replay
/// User can override via config: replay.max_concurrent
pub const DEFAULT_REPLAY_MAX_CONCURRENT: usize = 1000;

/// How many of the most recent operations decide the replay mode. The mode follows the
/// smallest lag among the last this many operations that started: the replay counts as behind
/// the recording only when even the best-placed recent operation was late. Operations run in
/// parallel, so punctual and late ones alternate (for example when one waits for a slow
/// object); a single late one must not switch the mode.
pub const DEFAULT_REPLAY_LAG_WINDOW: usize = 16;

/// How many operations the replay reader may have submitted that have not finished.
/// This bounds the memory of a replay: operations that wait for their scheduled time, for
/// the operations they follow or for a free place are counted, so the reader runs at most
/// this far ahead of the replay clock. It does not limit concurrency (`max_concurrent`
/// counts only operations whose I/O is in progress) and is raised to `max_concurrent` if it
/// is smaller. User can override via config: replay.max_pending
pub const DEFAULT_REPLAY_MAX_PENDING: usize = 10_000;

/// Replay generates the data of a write this long before the write is scheduled, so that the
/// time it takes is not part of the write
pub const REPLAY_DATA_LEAD: Duration = Duration::from_secs(1);

/// Writes up to this size take their data from a buffer that each thread keeps (the block of the data pool)
pub const REPLAY_SMALL_WRITE_BYTES: u64 = 1024 * 1024;

/// Memory for write data that is generated ahead of time (MiB). A write that does not fit
/// generates its data when it is its turn, and that time counts as lag.
pub const REPLAY_DATA_AHEAD_MIB: usize = 1024;

/// Whether replay keeps the order of dependent operations on one object by default.
/// `--no-object-order` turns it off, `--object-order` turns it on explicitly.
pub const DEFAULT_REPLAY_OBJECT_ORDER: bool = true;

// =============================================================================
// Engine Replay Defaults
// =============================================================================

/// Reads in flight at once per engine, shared by all loads of the engine
pub const DEFAULT_ENGINE_READS: usize = 4;

/// Writes in flight at once per engine
pub const DEFAULT_ENGINE_WRITES: usize = 4;

/// Alignment of the data buffers of engine replay (one page; also what O_DIRECT wants)
pub const ENGINE_BUFFER_ALIGN: usize = 4096;

/// Writes per engine whose data is ready before they are due (`--writes-ahead`). It must cover a burst.
pub const DEFAULT_ENGINE_WRITES_AHEAD: usize = 64;

/// During the replay, buffers are taken to be filled this many times slower than before it, when nothing else used the
/// memory
pub const ENGINE_REFILL_SLOWDOWN: f64 = 2.0;

/// Free memory that must remain beside the buffers
pub const ENGINE_FREE_MEMORY_MARGIN_BYTES: u64 = 2 * 1024 * 1024 * 1024;

/// A run in which more than this share of one kind of operation started late (by more than
/// ENGINE_LATE_START_NS) was limited by the client, and is not a storage result
pub const ENGINE_CLIENT_LIMIT_LATE_SHARE: f64 = 0.01;

/// It takes at least so many late operations to say so: one of a handful says nothing
pub const ENGINE_CLIENT_LIMIT_MIN_LATE: u64 = 10;

/// For a short run: more than this share, from ENGINE_CLIENT_LIMIT_SHORT_MIN_LATE operations up
pub const ENGINE_CLIENT_LIMIT_SHORT_LATE_SHARE: f64 = 0.1;

/// See ENGINE_CLIENT_LIMIT_SHORT_LATE_SHARE
pub const ENGINE_CLIENT_LIMIT_SHORT_MIN_LATE: u64 = 2;

/// Exit status of a replay that was limited by the client
pub const EXIT_CLIENT_LIMITED: i32 = 4;

/// One in this many CPUs generates write data, for all engines together
pub const ENGINE_WRITE_PREP_CPU_DIVISOR: usize = 2;

/// Never more threads than this generate write data: each makes gigabytes a second, and the memory is the limit by then
pub const ENGINE_WRITE_PREP_MAX_THREADS: usize = 32;

/// Up to this many workers on local files have a thread each; more share the runtime. (It is also the number of blocking calls
/// that a tokio runtime makes at once.)
pub const WORKER_THREADS_MAX: usize = 512;

/// Threads that a worker with a thread of its own may need: itself, one for its blocking calls, and in an agent a second one for
/// those, with some to spare for the rest of the program
pub const THREADS_PER_WORKER: usize = 4;

/// Threads that a process of this program may need beside its workers: for each CPU (the runtimes of the program and of the I/O library)
/// and in all (blocking calls of a runtime). On 96 CPUs, up to some 1250 were seen.
pub const THREADS_PER_PROCESS_AND_CPU: usize = 8;
pub const THREADS_PER_PROCESS: usize = 512;

/// The kernel's large pages, which memory of at least this size is aligned to
pub const HUGE_PAGE_BYTES: usize = 2 * 1024 * 1024;

/// The allocator remembers for this many large pages (32 GiB) that the kernel was asked for them
pub const HUGE_PAGES_REMEMBERED: usize = 16 * 1024;

/// Buffers have sizes in steps of one part in this many of the next power of two, so at most so much is unused
pub const BUFFER_SIZE_STEPS: usize = 8;

/// Idle write buffers that a workload keeps for its next PUTs; above it the allocator gets them, for any use. There are never
/// more of them than were in use at once.
pub const PUT_BUFFERS_MAX_IDLE_BYTES: usize = 8 * 1024 * 1024 * 1024;

/// Blocking threads of the runtime for what needs one now and then (deletes, the start-state check), besides
/// one for every write that can be in flight
pub const ENGINE_SPARE_BLOCKING_THREADS: usize = 512;

/// When there are more engines than starting minutes, the minutes repeat. The clock of each further round of
/// engines is delayed by this much more (modulo one minute), so that engines with the same starting minute do not
/// send their bursts at the same moment. It is one minute times the golden ratio conjugate, which spreads any
/// number of rounds evenly over the minute.
pub const ENGINE_ROUND_DELAY_NS: i64 = 37_082_039_325;

/// An operation that starts more than this after it could have is reported as started late by the client
pub const ENGINE_LATE_START_NS: i64 = 2_000_000;

/// --recorded-duration: the replay gives up when it takes more than this many times the recorded time
pub const DEFAULT_ENGINE_MAX_SLOWDOWN: f64 = 3.0;

/// Exit status when the storage cannot keep up (--max-slowdown)
pub const EXIT_CANNOT_KEEP_UP: i32 = 3;

/// Exit status after a second interrupt (the shell's convention for SIGINT)
pub const EXIT_INTERRUPTED: i32 = 130;

/// Buffer for the replay log (written off the hot path)
pub const ENGINE_LOG_BUFFER_BYTES: usize = 1024 * 1024;

/// A load of more than this many reads is a "large load" in the report
pub const DEFAULT_REPORT_LARGE_LOAD_READS: usize = 100;

/// Load times above these (in seconds) are counted in the report
pub const DEFAULT_REPORT_SLOW_LOAD_SECS: [f64; 3] = [0.5, 1.0, 2.0];

/// Interval of the write backlog sample series of the report, in seconds
pub const DEFAULT_REPORT_BACKLOG_SAMPLE_SECS: u64 = 10;

/// The step between the starting points of consecutive engines is this fraction of the number
/// of minutes in the range (the golden ratio conjugate), moved to the nearest coprime number
pub const ENGINE_START_STEP_FRACTION: f64 = 0.618_033_988_749_894_9;

/// replay-prefill: writes in flight at once
pub const PREFILL_WRITES_AT_ONCE: usize = 8;

/// replay-prefill: free space that must remain after the objects are written
pub const PREFILL_FREE_SPACE_MARGIN_BYTES: u64 = 1024 * 1024 * 1024;

// =============================================================================
// Sleep Durations (polling, monitoring, rate limiting)
// =============================================================================

/// Progress bar update sleep interval (100ms)
/// Used in prepare phase progress monitoring
pub const PROGRESS_MONITOR_SLEEP_MS: u64 = 100;

/// Progress stats refresh interval (0.5 seconds)
/// How often to recalculate ops/sec and throughput
pub const PROGRESS_STATS_REFRESH_SECS: f64 = 0.5;

/// API rate limiting delay (10ms)
/// Small delay to avoid overwhelming cloud storage APIs (GCS list operations)
pub const API_RATE_LIMIT_DELAY_MS: u64 = 10;

/// Container startup wait duration (3 second)
/// Wait time after starting agent container via SSH
pub const CONTAINER_STARTUP_WAIT_SECS: u64 = 3;

/// SSH key propagation wait duration (3 second)
/// Wait time after copying SSH key to remote host
pub const SSH_KEY_PROPAGATION_WAIT_SECS: u64 = 3;

/// CPU monitor sample interval for testing (100ms)
/// Used in unit tests to verify sampling behavior
pub const CPU_MONITOR_TEST_SLEEP_MS: u64 = 100;

// =============================================================================
// Validation and Limits
// =============================================================================

/// Maximum coordinated start delay (prevent accidental huge delays)
pub const MAX_START_DELAY_SECS: u64 = 300; // 5 minutes

/// Minimum concurrency (at least 1 worker)
pub const MIN_CONCURRENCY: usize = 1;

/// Maximum concurrency (prevent resource exhaustion)
pub const MAX_CONCURRENCY: usize = 10_000;

/// Minimum workload duration
pub const MIN_DURATION_SECS: u64 = 1;

/// Maximum workload duration (prevent runaway tests)
pub const MAX_DURATION_SECS: u64 = 86400; // 24 hours

// =============================================================================
// File Naming Conventions
// =============================================================================

/// Results directory name prefix
pub const RESULTS_DIR_PREFIX: &str = "sai3-";

/// Agent results subdirectory name
pub const AGENT_RESULTS_DIR: &str = "sai3-agent-results";

/// Workload results filename
pub const WORKLOAD_RESULTS_FILENAME: &str = "workload_results.tsv";

/// Prepare results filename
pub const PREPARE_RESULTS_FILENAME: &str = "prepare_results.tsv";

/// Consolidated results filename (controller merges agent results)
pub const CONSOLIDATED_RESULTS_FILENAME: &str = "consolidated_results.tsv";

// =============================================================================
// Size Units (for human-readable display)
// =============================================================================

pub const KIB: u64 = 1024;
pub const MIB: u64 = 1024 * KIB;
pub const GIB: u64 = 1024 * MIB;
pub const TIB: u64 = 1024 * GIB;

pub const KB: u64 = 1000;
pub const MB: u64 = 1000 * KB;
pub const GB: u64 = 1000 * MB;
pub const TB: u64 = 1000 * GB;

// =============================================================================
// Helper Functions
// =============================================================================

/// Convert bytes to human-readable string (binary units: KiB, MiB, GiB)
pub fn format_bytes_binary(bytes: u64) -> String {
    if bytes >= TIB {
        format!("{:.2} TiB", bytes as f64 / TIB as f64)
    } else if bytes >= GIB {
        format!("{:.2} GiB", bytes as f64 / GIB as f64)
    } else if bytes >= MIB {
        format!("{:.2} MiB", bytes as f64 / MIB as f64)
    } else if bytes >= KIB {
        format!("{:.2} KiB", bytes as f64 / KIB as f64)
    } else {
        format!("{} B", bytes)
    }
}

/// Convert bytes to human-readable string (decimal units: KB, MB, GB)
pub fn format_bytes_decimal(bytes: u64) -> String {
    if bytes >= TB {
        format!("{:.2} TB", bytes as f64 / TB as f64)
    } else if bytes >= GB {
        format!("{:.2} GB", bytes as f64 / GB as f64)
    } else if bytes >= MB {
        format!("{:.2} MB", bytes as f64 / MB as f64)
    } else if bytes >= KB {
        format!("{:.2} KB", bytes as f64 / KB as f64)
    } else {
        format!("{} B", bytes)
    }
}

/// Engine replay on several hosts: the hosts' engine clocks may start at most this far apart (ns), or the result is not
/// valid. Engines are spread over the minutes of the recording anyway, so a few ms do not matter.
pub const ENGINE_HOSTS_MAX_START_SPREAD_NS: i64 = 10_000_000;

/// Engine replay on several hosts: the controller sets the start this far ahead of the moment the last host is ready (ns),
/// so that the word reaches every host in time
pub const ENGINE_HOSTS_START_LEAD_NS: i64 = 500_000_000;

/// Engine replay on several hosts: the controller measures each host's clock with this many probes and keeps the one
/// with the shortest round trip
pub const ENGINE_HOSTS_CLOCK_PROBES: u32 = 5;

/// Engine replay on several hosts: a host's result may come in at most this many parts (64 GiB)
pub const ENGINE_HOSTS_RESULT_MAX_PARTS: u32 = 1 << 16;

/// Engine replay on several hosts: a host's result is sent in parts of at most this many bytes
pub const ENGINE_HOSTS_RESULT_PART_BYTES: usize = 1 << 20;

/// The exact build of this program: a hash of its source (`crate::source_id`), the same with or without git. Every
/// agent of a distributed job must run the controller's build.
pub const BUILD_ID: &str = env!("SAI3_BUILD_ID");

/// The git commit of the build, for people: "commit X", "commit X with changes" or "no git"
pub const BUILD_LABEL: &str = env!("SAI3_BUILD_LABEL");

/// Engine replay: how often (seconds) each host prints, and sends to the controller, how far its engines have come
/// (`--progress-secs`; 0: never)
pub const ENGINE_PROGRESS_INTERVAL_SECS: u64 = 60;

/// Engine replay: an engine's projected end of its stretch follows its pace over this many of the last progress
/// intervals
pub const ENGINE_PROGRESS_TREND_INTERVALS: usize = 3;

/// Engine replay scores: provisional pass mark of the GPU time saved (a share of the possible saving)
pub const SCORE_PASS_MARK: f64 = 0.90;

/// Engine replay scores: above this share of the measured requests left out (no output tokens) or unfinished (a load
/// that did not end), the report warns; above the second, its scores are unreliable and give no verdict.
pub const SCORE_WARNING_SHARE: f64 = 0.01;
pub const SCORE_UNRELIABLE_SHARE: f64 = 0.05;

/// Engine replay scores: the estimated time to the first token holds only if no more than this share of the measured
/// operations started more than `ENGINE_LATE_START_NS` after they could (the replay kept the schedule).
pub const SCORE_LATE_SHARE: f64 = 0.01;

/// Nanoseconds per second and per millisecond, and a share as a percentage, for the text of the scores
pub const SCORE_NS_PER_SEC: f64 = 1e9;
pub const SCORE_NS_PER_MS: f64 = 1e6;
pub const SCORE_PERCENT: f64 = 100.0;

/// Requests file: its header is line 1, so data row `n` (from 0) is on this line plus `n`
pub const REQUESTS_FIRST_ROW_LINE: usize = 2;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_format_bytes_binary() {
        assert_eq!(format_bytes_binary(0), "0 B");
        assert_eq!(format_bytes_binary(512), "512 B");
        assert_eq!(format_bytes_binary(1024), "1.00 KiB");
        assert_eq!(format_bytes_binary(1536), "1.50 KiB");
        assert_eq!(format_bytes_binary(1_048_576), "1.00 MiB");
        assert_eq!(format_bytes_binary(1_073_741_824), "1.00 GiB");
    }

    #[test]
    fn test_bucket_boundaries_sorted() {
        // Verify bucket boundaries are in ascending order
        for i in 1..BUCKET_BOUNDARIES.len() {
            assert!(
                BUCKET_BOUNDARIES[i] > BUCKET_BOUNDARIES[i - 1],
                "Bucket boundaries must be strictly increasing"
            );
        }
    }

    #[test]
    fn test_bucket_labels_match_boundaries() {
        assert_eq!(
            BUCKET_LABELS.len(),
            BUCKET_BOUNDARIES.len(),
            "Number of labels must match number of boundaries"
        );
        assert_eq!(
            BUCKET_LABELS.len(),
            NUM_BUCKETS,
            "Number of labels must match NUM_BUCKETS"
        );
    }
}
