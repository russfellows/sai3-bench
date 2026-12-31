// src/bin/agent.rs

// tonic::Status (the gRPC error type) is large; boxing it would only add noise here
#![allow(clippy::result_large_err)]
use anyhow::{Context, Result};
use clap::Parser;
use dotenvy::dotenv;
use futures::{stream::FuturesUnordered, StreamExt};
use std::env;
use std::fs;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Instant;
use tokio::sync::{broadcast, Mutex, Semaphore};
use tonic::transport::server::TcpIncoming;
use tonic::{transport::Server, Request, Response, Status};
use tracing::{debug, error, info, warn};

// Use AWS async SDK directly for listing to avoid nested runtimes
use aws_config::{self, BehaviorVersion};
use aws_sdk_s3 as s3;

// Modern ObjectStore pattern (v0.9.4+)
use s3dlio::object_store::store_for_uri;

// v0.7.11: CPU utilization monitoring
use sai3_bench::cpu_monitor::{CpuMonitor, CpuUtilization};
use sai3_bench::direct_transfers::DirectTransfers;
use sai3_bench::job_gate::gate;

pub mod pb {
    // tonic-generated code returns tonic::Status (large) in Result; not ours to change
    #[allow(clippy::result_large_err)]
    pub mod iobench {
        include!("../pb/iobench.rs");
    }
}
use pb::iobench::agent_server::{Agent, AgentServer};
use pb::iobench::{
    control_message::Command, AgentQueryRequest, AgentQueryResponse, BarrierRequest,
    BarrierResponse, ControlMessage, Empty, ErrorType, LiveStats, OpAggregateMetrics, OpSummary,
    PhaseProgress, PingReply, PreFlightRequest, PreFlightResponse, PrepareSummary, ResultLevel,
    RunGetRequest, RunPutRequest, RunWorkloadRequest, StageSummary, TriStateToggle,
    ValidationResult, WorkloadPhase, WorkloadSummary,
};

/// `LiveStats` that tells the controller why this agent cannot go on (status 3, ERROR).
fn error_stats(agent_id: &str, message: String) -> LiveStats {
    LiveStats {
        agent_id: agent_id.to_string(),
        status: 3, // ERROR
        error_message: message,
        ..Default::default()
    }
}

/// `LiveStats` that tells the controller the agent accepted the job (status 1, READY).
fn ready_stats(agent_id: &str) -> LiveStats {
    LiveStats {
        agent_id: agent_id.to_string(),
        status: 1, // READY
        agent_timestamp_ns: get_agent_timestamp_ns(),
        ..Default::default()
    }
}

/// Why no job is accepted while an earlier one is stopping
fn still_stopping() -> String {
    format!(
        "Agent is busy: an earlier job is still stopping ({}). Try again when it has ended; if an operation never \
         returns, restart the agent.",
        gate().waiting_for()
    )
}

/// Refuse a job: log the reason, remember it and tell the controller. Used for every reason
/// to stop before the first stage, so the controller always learns the agent's own words
/// (and does not have to wait for its startup timeout).
async fn reject_job(
    state: &AgentState,
    tx_stats: &tokio::sync::mpsc::Sender<LiveStats>,
    agent_id: &str,
    job: u64,
    reason: String,
) {
    error!("Control reader: rejecting job: {}", reason);
    state.set_error_for(job, reason.clone()).await;
    state.give_up_job(job, "job refused").await;
    let _ = tx_stats.send(error_stats(agent_id, reason)).await;
}

/// Helper function to get current timestamp with optional simulated clock skew.
///
/// For testing clock synchronization with local agents, set SAI3_AGENT_CLOCK_SKEW_MS
/// environment variable to simulate clock skew in milliseconds (can be negative).
///
/// Examples:
///   SAI3_AGENT_CLOCK_SKEW_MS=5000   # Agent clock 5 seconds ahead
///   SAI3_AGENT_CLOCK_SKEW_MS=-3000  # Agent clock 3 seconds behind
///
/// This allows testing the distributed clock synchronization protocol without
/// needing different physical machines with actual clock skew.
fn get_agent_timestamp_ns() -> i64 {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos() as i64;

    // Check for test clock skew (only reads once at function definition, but that's ok for testing)
    if let Ok(skew_ms_str) = env::var("SAI3_AGENT_CLOCK_SKEW_MS") {
        if let Ok(skew_ms) = skew_ms_str.parse::<i64>() {
            let skew_ns = skew_ms * 1_000_000;
            eprintln!(
                "[TEST MODE] Simulating clock skew: {} ms ({} ns)",
                skew_ms, skew_ns
            );
            return now + skew_ns;
        }
    }

    now
}

#[derive(Parser)]
#[command(
    name = "sai3bench-agent",
    version,
    about = "SAI3 Benchmark Agent (gRPC)"
)]
struct Cli {
    /// Increase verbosity (-v = info, -vv = debug, -vvv = trace)
    #[arg(short, long, action = clap::ArgAction::Count)]
    verbose: u8,

    /// Listen address, e.g. 0.0.0.0:7167
    #[arg(long, default_value = "0.0.0.0:7167")]
    listen: String,

    /// Enable TLS with an ephemeral self-signed certificate
    #[arg(long, default_value_t = false)]
    tls: bool,

    /// Subject DNS name for the self-signed cert (default "localhost")
    /// Controller must use --agent-domain to match this value for SNI.
    #[arg(long, default_value = "localhost")]
    tls_domain: String,

    /// If set, write the generated cert & key (PEM) here for the controller to trust with --agent-ca
    #[arg(long)]
    tls_write_ca: Option<std::path::PathBuf>,

    /// Optional comma-separated Subject Alternative Names (DNS names and/or IPs)
    /// Example: "localhost,myhost,10.0.0.5"
    /// NOTE: With the current minimal change we treat these as DNS names; see note below.
    #[arg(long)]
    tls_sans: Option<String>,

    /// Optional operation log path (s3dlio oplog) - applies to all workloads executed by this agent
    /// Can be overridden per-workload via config YAML op_log_path field, but the agent keeps ONE
    /// op-log session per process: every job must resolve to the same file (a job asking for a
    /// different path is rejected), and the log is finalized when the agent shuts down
    /// Agent appends agent_id to filename to avoid collisions (e.g., oplog-agent1.tsv.zst)
    /// Supports environment variables: S3DLIO_OPLOG_BUF=8192 (buffer size)
    /// Note: For sorted oplogs, use 'sai3-bench sort' post-processing after capture
    #[arg(long)]
    op_log: Option<std::path::PathBuf>,

    /// Number of Tokio worker threads for this agent process (v0.8.92)
    ///
    /// Controls how many OS threads the sai3-bench agent's async executor uses.
    /// Defaults to the value of TOKIO_WORKER_THREADS env var, or num_cpus if
    /// neither is set.
    ///
    /// For high-concurrency S3 workloads, set this to at least your `concurrency`
    /// value (e.g. --worker-threads 384 for concurrency: 384).
    ///
    /// You can also set the YAML field `s3dlio_optimization.tokio_worker_threads`
    /// as documentation, but the agent runtime is already built by the time the
    /// YAML arrives — use this CLI flag or TOKIO_WORKER_THREADS env var instead.
    #[arg(long)]
    worker_threads: Option<usize>,
}

/// Agent state for workload management and cancellation
#[derive(Clone)]
struct AgentState {
    /// Current workload state
    state: Arc<Mutex<WorkloadState>>,
    /// Error message (if state is Failed)
    error_message: Arc<Mutex<Option<String>>>,
    /// Optional operation log path (from CLI --op-log flag)
    agent_op_log_path: Option<std::path::PathBuf>,
    /// v0.8.4: Agent ID for current workload (for execute_workload RPC)
    agent_id: Arc<Mutex<Option<String>>>,
    /// v0.8.4: Config YAML for current workload (for execute_workload RPC)
    config_yaml: Arc<Mutex<Option<String>>>,
    /// v0.8.4: LiveStatsTracker for current workload (for execute_workload RPC)
    tracker: Arc<Mutex<Option<Arc<sai3_bench::live_stats::LiveStatsTracker>>>>,
    /// v0.8.4: Operation log path for current workload (for execute_workload RPC)
    op_log_path: Arc<Mutex<Option<String>>>,
    /// v0.8.7: Agent index for distributed cleanup (0-based)
    agent_index: Arc<Mutex<Option<u32>>>,
    /// v0.8.7: Total number of agents for distributed cleanup
    num_agents: Arc<Mutex<Option<u32>>>,
    /// v0.8.14: Flag to track when COMPLETED message has been sent (fixes race with control reader)
    completion_sent: Arc<Mutex<bool>>,
    /// v0.8.24: Shared storage flag for distributed prepare (true=shared, false=isolated)
    shared_storage: Arc<Mutex<Option<bool>>>,
    /// v0.8.26: YAML-driven stage sequence (optional - uses hardcoded states if None)
    stages: Arc<Mutex<Option<Vec<sai3_bench::config::StageConfig>>>>,
    /// v0.8.61: Barrier release channel - sends (barrier_index, barrier_sequence) when RELEASE_BARRIER received
    /// Uses NUMERIC stage index ONLY (u32) - NO string names
    barrier_release_tx: broadcast::Sender<(u32, u32)>,
    /// The controller's messages to a running engine replay stage (None when none runs)
    engine_replay_tx: Arc<
        std::sync::Mutex<
            Option<tokio::sync::mpsc::UnboundedSender<sai3_bench::engine_replay::multi::ToAgent>>,
        >,
    >,
    /// Number of the job that owns `state` (0 = no job yet). Every accepted job gets the next
    /// number. It is only changed while `state` is locked, and every task that acts for a job
    /// (state change, error text, abort) checks its number under that same lock, so a task
    /// left over from an earlier job or connection can never act on a later job.
    job_gen: Arc<std::sync::atomic::AtomicU64>,
    /// True from the moment a job is accepted until nothing of it is left that could touch the storage. Only changed
    /// while `state` is locked. The next job is accepted only when this is false, whatever `state` says.
    job_active: Arc<std::sync::atomic::AtomicBool>,
}

#[derive(Debug, Clone, PartialEq)]
enum WorkloadState {
    Idle, // Ready to accept new workload

    // YAML-driven stage execution (v0.8.26+)
    // This is now the ONLY execution model - hardcoded states have been removed
    AtStage {
        stage_index: usize,   // Index in stages array (0-based)
        stage_name: String,   // Stage name from config (e.g., "preflight", "epoch-1")
        ready_for_next: bool, // true = at barrier, waiting to proceed; false = executing stage
    },

    /* v0.8.29: LEGACY STATES REMOVED - All code must use YAML-driven AtStage
    // Legacy hardcoded states (DEPRECATED - use AtStage for new code)
    // These remain for backward compatibility when config.distributed.stages is None
    #[deprecated(note = "Use AtStage with YAML-driven stages instead")]
    #[allow(dead_code)]  // Reserved for backward compatibility
    Validating,        // Pre-flight checks running
    #[deprecated(note = "Use AtStage with YAML-driven stages instead")]
    #[allow(dead_code)]  // Reserved for backward compatibility
    PrepareReady,      // Validation passed, waiting for prepare barrier
    #[deprecated(note = "Use AtStage with YAML-driven stages instead")]
    #[allow(dead_code)]  // Reserved for backward compatibility
    Preparing,         // Creating/cleaning objects
    #[deprecated(note = "Use AtStage with YAML-driven stages instead")]
    #[allow(dead_code)]  // Reserved for backward compatibility
    ExecuteReady,      // Prepare complete, waiting for execute barrier
    #[deprecated(note = "Use AtStage with YAML-driven stages instead")]
    #[allow(dead_code)]  // Reserved for backward compatibility
    Executing,         // Running I/O workload
    #[deprecated(note = "Use AtStage with YAML-driven stages instead")]
    #[allow(dead_code)]  // Reserved for backward compatibility
    CleanupReady,      // Execution complete, waiting for cleanup barrier
    #[deprecated(note = "Use AtStage with YAML-driven stages instead")]
    #[allow(dead_code)]  // Reserved for backward compatibility
    Cleaning,          // Removing objects
    */
    Completed, // All phases done successfully
    Failed,    // Error occurred (backward compat - no error message)
    Aborting,  // Emergency shutdown in progress

               /* v0.8.29: EVEN OLDER LEGACY STATES REMOVED
               // Even older legacy states for backward compatibility (will be phased out)
               // Note: Ready is pattern-matched but not constructed in production code (only in tests)
               #[allow(dead_code)]
               Ready,             // Old: Validated, waiting for coordinated start
               Running,           // Old: Workload executing (maps to Executing)
               */
}

impl AgentState {
    fn new(agent_op_log_path: Option<std::path::PathBuf>) -> Self {
        let (barrier_release_tx, _) = broadcast::channel(16); // v0.8.26: Barrier release notifications
        Self {
            state: Arc::new(Mutex::new(WorkloadState::Idle)),
            error_message: Arc::new(Mutex::new(None)),
            agent_op_log_path,
            agent_id: Arc::new(Mutex::new(None)),
            config_yaml: Arc::new(Mutex::new(None)),
            tracker: Arc::new(Mutex::new(None)),
            op_log_path: Arc::new(Mutex::new(None)),
            agent_index: Arc::new(Mutex::new(None)),
            num_agents: Arc::new(Mutex::new(None)),
            completion_sent: Arc::new(Mutex::new(false)),
            shared_storage: Arc::new(Mutex::new(None)),
            stages: Arc::new(Mutex::new(None)),
            barrier_release_tx,
            engine_replay_tx: Arc::new(std::sync::Mutex::new(None)),
            job_gen: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            job_active: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        }
    }

    /// Validate state transition before applying
    #[allow(deprecated)] // We still support deprecated states for backward compat
    fn can_transition(from: &WorkloadState, to: &WorkloadState) -> bool {
        use WorkloadState::*;

        // AtStage transitions (v0.8.26+ YAML-driven stages)
        match (from, to) {
            // Stage execution: not ready -> ready (at barrier)
            (
                AtStage {
                    stage_index: i1,
                    ready_for_next: false,
                    ..
                },
                AtStage {
                    stage_index: i2,
                    ready_for_next: true,
                    ..
                },
            ) if i1 == i2 => true,

            // Stage transition: ready at stage N -> executing stage N+1
            (
                AtStage {
                    stage_index: i1,
                    ready_for_next: true,
                    ..
                },
                AtStage {
                    stage_index: i2,
                    ready_for_next: false,
                    ..
                },
            ) if *i2 == i1 + 1 => true,

            // v0.8.28: Validated state (pseudo-stage 0) -> execute first real stage (also index 0)
            // This handles: "validated" ready -> "preflight" executing (both at index 0)
            (
                AtStage {
                    stage_index: 0,
                    ready_for_next: true,
                    stage_name,
                },
                AtStage {
                    stage_index: 0,
                    ready_for_next: false,
                    ..
                },
            ) if stage_name == "validated" => true,

            // Preflight (stage 0) always runs first; YAML stages begin at index 1.
            // Allow direct transition from preflight executing -> first YAML stage executing.
            (
                AtStage {
                    stage_index: 0,
                    ready_for_next: false,
                    stage_name,
                },
                AtStage {
                    stage_index: 1,
                    ready_for_next: false,
                    ..
                },
            ) if stage_name == "preflight" => true,

            // Start first stage from Idle (executing mode)
            (
                Idle,
                AtStage {
                    stage_index: 0,
                    ready_for_next: false,
                    ..
                },
            ) => true,

            // v0.8.28: Validation complete - ready for first stage barrier
            // This is used when START handler validates config and sets ready state
            (
                Idle,
                AtStage {
                    stage_index: 0,
                    ready_for_next: true,
                    ..
                },
            ) => true,

            // =========================================================================
            // LEGACY TRANSITION COMMENTED OUT - v0.8.29 Preparing state removed
            // =========================================================================
            // Bridge from old barrier flow to new YAML-driven stages (v0.8.26)
            // When using stages with barrier_sync, we go Idle→Validating→PrepareReady→Preparing→AtStage
            // (Preparing, AtStage { stage_index: 0, ready_for_next: false, .. }) => return true,

            // Complete final stage -> Completed
            (
                AtStage {
                    ready_for_next: true,
                    ..
                },
                Completed,
            ) => true,

            // v0.8.28: Cleanup after disconnect at barrier -> Idle
            (
                AtStage {
                    ready_for_next: true,
                    ..
                },
                Idle,
            ) => true,

            // Stage error -> Failed
            (AtStage { .. }, Failed) => true,

            // Abort from any stage
            (AtStage { .. }, Aborting) => true,

            // Terminal state transitions
            (Completed, Idle) => true, // Reset for next workload
            (Failed, Idle) => true,    // Error recovery

            // Abort from any state
            (_, Aborting) => true,
            (Aborting, Idle) => true, // Cleanup complete after abort

            // No-op: Idle → Idle for safety
            (Idle, Idle) => true,
            (Failed, Failed) => true,

            _ => false, // All other transitions invalid
        }

        /* v0.8.29: ALL LEGACY TRANSITIONS REMOVED - Use YAML-driven stages only
        matches!(
            (from, to),
            // Deprecated v0.8.25 barrier sync flow (still supported for backward compat)
            (Idle, Validating)                  // Pre-flight validation starts
            | (Validating, PrepareReady)        // Validation passed, ready for prepare
            | (Validating, Failed)              // Validation failed
            | (PrepareReady, Preparing)         // Barrier cleared, start prepare
            | (Preparing, ExecuteReady)         // Prepare complete, ready for execute
            | (Preparing, Failed)               // Prepare error
            | (ExecuteReady, Executing)         // Barrier cleared, start execution
            | (Executing, CleanupReady)         // Execution complete, ready for cleanup
            | (Executing, Failed)               // Execution error
            | (CleanupReady, Cleaning)          // Barrier cleared, start cleanup
            | (Cleaning, Completed)             // Cleanup complete
            | (Cleaning, Failed)                // Cleanup error
            | (Completed, Idle)                 // Reset for next workload
            | (Failed, Idle)                    // Error recovery

            // Abort from any state
            | (_, Aborting)
            | (Aborting, Idle)                  // Cleanup complete

            // Even older legacy backward-compatible flow (when barrier_sync.enabled=false)
            | (Idle, Ready)                     // Old: RPC arrives, validation passes
            | (Idle, Failed)                    // Old: RPC arrives, validation fails
            | (Ready, Running)                  // Old: Start time reached, spawn workload
            | (Ready, Idle)                     // Old: Abort during coordinated start
            | (Running, Idle)                   // Old: Workload completed successfully
            | (Running, Failed)                 // Old: Workload error
            // Note: (Running, Aborting) removed - already covered by (_, Aborting) above

            // No-op transitions for race condition safety
            | (Idle, Idle)
            | (Failed, Failed)
        )
        */
    }

    /// Change to a new state, with validation and logging
    fn apply_transition(
        state: &mut WorkloadState,
        new_state: WorkloadState,
        reason: &str,
    ) -> Result<(), String> {
        // v0.8.14: Handle same-state transitions as no-op (race condition between stats writer and control reader)
        if *state == new_state {
            debug!(
                "Agent state already {:?}, ignoring redundant transition ({})",
                *state, reason
            );
            return Ok(());
        }

        if !Self::can_transition(state, &new_state) {
            let msg = format!(
                "Invalid state transition: {:?} → {:?} (reason: {})",
                *state, new_state, reason
            );
            error!("{}", msg);
            return Err(msg);
        }
        info!(
            "Agent state transition: {:?} → {:?} ({})",
            *state, new_state, reason
        );
        *state = new_state;
        Ok(())
    }

    /// Accept a new job: only when no job owns the agent (Idle, or a finished or failed job
    /// whose last messages are still being flushed). Returns the new job's number.
    async fn claim_job(&self, first: WorkloadState) -> Result<u64, String> {
        // A validation may be over for its controller while a request it no longer needs is still under way.
        let began = Instant::now();
        while !self.job_is_active()
            && (gate().validations() > 0 || gate().operations() > 0)
            && began.elapsed() < sai3_bench::constants::VALIDATION_END_WAIT
        {
            tokio::time::sleep(sai3_bench::constants::JOB_STOP_POLL_INTERVAL).await;
        }
        let mut state = self.state.lock().await;
        if self.job_is_active() {
            return Err(if gate().is_closed() {
                still_stopping()
            } else {
                format!(
                    "Agent is busy (state {:?}): an earlier job is still running on it.",
                    *state
                )
            });
        }
        if gate().validations() > 0 || gate().operations() > 0 {
            return Err(
                "Agent is busy: storage operations of an earlier validation are still under way. Try again \
                 when they have ended; if one never returns, restart the agent."
                    .to_string(),
            );
        }
        let job = self
            .job_gen
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
            + 1;
        info!(
            "Agent state transition: {:?} → {:?} (job {} accepted)",
            *state, first, job
        );
        *state = first;
        self.job_active
            .store(true, std::sync::atomic::Ordering::SeqCst);
        *self.error_message.lock().await = None;
        Ok(job)
    }

    /// True while `job` is the job that owns the agent.
    async fn owns(&self, job: u64) -> bool {
        let _state = self.state.lock().await;
        self.job_gen.load(std::sync::atomic::Ordering::SeqCst) == job
    }

    /// Change the state for the task of `job`: refused when another job owns the agent.
    async fn transition_for(
        &self,
        job: u64,
        new_state: WorkloadState,
        reason: &str,
    ) -> Result<(), String> {
        let mut state = self.state.lock().await;
        if self.job_gen.load(std::sync::atomic::Ordering::SeqCst) != job {
            return Err(format!("job {} no longer owns the agent ({})", job, reason));
        }
        Self::apply_transition(&mut state, new_state, reason)
    }

    /// The job that owns the agent is over and reported: back to Idle. While operations or tasks of it are left, the
    /// agent is not free, and says Aborting.
    async fn release_finished_job(&self, job: u64, reason: &str) {
        let mut state = self.state.lock().await;
        if self.job_gen.load(std::sync::atomic::Ordering::SeqCst) != job
            || !matches!(*state, WorkloadState::Completed | WorkloadState::Failed)
        {
            return;
        }
        let next = if self.job_is_active() {
            WorkloadState::Aborting
        } else {
            WorkloadState::Idle
        };
        info!(
            "Agent state transition: {:?} → {:?} ({})",
            *state, next, reason
        );
        *state = next;
    }

    /// True from the moment a job is accepted until nothing of it is left that could touch the storage
    fn job_is_active(&self) -> bool {
        self.job_active.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// Nothing of `job` is left: no operation, no task. Only now can the next job be accepted.
    async fn job_is_over(&self, job: u64) {
        let mut state = self.state.lock().await;
        assert_eq!(self.job_gen.load(std::sync::atomic::Ordering::SeqCst), job);
        self.job_active
            .store(false, std::sync::atomic::Ordering::SeqCst);
        if *state == WorkloadState::Aborting {
            info!(
                "Agent state transition: Aborting → Idle (nothing of job {} is left)",
                job
            );
            *state = WorkloadState::Idle;
        }
        gate().reopen();
    }

    /// Stop `job` (None: whatever job is running). Nothing of it starts any more; the agent is free as soon as what is
    /// under way has ended, see `job_is_over`. Returns the number of the job that is stopping.
    async fn stop_job(&self, job: Option<u64>, reason: &str) -> Option<u64> {
        let mut state = self.state.lock().await;
        let current = self.job_gen.load(std::sync::atomic::Ordering::SeqCst);
        if job.is_some_and(|j| j != current) {
            info!("The agent belongs to another job now ({})", reason);
            return None;
        }
        if self.job_is_active() {
            gate().close();
            if matches!(*state, WorkloadState::AtStage { .. }) {
                info!(
                    "Agent state transition: {:?} → Aborting ({})",
                    *state, reason
                );
                *state = WorkloadState::Aborting;
            }
            return Some(current);
        }
        if *state != WorkloadState::Idle {
            info!("Agent state transition: {:?} → Idle ({})", *state, reason);
            *state = WorkloadState::Idle;
        }
        None
    }

    /// `job` ends before any of its stages was started.
    async fn give_up_job(&self, job: u64, reason: &str) {
        gate().finish().await;
        self.job_is_over(job).await;
        self.stop_job(Some(job), reason).await;
    }

    /// `job` has failed. A job that was told to stop stays in Aborting.
    async fn fail_job(&self, job: u64, error: &str) {
        let mut state = self.state.lock().await;
        if self.job_gen.load(std::sync::atomic::Ordering::SeqCst) == job
            && matches!(*state, WorkloadState::AtStage { .. })
        {
            let _ = Self::apply_transition(&mut state, WorkloadState::Failed, error);
        }
    }

    /// Remember the error text of `job` (ignored when another job owns the agent).
    async fn set_error_for(&self, job: u64, error: String) {
        let _state = self.state.lock().await;
        if self.job_gen.load(std::sync::atomic::Ordering::SeqCst) == job {
            *self.error_message.lock().await = Some(error);
        }
    }

    async fn get_state(&self) -> WorkloadState {
        self.state.lock().await.clone()
    }

    /// v0.8.14: Mark completion message as sent (before flush delay)
    /// This allows control reader to distinguish normal disconnect from abnormal
    async fn mark_completion_sent(&self) {
        let mut sent = self.completion_sent.lock().await;
        *sent = true;
        debug!("Marked completion as sent");
    }

    /// v0.8.14: Check if completion message was sent
    async fn is_completion_sent(&self) -> bool {
        *self.completion_sent.lock().await
    }

    /// v0.8.14: Reset completion flag for new workload
    async fn reset_completion_sent(&self) {
        let mut sent = self.completion_sent.lock().await;
        *sent = false;
    }

    // v0.8.4: Additional state management for execute_workload RPC

    async fn set_agent_id(&self, id: String) {
        let mut agent_id = self.agent_id.lock().await;
        *agent_id = Some(id);
    }

    async fn get_agent_id(&self) -> Option<String> {
        self.agent_id.lock().await.clone()
    }

    async fn set_config_yaml(&self, yaml: String) {
        let mut config_yaml = self.config_yaml.lock().await;
        *config_yaml = Some(yaml);
    }

    async fn get_config_yaml(&self) -> Option<String> {
        self.config_yaml.lock().await.clone()
    }

    async fn set_tracker(&self, t: Arc<sai3_bench::live_stats::LiveStatsTracker>) {
        let mut tracker = self.tracker.lock().await;
        *tracker = Some(t);
    }

    async fn get_tracker(&self) -> Option<Arc<sai3_bench::live_stats::LiveStatsTracker>> {
        self.tracker.lock().await.clone()
    }

    async fn set_op_log_path(&self, path: Option<String>) {
        let mut op_log_path = self.op_log_path.lock().await;
        *op_log_path = path;
    }

    async fn get_op_log_path(&self) -> Option<String> {
        self.op_log_path.lock().await.clone()
    }

    async fn set_agent_index(&self, index: u32) {
        let mut agent_index = self.agent_index.lock().await;
        *agent_index = Some(index);
    }

    async fn get_agent_index(&self) -> Option<u32> {
        *self.agent_index.lock().await
    }

    async fn set_num_agents(&self, num: u32) {
        let mut num_agents = self.num_agents.lock().await;
        *num_agents = Some(num);
    }

    async fn get_num_agents(&self) -> Option<u32> {
        *self.num_agents.lock().await
    }

    async fn set_shared_storage(&self, shared: bool) {
        let mut shared_storage = self.shared_storage.lock().await;
        *shared_storage = Some(shared);
    }

    async fn get_shared_storage(&self) -> Option<bool> {
        *self.shared_storage.lock().await
    }

    async fn set_stages(&self, stages: Option<Vec<sai3_bench::config::StageConfig>>) {
        let mut stages_lock = self.stages.lock().await;
        *stages_lock = stages;
    }

    async fn get_stages(&self) -> Option<Vec<sai3_bench::config::StageConfig>> {
        self.stages.lock().await.clone()
    }

    /// v0.8.61: Subscribe to barrier release notifications
    /// Returns receiver for (barrier_index, barrier_sequence) tuples (both u32)
    fn subscribe_barrier_release(&self) -> broadcast::Receiver<(u32, u32)> {
        self.barrier_release_tx.subscribe()
    }

    /// v0.8.61: Notify that a barrier has been released by controller
    /// Uses NUMERIC barrier index (0, 1, 2...) ONLY - NO string names
    fn notify_barrier_release(&self, barrier_index: u32, barrier_sequence: u32) {
        // Note: send() can fail if no receivers, but that's OK (agent may not be at barrier)
        let _ = self
            .barrier_release_tx
            .send((barrier_index, barrier_sequence));
    }
}

struct AgentSvc {
    state: AgentState,
}

impl AgentSvc {
    fn new(state: AgentState) -> Self {
        Self { state }
    }
}

/// Extract all object storage URIs from config (s3://, gs://, az://)
fn extract_object_storage_endpoints_from_config(
    config: &sai3_bench::config::Config,
    agent_id: Option<&str>,
) -> Vec<String> {
    let object_storage_schemes = ["s3://", "gs://", "az://"];
    let is_object_storage = |uri: &str| object_storage_schemes.iter().any(|s| uri.starts_with(s));

    // When called for a specific agent: check if that agent has per-agent endpoints.
    // If so, validate ONLY those — not the full global list.
    if let (Some(id), Some(ref distributed)) = (agent_id, &config.distributed) {
        for agent in &distributed.agents {
            let matches = agent.id.as_deref() == Some(id) || agent.address == id;
            if matches {
                let mut per_agent = Vec::new();
                if let Some(ref target) = agent.target_override {
                    if is_object_storage(target) {
                        per_agent.push(target.clone());
                    }
                }
                if let Some(ref multi) = agent.multi_endpoint {
                    for ep in &multi.endpoints {
                        if is_object_storage(ep) && !per_agent.contains(ep) {
                            per_agent.push(ep.clone());
                        }
                    }
                }
                if !per_agent.is_empty() {
                    return per_agent;
                }
                // Agent found but has no per-agent endpoints — fall through to global
                break;
            }
        }
    }

    // Fall back: collect from top-level config (standalone mode or no per-agent override)
    let mut endpoints = Vec::new();

    if let Some(ref target) = config.target {
        if is_object_storage(target) {
            endpoints.push(target.clone());
        }
    }

    if let Some(ref multi) = config.multi_endpoint {
        for ep in &multi.endpoints {
            if is_object_storage(ep) && !endpoints.contains(ep) {
                endpoints.push(ep.clone());
            }
        }
    }

    if let Some(ref prepare) = config.prepare {
        for ensure in &prepare.ensure_objects {
            if let Some(ref uri) = ensure.base_uri {
                if is_object_storage(uri) && !endpoints.contains(uri) {
                    endpoints.push(uri.clone());
                }
            }
        }
    }

    // When no specific agent_id, also collect all per-agent endpoints
    // (used for config inspection, not for per-agent preflight)
    if agent_id.is_none() {
        if let Some(ref distributed) = config.distributed {
            for agent in &distributed.agents {
                if let Some(ref target) = agent.target_override {
                    if is_object_storage(target) && !endpoints.contains(target) {
                        endpoints.push(target.clone());
                    }
                }
                if let Some(ref multi) = agent.multi_endpoint {
                    for ep in &multi.endpoints {
                        if is_object_storage(ep) && !endpoints.contains(ep) {
                            endpoints.push(ep.clone());
                        }
                    }
                }
            }
        }
    }

    endpoints
}

/// Apply credential environment variables forwarded by the controller.
///
/// The controller embeds allow-listed credential env vars in `config.distributed_env`
/// before serialising the config to YAML and sending it to agents.  This function
/// applies them to the current process environment so that storage SDK clients
/// (aws-sdk, gcp-storage, azure-sdk) pick them up automatically.
///
/// Key names (never values) are logged at `info` level for audit purposes.
/// Variables that are already set in the agent's own environment are NOT overwritten
/// — local config always wins.
fn apply_distributed_env(config: &sai3_bench::config::Config) {
    if config.distributed_env.is_empty() {
        return;
    }
    let mut applied = Vec::new();
    let mut skipped = Vec::new();
    for (key, value) in &config.distributed_env {
        if std::env::var(key).is_ok() {
            // Already set locally — do not overwrite
            skipped.push(key.as_str());
        } else {
            // SAFETY: single-threaded at this point; no other thread reads env vars.
            // std::env::set_var is documented as unsafe in Rust 2024 edition but is
            // the correct mechanism here.
            #[allow(unsafe_code)]
            unsafe {
                std::env::set_var(key, value);
            }
            applied.push(key.as_str());
        }
    }
    if !applied.is_empty() {
        info!(
            "Applied {} forwarded credential variable{} from controller: {}",
            applied.len(),
            if applied.len() == 1 { "" } else { "s" },
            applied.join(", ")
        );
    }
    if !skipped.is_empty() {
        info!(
            "Skipped {} forwarded credential variable{} already set in agent environment: {}",
            skipped.len(),
            if skipped.len() == 1 { "" } else { "s" },
            skipped.join(", ")
        );
    }
}

fn extract_filesystem_path_from_config(
    config: &sai3_bench::config::Config,
) -> Option<std::path::PathBuf> {
    // First try config.target (standalone mode)
    if let Some(target) = config.target.as_ref() {
        if let Some(path) = target
            .strip_prefix("file://")
            .or_else(|| target.strip_prefix("direct://"))
            .map(std::path::PathBuf::from)
        {
            return Some(path);
        }
    }

    // If target not set or not filesystem, check multi_endpoint (distributed mode)
    if let Some(ref multi) = config.multi_endpoint {
        for endpoint in &multi.endpoints {
            if let Some(path) = endpoint
                .strip_prefix("file://")
                .or_else(|| endpoint.strip_prefix("direct://"))
                .map(std::path::PathBuf::from)
            {
                // Return first filesystem endpoint found
                return Some(path);
            }
        }
    }

    // Check prepare.ensure_objects[].base_uri (v0.8.26+)
    if let Some(ref prepare) = config.prepare {
        for ensure in &prepare.ensure_objects {
            if let Some(ref base_uri) = ensure.base_uri {
                if let Some(path) = base_uri
                    .strip_prefix("file://")
                    .or_else(|| base_uri.strip_prefix("direct://"))
                    .map(std::path::PathBuf::from)
                {
                    return Some(path);
                }
            }
        }
    }

    // Check distributed.agents[].target_override (v0.8.26+)
    if let Some(ref distributed) = config.distributed {
        for agent in &distributed.agents {
            if let Some(ref target) = agent.target_override {
                if let Some(fs_path) = target
                    .strip_prefix("file://")
                    .or_else(|| target.strip_prefix("direct://"))
                    .map(std::path::PathBuf::from)
                {
                    return Some(fs_path);
                }
            }

            // Also check distributed.agents[].multi_endpoint.endpoints (v0.8.60+)
            if let Some(ref multi) = agent.multi_endpoint {
                for endpoint in &multi.endpoints {
                    if let Some(path) = endpoint
                        .strip_prefix("file://")
                        .or_else(|| endpoint.strip_prefix("direct://"))
                        .map(std::path::PathBuf::from)
                    {
                        // Return first filesystem endpoint found
                        return Some(path);
                    }
                }
            }
        }
    }

    None
}

#[tonic::async_trait]
impl Agent for AgentSvc {
    async fn ping(&self, _req: Request<Empty>) -> Result<Response<PingReply>, Status> {
        Ok(Response::new(PingReply {
            version: env!("CARGO_PKG_VERSION").to_string(),
            build: sai3_bench::constants::BUILD_ID.to_string(),
            build_label: sai3_bench::constants::BUILD_LABEL.to_string(),
        }))
    }

    async fn pre_flight_validation(
        &self,
        req: Request<PreFlightRequest>,
    ) -> Result<Response<PreFlightResponse>, Status> {
        let PreFlightRequest {
            config_yaml,
            agent_id,
        } = req.into_inner();

        // Its operations would wait for the job that is stopping.
        if gate().is_closed() {
            return Err(Status::failed_precondition(still_stopping()));
        }
        info!("Running pre-flight validation for agent {}", agent_id);

        // Parse the YAML configuration
        let config: sai3_bench::config::Config =
            serde_yaml::from_str(&config_yaml).map_err(|e| {
                error!("Failed to parse YAML config: {}", e);
                Status::invalid_argument(format!("Invalid YAML config: {}", e))
            })?;

        // Reject a job whose op-log path conflicts with this process's op-log session
        // before the probes below touch any storage (read-only check; the session itself
        // is started when the job's START is accepted).
        if let Some(op_log_base) = config
            .op_log_path
            .as_ref()
            .or(self.state.agent_op_log_path.as_ref())
        {
            sai3_bench::oplog_session::check(&staged_op_log_path(op_log_base, &agent_id)).map_err(
                |e| {
                    error!("Pre-flight: op-log session rejected: {:#}", e);
                    Status::failed_precondition(format!("Op-log rejected: {:#}", e))
                },
            )?;
        }

        // Apply credentials forwarded from the controller (v0.8.92+)
        apply_distributed_env(&config);

        // Apply s3dlio optimization settings as environment variables (v0.8.63+)
        // apply_thread_counts must be called FIRST so S3DLIO_RT_THREADS is set
        // before the s3dlio global runtime is lazily initialised (v0.8.92).
        if let Some(ref s3dlio_opt) = config.s3dlio_optimization {
            s3dlio_opt.apply_thread_counts(config.concurrency as usize);
            s3dlio_opt.apply();
            info!("Applied s3dlio optimization configuration from YAML (pre-flight)");
        } else {
            // No s3dlio_optimization block — still auto-derive thread counts from concurrency.
            sai3_bench::config::auto_apply_rt_threads(config.concurrency as usize);
        }

        // In a task of its own: when the controller goes away, this call is dropped, but not what it has begun on the
        // storage. No job is accepted before that has ended.
        let validation = gate().validation();
        let fs_summary = tokio::spawn(async move {
            let _validation = validation;
            validate_targets(&config, &agent_id).await
        })
        .await
        .map_err(|e| Status::internal(format!("Validation crashed: {e}")))??;

        // Convert ValidationSummary to proto response
        let results: Vec<ValidationResult> = fs_summary
            .results
            .iter()
            .map(|r| ValidationResult {
                level: match r.level {
                    sai3_bench::preflight::ResultLevel::Success => ResultLevel::Success as i32,
                    sai3_bench::preflight::ResultLevel::Info => ResultLevel::Info as i32,
                    sai3_bench::preflight::ResultLevel::Warning => ResultLevel::Warning as i32,
                    sai3_bench::preflight::ResultLevel::Error => ResultLevel::Error as i32,
                },
                error_type: match r.error_type {
                    Some(sai3_bench::preflight::ErrorType::Authentication) => {
                        ErrorType::Authentication as i32
                    }
                    Some(sai3_bench::preflight::ErrorType::Permission) => {
                        ErrorType::Permission as i32
                    }
                    Some(sai3_bench::preflight::ErrorType::Network) => ErrorType::Network as i32,
                    Some(sai3_bench::preflight::ErrorType::Configuration) => {
                        ErrorType::Configuration as i32
                    }
                    Some(sai3_bench::preflight::ErrorType::Resource) => ErrorType::Resource as i32,
                    Some(sai3_bench::preflight::ErrorType::System) => ErrorType::System as i32,
                    None => ErrorType::Unknown as i32,
                },
                message: r.message.clone(),
                suggestion: r.suggestion.clone(),
                details: r.details.clone().unwrap_or_default(),
                test_phase: r.test_phase.clone(),
            })
            .collect();

        let passed = !fs_summary.has_errors();

        info!(
            "Pre-flight validation completed: {} errors, {} warnings, {} info",
            fs_summary.error_count(),
            fs_summary.warning_count(),
            fs_summary.info_count()
        );

        Ok(Response::new(PreFlightResponse {
            passed,
            results,
            error_count: fs_summary.error_count() as i32,
            warning_count: fs_summary.warning_count() as i32,
            info_count: fs_summary.info_count() as i32,
        }))
    }

    // v0.8.25: Barrier synchronization RPCs
    async fn report_barrier_ready(
        &self,
        req: Request<BarrierRequest>,
    ) -> Result<Response<BarrierResponse>, Status> {
        let request = req.into_inner();

        info!(
            "Agent {} reporting barrier '{}' readiness",
            request.agent_id, request.barrier_id
        );

        // Process the progress report from the request
        if let Some(progress) = request.progress {
            debug!(
                "Progress: phase={:?}, ops={}, at_barrier={}",
                progress.current_phase, progress.operations_completed, progress.at_barrier
            );
        }

        // v0.8.25: Actual barrier coordination will be implemented when integrated with
        // BarrierManager in controller. For now, acknowledge receipt and allow agent to proceed.
        // The controller's BarrierManager will track all agents and only set proceed=true
        // when the barrier is actually satisfied.
        Ok(Response::new(BarrierResponse {
            proceed: true,
            waiting_agents: vec![],
            failed_agents: vec![],
            next_heartbeat_ms: 30000, // 30s default
        }))
    }

    async fn query_agent_status(
        &self,
        req: Request<AgentQueryRequest>,
    ) -> Result<Response<AgentQueryResponse>, Status> {
        let request = req.into_inner();

        info!(
            "Agent {} status query (reason: {})",
            request.agent_id, request.reason
        );

        // Get current agent state
        let current_state = self.state.get_state().await;
        let agent_id = self
            .state
            .get_agent_id()
            .await
            .unwrap_or_else(|| request.agent_id.clone());

        // Map WorkloadState to WorkloadPhase for reporting
        #[allow(deprecated)] // Still support deprecated states
        let (current_phase, status_message) = match current_state {
            WorkloadState::Idle => (
                WorkloadPhase::PhaseIdle,
                "Agent is idle and ready to accept workload".to_string(),
            ),
            // AtStage: Map based on ready_for_next flag and stage name
            WorkloadState::AtStage {
                ref stage_name,
                ready_for_next,
                ..
            } => {
                if ready_for_next {
                    (
                        WorkloadPhase::PhasePrepareReady, // Generic "ready" phase (waiting at barrier)
                        format!("Stage '{}' complete, waiting at barrier", stage_name),
                    )
                } else {
                    (
                        WorkloadPhase::PhaseExecuting, // Generic "executing" phase
                        format!("Executing stage '{}'", stage_name),
                    )
                }
            }
            /* v0.8.29: LEGACY STATES REMOVED - These match arms are no longer valid
            WorkloadState::Validating => (
                WorkloadPhase::PhaseValidating,
                "Running pre-flight validation".to_string()
            ),
            WorkloadState::PrepareReady => (
                WorkloadPhase::PhasePrepareReady,
                "Validation passed, waiting at prepare barrier".to_string()
            ),
            WorkloadState::Preparing => (
                WorkloadPhase::PhasePreparing,
                "Preparing objects for workload".to_string()
            ),
            WorkloadState::ExecuteReady => (
                WorkloadPhase::PhaseExecuteReady,
                "Prepare complete, waiting at execute barrier".to_string()
            ),
            WorkloadState::Executing => (
                WorkloadPhase::PhaseExecuting,
                "Executing workload".to_string()
            ),
            WorkloadState::CleanupReady => (
                WorkloadPhase::PhaseCleanupReady,
                "Execution complete, waiting at cleanup barrier".to_string()
            ),
            WorkloadState::Cleaning => (
                WorkloadPhase::PhaseCleaning,
                "Cleaning up objects".to_string()
            ),
            */
            WorkloadState::Completed => (
                WorkloadPhase::PhaseCompleted,
                "All phases completed successfully".to_string(),
            ),
            WorkloadState::Failed => (
                WorkloadPhase::PhaseFailed,
                self.state
                    .error_message
                    .lock()
                    .await
                    .clone()
                    .unwrap_or_else(|| "Agent in failed state".to_string()),
            ),
            WorkloadState::Aborting => (
                WorkloadPhase::PhaseAborting,
                "Aborting workload".to_string(),
            ),
            /* v0.8.29: LEGACY STATES REMOVED
            // Legacy states
            WorkloadState::Ready => (
                WorkloadPhase::PhasePrepareReady,
                "Ready to start (legacy state)".to_string()
            ),
            WorkloadState::Running => (
                WorkloadPhase::PhaseExecuting,
                "Running workload (legacy state)".to_string()
            ),
            */
        };

        // Get progress from LiveStatsTracker if available
        let tracker = self.state.tracker.lock().await;
        let (operations_completed, objects_created, bytes_written) =
            if let Some(t) = tracker.as_ref() {
                let stats = t.snapshot();
                (
                    stats.get_ops + stats.put_ops + stats.meta_ops,
                    stats.prepare_objects_created,
                    stats.get_bytes + stats.put_bytes,
                )
            } else {
                (0, 0, 0)
            };
        drop(tracker); // Release lock

        Ok(Response::new(AgentQueryResponse {
            current_progress: Some(PhaseProgress {
                agent_id: agent_id.clone(),
                current_phase: current_phase as i32,
                phase_start_time_ms: 0, // Not tracked - use heartbeat_time_ms
                heartbeat_time_ms: chrono::Utc::now().timestamp_millis() as u64,
                objects_created,
                objects_total: 0, // Not available in LiveStatsTracker (stage-based tracking)
                current_operation: status_message.clone(),
                bytes_written,
                errors_encountered: 0, // Not tracked - LiveStatsTracker has no error counters
                operations_completed,
                current_throughput: 0.0, // Not calculated - use ops/bytes for throughput calc
                phase_elapsed_ms: 0,     // Not tracked - use stage_elapsed_s from LiveStatsSnapshot
                objects_deleted: 0,      // Not tracked - cleanup uses LIST results
                objects_remaining: 0,
                is_stuck: false, // Not implemented - no stuck detection logic
                stuck_reason: String::new(),
                progress_rate: 0.0, // Not calculated - derive from operations_completed
                phase_completed: matches!(current_state, WorkloadState::Completed),
                // v0.8.29: Detect barrier state from AtStage { ready_for_next: true }
                at_barrier: matches!(
                    current_state,
                    WorkloadState::AtStage {
                        ready_for_next: true,
                        ..
                    }
                ),
            }),
            is_alive: true,
            status_message,
        }))
    }

    async fn run_get(&self, req: Request<RunGetRequest>) -> Result<Response<OpSummary>, Status> {
        let RunGetRequest {
            uri,
            jobs,
            gcs_rapid_mode,
            gcs_channel_count,
            enable_range_downloads,
            range_threshold_mb,
            gcs_write_chunk_size_bytes,
            gcs_project,
        } = req.into_inner();

        apply_request_tuning(
            gcs_rapid_mode,
            gcs_channel_count,
            Some(enable_range_downloads),
            Some(range_threshold_mb),
            Some(gcs_write_chunk_size_bytes),
            &gcs_project,
        );

        // Parse URI to extract base and pattern
        // For S3: s3://bucket/prefix/pattern
        // For other backends: backend://path/pattern
        let (base_uri, pattern) = if let Some(last_slash) = uri.rfind('/') {
            let base = &uri[..=last_slash];
            let pat = &uri[last_slash + 1..];
            (base, pat)
        } else {
            return Err(Status::invalid_argument("Invalid URI format"));
        };

        // Expand keys: supports exact key, prefix, or glob '*'
        let full_uris = if pattern.contains('*') {
            // Glob pattern - list directory and filter
            let keys = list_keys_for_uri(&uri).await.map_err(to_status)?;
            keys.into_iter()
                .filter(|k| glob_match(pattern, k))
                .map(|k| format!("{}{}", base_uri, k))
                .collect::<Vec<_>>()
        } else if pattern.is_empty() {
            // List all in directory
            let keys = list_keys_for_uri(base_uri).await.map_err(to_status)?;
            keys.into_iter()
                .map(|k| format!("{}{}", base_uri, k))
                .collect::<Vec<_>>()
        } else {
            // Exact key
            vec![uri.clone()]
        };

        if full_uris.is_empty() {
            return Err(Status::invalid_argument("No objects match given URI"));
        }

        let started = Instant::now();
        let sem = Arc::new(Semaphore::new(jobs as usize));
        let mut futs = FuturesUnordered::new();

        for full_uri in full_uris {
            let sem2 = sem.clone();
            futs.push(tokio::spawn(async move {
                let _p = sem2.acquire_owned().await.unwrap();
                // Use ObjectStore pattern with full URI
                let store = store_for_uri(&full_uri).map_err(|e| anyhow::anyhow!(e))?;
                let bytes = store.get(&full_uri).await?;
                Ok::<usize, anyhow::Error>(bytes.len())
            }));
        }

        let mut total = 0usize;
        while let Some(join_res) = futs.next().await {
            let inner = join_res.map_err(to_status)?.map_err(to_status)?;
            total += inner;
        }
        let secs = started.elapsed().as_secs_f64();
        Ok(Response::new(OpSummary {
            total_bytes: total as u64,
            seconds: secs,
            notes: String::new(),
        }))
    }

    async fn run_put(&self, req: Request<RunPutRequest>) -> Result<Response<OpSummary>, Status> {
        let RunPutRequest {
            bucket,
            prefix,
            object_size,
            objects,
            concurrency,
            gcs_rapid_mode,
            gcs_channel_count,
            gcs_write_chunk_size_bytes,
            gcs_project,
        } = req.into_inner();

        apply_request_tuning(
            gcs_rapid_mode,
            gcs_channel_count,
            None,
            None,
            Some(gcs_write_chunk_size_bytes),
            &gcs_project,
        );

        // Build base URI from bucket (assume s3:// for backward compatibility)
        let base_uri = if bucket.starts_with("s3://")
            || bucket.starts_with("file://")
            || bucket.starts_with("az://")
            || bucket.starts_with("gs://")
        {
            bucket.clone()
        } else {
            format!("s3://{}", bucket)
        };

        let keys: Vec<String> = (0..objects as usize)
            .map(|i| format!("{}{}obj_{}", base_uri, prefix, i))
            .collect();
        // Generate zero-filled data for all objects
        // Convert to Bytes for zero-copy semantics
        let data = bytes::Bytes::from(vec![0u8; object_size as usize]);

        let started = Instant::now();
        let sem = Arc::new(Semaphore::new(concurrency as usize));
        let mut futs = FuturesUnordered::new();

        for full_uri in keys {
            let d = data.clone(); // Clone is cheap: Bytes is Arc-like
            let sem2 = sem.clone();
            futs.push(tokio::spawn(async move {
                let _p = sem2.acquire_owned().await.unwrap();
                // Use ObjectStore pattern with full URI
                let store = store_for_uri(&full_uri).map_err(|e| anyhow::anyhow!(e))?;
                store.put(&full_uri, d).await?; // Zero-copy: Bytes passed directly
                Ok::<(), anyhow::Error>(())
            }));
        }

        while let Some(join_res) = futs.next().await {
            join_res.map_err(to_status)?.map_err(to_status)?;
        }
        let secs = started.elapsed().as_secs_f64();
        Ok(Response::new(OpSummary {
            total_bytes: object_size * objects as u64,
            seconds: secs,
            notes: String::new(),
        }))
    }

    async fn run_workload(
        &self,
        req: Request<RunWorkloadRequest>,
    ) -> Result<Response<WorkloadSummary>, Status> {
        info!("Received run_workload request");
        let _give_back = sai3_bench::allocator::GiveBackAtEnd;

        let RunWorkloadRequest {
            config_yaml,
            agent_id,
            path_prefix,
            start_timestamp_ns,
            shared_storage,
            agent_index,
            num_agents,
        } = req.into_inner();

        debug!(
            "Agent ID: {}, Path prefix: {}, Shared storage: {}",
            agent_id, path_prefix, shared_storage
        );
        debug!("Agent index: {}/{}", agent_index, num_agents);
        debug!("Config YAML: {} bytes", config_yaml.len());

        // CRITICAL: Initialize RNG seed for THIS RUN to ensure unique data generation
        // This combines agent_id + PID + current nanosecond timestamp
        // Each successive run will get a different timestamp = different data
        sai3_bench::data_gen_pool::set_global_rng_seed(Some(&agent_id));

        // Print hardware detection info (helps diagnose performance issues)
        sai3_bench::data_gen_pool::print_hardware_info();

        // Parse the YAML configuration
        let mut config: sai3_bench::config::Config =
            serde_yaml::from_str(&config_yaml).map_err(|e| {
                error!("Failed to parse YAML config: {}", e);
                Status::invalid_argument(format!("Invalid YAML config: {}", e))
            })?;

        // Apply credentials forwarded from the controller (v0.8.92+)
        apply_distributed_env(&config);

        // Apply s3dlio optimization settings as environment variables (v0.8.63+)
        // apply_thread_counts must be called FIRST so S3DLIO_RT_THREADS is set
        // before the s3dlio global runtime is lazily initialised (v0.8.92).
        if let Some(ref s3dlio_opt) = config.s3dlio_optimization {
            s3dlio_opt.apply_thread_counts(config.concurrency as usize);
            s3dlio_opt.apply();
            info!("Applied s3dlio optimization configuration from YAML (prepare)");
        } else {
            sai3_bench::config::auto_apply_rt_threads(config.concurrency as usize);
        }
        // GCS smart defaults: auto channel count + optional concurrency scaling (v0.9.65+)
        config.apply_gcs_defaults();

        debug!("YAML config parsed successfully");
        debug!(
            "Config has multi_endpoint: {}",
            config.multi_endpoint.is_some()
        );
        if let Some(ref me) = config.multi_endpoint {
            debug!(
                "Multi-endpoint config: {} endpoints, strategy: {}",
                me.endpoints.len(),
                me.strategy
            );
        }

        // Apply agent-specific path prefix for isolation
        config
            .apply_agent_prefix(&agent_id, &path_prefix, shared_storage)
            .map_err(|e| {
                error!("Failed to apply path prefix: {}", e);
                Status::internal(format!("Failed to apply path prefix: {}", e))
            })?;

        debug!(
            "Agent-specific path prefix applied (shared_storage={})",
            shared_storage
        );

        debug!("Path prefix applied successfully");

        // Reject a start time too far in the future BEFORE the op-log session is started: a
        // rejected request must not claim the process-wide session for its path.
        let start_time =
            std::time::UNIX_EPOCH + std::time::Duration::from_nanos(start_timestamp_ns as u64);
        if let Ok(wait_duration) = start_time.duration_since(std::time::SystemTime::now()) {
            if wait_duration > std::time::Duration::from_secs(60) {
                error!("Start time is too far in the future: {:?}", wait_duration);
                return Err(Status::invalid_argument(
                    "Start time is too far in the future (>60s)",
                ));
            }
        }

        // Op-log session (one per agent PROCESS, see `sai3_bench::oplog_session`).
        // Priority: config YAML op_log_path > agent CLI --op-log > None. Started before
        // ANY storage work (prepare included) and rejected here, before that work, if it
        // conflicts with the session already active in this process. The session is
        // finalized once at agent shutdown, never per run.
        let final_op_log_path = config
            .op_log_path
            .as_ref()
            .or(self.state.agent_op_log_path.as_ref());

        if let Some(op_log_base) = final_op_log_path {
            let op_log_path = unary_op_log_path(op_log_base, &agent_id);
            info!(
                "Starting/continuing s3dlio operation logger session: {}",
                op_log_path.display()
            );
            sai3_bench::oplog_session::begin(&op_log_path).map_err(|e| {
                error!("Failed to start operation logger: {:#}", e);
                Status::failed_precondition(format!("Failed to start operation logger: {:#}", e))
            })?;
        }

        // Wait until coordinated start time
        if let Ok(wait_duration) = start_time.duration_since(std::time::SystemTime::now()) {
            debug!("Waiting {:?} until coordinated start", wait_duration);
            tokio::time::sleep(wait_duration).await;
        }
        // If start_time is in the past, start immediately

        info!("Starting workload execution for agent {}", agent_id);

        // v0.8.7: Detect cleanup-only mode (checks cleanup_only flag)
        let is_cleanup_only = config
            .prepare
            .as_ref()
            .map(|p| p.cleanup_only.unwrap_or(false))
            .unwrap_or(false);

        // Execute prepare phase or generate cleanup list
        let (prepared_objects, tree_manifest) = if is_cleanup_only {
            // Cleanup-only mode: Generate list of objects to clean up
            if let Some(ref prepare_config) = config.prepare {
                if prepare_config.skip_verification {
                    // Generate from config without listing
                    info!("Cleanup-only mode (skip_verification=true): Generating object list from config");
                    let objects = sai3_bench::workload::generate_cleanup_objects(
                        prepare_config,
                        agent_index as usize,
                        num_agents as usize,
                    )
                    .map_err(|e| {
                        error!("Failed to generate cleanup objects: {:#}", e);
                        Status::internal(format!("Failed to generate cleanup objects: {:#}", e))
                    })?;
                    info!("Generated {} objects for cleanup", objects.len());
                    (objects, None)
                } else {
                    // List existing objects WITHOUT creating any (use new list_existing_objects function)
                    info!("Cleanup-only mode (skip_verification=false): Listing existing objects only");
                    if num_agents > 1 {
                        warn!("Note: In shared storage mode with {} agents, each will list ALL objects then filter to their subset.", num_agents);
                        warn!("For large datasets (>10k files), strongly recommend skip_verification=true to avoid listing overhead.");
                    }

                    sai3_bench::cleanup::list_existing_objects(
                        prepare_config,
                        agent_index as usize,
                        num_agents as usize,
                    )
                    .await
                    .map_err(|e| {
                        error!("Failed to list objects: {}", e);
                        Status::internal(format!("Failed to list objects: {}", e))
                    })?
                }
            } else {
                (Vec::new(), None)
            }
        } else if let Some(ref prepare_config) = config.prepare {
            // Normal mode: Execute prepare phase
            debug!("Executing prepare phase");

            // v0.8.22: Create multi-endpoint cache for prepare phase statistics
            use std::collections::HashMap;
            use std::sync::{Arc, Mutex};
            let prepare_multi_ep_cache: sai3_bench::workload::MultiEndpointCache =
                Arc::new(Mutex::new(HashMap::new()));

            debug!(
                "Prepare phase: config.multi_endpoint.is_some() = {}",
                config.multi_endpoint.is_some()
            );
            if let Some(ref me) = config.multi_endpoint {
                debug!(
                    "Prepare phase: multi_endpoint has {} endpoints",
                    me.endpoints.len()
                );
            }

            let (prepared, manifest, prepare_metrics) = sai3_bench::workload::prepare_objects(
                prepare_config,
                Some(&config.workload),
                None, // live_stats_tracker - not available in run_workload RPC (deprecated)
                config.multi_endpoint.as_ref(), // v0.8.22: pass multi-endpoint config
                &prepare_multi_ep_cache, // v0.8.22: pass multi-endpoint cache for stats
                config.concurrency,
                agent_index as usize,
                num_agents as usize,
                shared_storage, // v0.8.24: Only filter by agent_id in shared storage mode
                None, // v0.8.60: No results_dir in deprecated run_workload RPC (cache disabled)
                None, // v0.8.60: No config for cache hash (cache disabled)
            )
            .await
            .map_err(|e| {
                error!("Prepare phase failed: {:#}", e);
                Status::internal(format!("Prepare phase failed: {:#}", e))
            })?;
            info!(
                "Prepared {} objects ({} created, {} existed) in {:.2}s",
                prepared.len(),
                prepare_metrics.objects_created,
                prepare_metrics.objects_existed,
                prepare_metrics.wall_seconds
            );

            // Print prepare performance summary
            if prepare_metrics.put.ops > 0 {
                let put_ops_s = prepare_metrics.put.ops as f64 / prepare_metrics.wall_seconds;
                let put_mib_s =
                    (prepare_metrics.put.bytes as f64 / 1_048_576.0) / prepare_metrics.wall_seconds;

                info!("Prepare Performance:");
                info!(
                    "  Total ops: {} ({:.2} ops/s)",
                    prepare_metrics.put.ops, put_ops_s
                );
                info!(
                    "  Total bytes: {} ({:.2} MiB)",
                    prepare_metrics.put.bytes,
                    prepare_metrics.put.bytes as f64 / 1_048_576.0
                );
                info!("  Throughput: {:.2} MiB/s", put_mib_s);
                info!(
                    "  Latency: mean={:.2}ms, p50={:.2}ms, p95={:.2}ms, p99={:.2}ms",
                    prepare_metrics.put.mean_us as f64 / 1000.0,
                    prepare_metrics.put.p50_us as f64 / 1000.0,
                    prepare_metrics.put.p95_us as f64 / 1000.0,
                    prepare_metrics.put.p99_us as f64 / 1000.0
                );
            }

            if prepare_metrics.mkdir_count > 0 {
                info!(
                    "  MKDIR: {} directories created",
                    prepare_metrics.mkdir_count
                );
            }

            // Export prepare metrics to TSV if any operations were performed
            if prepare_metrics.put.ops > 0 {
                use sai3_bench::tsv_export::TsvExporter;
                let results_dir = std::path::Path::new("./sai3-agent-results");
                std::fs::create_dir_all(results_dir).ok();
                let prepare_tsv_path = results_dir.join("prepare_results.tsv");
                let exporter = TsvExporter::with_path(&prepare_tsv_path).map_err(|e| {
                    Status::internal(format!("Failed to create prepare TSV exporter: {}", e))
                })?;
                exporter
                    .export_prepare_metrics(&prepare_metrics)
                    .map_err(|e| {
                        Status::internal(format!("Failed to export prepare metrics: {}", e))
                    })?;
                info!(
                    "Prepare metrics exported to: {}",
                    prepare_tsv_path.display()
                );
            }
            prepare_metrics.check_some_success().map_err(|e| {
                error!("Prepare phase failed: {:#}", e);
                Status::internal(format!("Prepare phase failed: {:#}", e))
            })?;

            // Use configurable delay from YAML (only if objects were created)
            if prepared.iter().any(|p| p.created) && prepare_config.post_prepare_delay > 0 {
                let delay_secs = prepare_config.post_prepare_delay;
                info!(
                    "Waiting {}s for object propagation (configured delay)...",
                    delay_secs
                );
                tokio::time::sleep(tokio::time::Duration::from_secs(delay_secs)).await;
            }

            (prepared, manifest)
        } else {
            debug!("No prepare phase configured");
            (Vec::new(), None)
        };

        // Execute the workload using existing workload::run function
        // In cleanup-only mode, run cleanup AS the workload
        let is_cleanup_only = config
            .prepare
            .as_ref()
            .map(|p| p.cleanup_only.unwrap_or(false))
            .unwrap_or(false);

        let summary = if is_cleanup_only {
            info!("Cleanup-only mode: Running cleanup as workload");

            // Get tracker for stats reporting
            let tracker = self.state.get_tracker().await;
            let start_time = std::time::Instant::now();

            // Get cleanup mode from config
            let cleanup_mode = config
                .prepare
                .as_ref()
                .map(|p| p.cleanup_mode)
                .unwrap_or(sai3_bench::config::CleanupMode::Tolerant);

            // v0.8.9: Set stage to CLEANUP for proper progress display
            if let Some(ref t) = tracker {
                use sai3_bench::live_stats::WorkloadStage;
                t.set_stage(WorkloadStage::Cleanup, prepared_objects.len() as u64);
            }

            // Run cleanup with stats tracking
            sai3_bench::cleanup::cleanup_prepared_objects(
                &prepared_objects,
                tree_manifest.as_ref(),
                agent_index as usize,
                num_agents as usize,
                cleanup_mode,
                tracker.clone(),
            )
            .await
            .map_err(|e| {
                error!("Cleanup execution failed: {:#}", e);
                Status::internal(format!("Cleanup execution failed: {:#}", e))
            })?;

            // Generate summary from tracker stats
            if let Some(t) = tracker {
                let snapshot = t.snapshot();
                let elapsed = start_time.elapsed().as_secs_f64();

                sai3_bench::workload::Summary {
                    wall_seconds: elapsed,
                    total_ops: snapshot.meta_ops,
                    total_bytes: 0, // DELETE operations don't transfer bytes
                    p50_us: 0,
                    p95_us: 0,
                    p99_us: 0,
                    get: Default::default(),
                    put: Default::default(),
                    meta: sai3_bench::workload::OpAgg {
                        ops: snapshot.meta_ops,
                        bytes: 0,
                        mean_us: snapshot.meta_mean_us,
                        p50_us: 0,
                        p95_us: 0,
                        p99_us: 0,
                    },
                    get_bins: Default::default(),
                    put_bins: Default::default(),
                    meta_bins: Default::default(),
                    get_hists: Default::default(),
                    put_hists: Default::default(),
                    put_hists_setup: Default::default(),
                    put_hists_io: Default::default(),
                    meta_hists: Default::default(),
                    total_errors: 0,
                    error_rate: 0.0,
                    endpoint_stats: None,
                    direct_transfers: Default::default(),
                    last_error: None,
                }
            } else {
                // No tracker - return empty summary
                sai3_bench::workload::Summary {
                    wall_seconds: start_time.elapsed().as_secs_f64(),
                    total_ops: 0,
                    total_bytes: 0,
                    p50_us: 0,
                    p95_us: 0,
                    p99_us: 0,
                    get: Default::default(),
                    put: Default::default(),
                    meta: Default::default(),
                    get_bins: Default::default(),
                    put_bins: Default::default(),
                    meta_bins: Default::default(),
                    get_hists: Default::default(),
                    put_hists: Default::default(),
                    put_hists_setup: Default::default(),
                    put_hists_io: Default::default(),
                    meta_hists: Default::default(),
                    total_errors: 0,
                    error_rate: 0.0,
                    endpoint_stats: None,
                    direct_transfers: Default::default(),
                    last_error: None,
                }
            }
        } else {
            // v0.8.9: Set stage to WORKLOAD for proper progress display
            if let Some(ref t) = config.live_stats_tracker {
                use sai3_bench::live_stats::WorkloadStage;
                t.set_stage(WorkloadStage::Workload, 0); // 0 = time-based, not count-based
            }

            sai3_bench::workload::run(&config, tree_manifest.clone())
                .await
                .map_err(|e| {
                    error!("Workload execution failed: {:#}", e);
                    Status::internal(format!("Workload execution failed: {:#}", e))
                })?
        };

        // The op-log session stays active: it spans stages and jobs and is finalized once,
        // at agent shutdown (see `async_main`).

        // v0.8.7: Execute cleanup phase if configured (skip if cleanup-only since we already did it)
        if !is_cleanup_only {
            if let Some(ref prepare_config) = config.prepare {
                if prepare_config.cleanup {
                    let cleanup_mode = prepare_config.cleanup_mode;
                    info!(
                        "Starting cleanup phase (agent {}/{}, mode: {:?})",
                        agent_index, num_agents, cleanup_mode
                    );

                    // Get tracker for live stats reporting during cleanup
                    let tracker = self.state.get_tracker().await;

                    // v0.8.9: Set stage to CLEANUP for proper progress display
                    if let Some(ref t) = tracker {
                        use sai3_bench::live_stats::WorkloadStage;
                        t.set_stage(WorkloadStage::Cleanup, prepared_objects.len() as u64);
                    }

                    if let Err(e) = sai3_bench::cleanup::cleanup_prepared_objects(
                        &prepared_objects,
                        tree_manifest.as_ref(),
                        agent_index as usize,
                        num_agents as usize,
                        cleanup_mode,
                        tracker,
                    )
                    .await
                    {
                        error!("Cleanup phase failed for agent {}: {:#}", agent_id, e);
                    } else {
                        info!("Cleanup phase completed for agent {}", agent_id);
                    }
                }
            }
        }

        info!("Workload completed successfully for agent {}", agent_id);
        debug!(
            "Summary: {} ops, {} bytes, {:.2}s",
            summary.total_ops, summary.total_bytes, summary.wall_seconds
        );

        // v0.7.5: Convert Summary to WorkloadSummary protobuf using helper
        // Pass oplog path to summary (for protobuf field population)
        let op_log_path_str = final_op_log_path.map(|p| p.display().to_string());
        let proto_summary =
            summary_to_proto(&agent_id, &config_yaml, &summary, op_log_path_str).await?;
        Ok(Response::new(proto_summary))
    }

    // v0.8.4: Bidirectional streaming type (used by execute_workload)
    // Note: RunWorkloadWithLiveStatsStream type kept for proto compatibility but implementation removed
    type RunWorkloadWithLiveStatsStream =
        std::pin::Pin<Box<dyn tokio_stream::Stream<Item = Result<LiveStats, Status>> + Send>>;
    type ExecuteWorkloadStream =
        std::pin::Pin<Box<dyn tokio_stream::Stream<Item = Result<LiveStats, Status>> + Send>>;

    // DEPRECATED: Legacy unidirectional streaming RPC removed in v0.8.11
    // Use execute_workload() bidirectional streaming instead for proper abort handling
    async fn run_workload_with_live_stats(
        &self,
        _req: Request<RunWorkloadRequest>,
    ) -> Result<Response<Self::RunWorkloadWithLiveStatsStream>, Status> {
        Err(Status::unimplemented(
            "run_workload_with_live_stats is deprecated. Use execute_workload() bidirectional streaming instead."
        ))
    }

    // v0.7.12: Abort ongoing workload (controller failure, user interrupt, etc.)
    async fn abort_workload(&self, _req: Request<Empty>) -> Result<Response<Empty>, Status> {
        match self.state.stop_job(None, "abort call").await {
            Some(job) => warn!("⚠️  Abort call: job {} is stopping", job),
            None => info!("Abort call, but no job is running"),
        }
        Ok(Response::new(Empty {}))
    }

    // v0.8.4: Bidirectional streaming RPC for robust control and stats
    //
    // Two-channel architecture (one stream, two logical channels, two independent tasks):
    //
    // 1. Control Reader Task (this function): Processes ControlMessage from controller
    //    - START: Validate config, spawn workload, signal stats writer
    //    - PING: Keepalive to prevent false timeout
    //    - ABORT: Cancel workload immediately
    //    - ACKNOWLEDGE: Controller confirms receipt of our message
    //
    // 2. Stats Writer Task (spawned here): Sends LiveStats to controller
    //    - READY: Validation passed, agent waiting for START
    //    - RUNNING: Progress stats every 1s (with sequence numbers)
    //    - COMPLETED: Final summary with results
    //
    // Key benefits over RunWorkloadWithLiveStats:
    // - No blocking during coordinated start (explicit START command)
    // - Independent buffers prevent gRPC backpressure from blocking control
    // - Control channel always available for PING/ABORT even during stats congestion
    // - Sequence numbers enable gap detection and acknowledgment
    async fn execute_workload(
        &self,
        req: Request<tonic::Streaming<ControlMessage>>,
    ) -> Result<Response<Self::ExecuteWorkloadStream>, Status> {
        info!("Received execute_workload request (bidirectional streaming mode)");

        let mut control_stream = req.into_inner();

        // Channel for stats writer to send LiveStats
        let (tx_stats, rx_stats) = tokio::sync::mpsc::channel::<LiveStats>(32);

        // Channel to signal workload completion (for stats writer)
        let (tx_done, mut rx_done) =
            tokio::sync::mpsc::channel::<Result<sai3_bench::workload::Summary, String>>(1);

        // Channel to send prepare metrics from workload task to stats writer
        let (tx_prepare, mut rx_prepare) =
            tokio::sync::mpsc::channel::<sai3_bench::workload::PrepareMetrics>(1);

        // The control reader hands the job's tracker to the stats writer once it has accepted
        // the job (dropping the sender tells the writer that no job was accepted).
        let (tx_start, rx_start) =
            tokio::sync::oneshot::channel::<(u64, Arc<sai3_bench::live_stats::LiveStatsTracker>)>();
        let mut tx_start = Some(tx_start);

        // Clone state for use in tasks
        let agent_state = self.state.clone();
        let agent_op_log_path = self.state.agent_op_log_path.clone();

        // Spawn stats writer task (sends LiveStats to controller)
        // Task runs independently and exits when rx_done receives completion or channel closes
        {
            let tx_stats = tx_stats.clone();
            let agent_state = agent_state.clone();

            tokio::spawn(async move {
                // READY is sequence 0 (sent by the control reader when it accepts the job).
                let mut sequence: i64 = 1;

                // Wait until the control reader has accepted a job and hands over this job's
                // tracker. The wait ends when the controller goes away or when the control
                // reader ends without accepting a job (it has then reported the reason to the
                // controller itself, and drops `tx_start`). It never depends on the agent
                // being seen in a particular state, so it cannot miss a fast stage.
                let (job, tracker) = tokio::select! {
                    started = rx_start => match started {
                        Ok(started) => started,
                        Err(_) => {
                            debug!("Stats writer: no job was accepted on this stream, exiting");
                            return;
                        }
                    },
                    _ = tx_stats.closed() => {
                        debug!("Stats writer: stream closed before a job was accepted, exiting");
                        return;
                    }
                };

                // Get agent_id from state (stored during validation)
                let agent_id = agent_state
                    .get_agent_id()
                    .await
                    .unwrap_or_else(|| "unknown".to_string());

                // Initialize CPU monitor
                let mut cpu_monitor = CpuMonitor::new();

                // v0.8.10: Progress bar display on agent
                use indicatif::{ProgressBar, ProgressStyle};

                // Create progress bars (recreated when stage changes)
                let mut prepare_pb: Option<ProgressBar> = None;
                let mut workload_pb: Option<ProgressBar> = None;
                let mut last_prepare_total: u64 = 0;

                // Send RUNNING stats every 1 second until completion
                // v0.8.61: Use MissedTickBehavior::Burst to ensure stats are sent every second
                // even if progress bar updates (blocking terminal I/O) cause delays.
                // This matches controller's perf_log timer behavior and ensures accurate time-series.
                let mut interval = tokio::time::interval(tokio::time::Duration::from_secs(1));
                interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Burst);
                interval.tick().await; // First tick is immediate, consume it

                // Track prepare phase metrics
                let mut prepare_proto: Option<PrepareSummary> = None;

                loop {
                    tokio::select! {
                        // Check for prepare metrics from workload task
                        Some(prepare_metrics) = rx_prepare.recv() => {
                            info!("Stats writer: Received prepare metrics");
                            // Convert to PrepareSummary proto (reuse existing conversion logic)
                            prepare_proto = prepare_metrics_to_proto(&agent_id, &prepare_metrics).await.ok();
                        }

                        // Check for workload completion
                        result = rx_done.recv() => {
                            match result {
                                Some(Ok(summary)) => {
                                    info!("Stats writer: Workload completed successfully");

                                    // v0.8.10: Clean up progress bars
                                    if let Some(pb) = prepare_pb.take() {
                                        pb.finish_and_clear();
                                    }
                                    if let Some(pb) = workload_pb.take() {
                                        pb.finish_with_message(format!("[{}] workload complete", agent_id));
                                    }

                                    // Get config_yaml and op_log_path from state
                                    let config_yaml = agent_state.get_config_yaml().await.unwrap_or_default();
                                    let op_log_path = agent_state.get_op_log_path().await;

                                    // Convert to proto
                                    let proto_summary = summary_to_proto(&agent_id, &config_yaml, &summary, op_log_path)
                                        .await
                                        .ok();

                                    // Get final snapshot and CPU stats
                                    let snapshot = tracker.snapshot();
                                    let cpu_util = cpu_monitor.sample()
                                        .ok()
                                        .flatten()
                                        .unwrap_or(CpuUtilization {
                                            user_percent: 0.0,
                                            system_percent: 0.0,
                                            iowait_percent: 0.0,
                                            total_percent: 0.0,
                                        });

                                    // v0.8.7: For fast-completing workloads (counted workloads like cleanup),
                                    // continue sending stats updates for minimum duration to give controller
                                    // time to process and display results properly.
                                    //
                                    // Protocol: Agents send cumulative stats every 1s. Controller calculates
                                    // deltas for display. When workload completes quickly, agent continues
                                    // sending same final values for up to 10 seconds, then sends COMPLETED.
                                    let elapsed_secs = snapshot.elapsed_secs();
                                    const MIN_STATS_DURATION_SECS: f64 = 3.0;  // Send stats for at least 3 seconds

                                    if elapsed_secs < MIN_STATS_DURATION_SECS {
                                        let remaining_secs = MIN_STATS_DURATION_SECS - elapsed_secs;
                                        let remaining_intervals = (remaining_secs.ceil() as u64).max(1);

                                        info!("Stats writer: Workload completed in {:.2}s, continuing stats for {} more intervals",
                                              elapsed_secs, remaining_intervals);

                                        // Send RUNNING stats with final values for remaining intervals
                                        for i in 0..remaining_intervals {
                                            sequence += 1;
                                            let running_msg = LiveStats {
                                                agent_id: agent_id.clone(),
                                                timestamp_s: snapshot.timestamp_secs() as f64,
                                                get_ops: snapshot.get_ops,
                                                get_bytes: snapshot.get_bytes,
                                                get_mean_us: snapshot.get_mean_us as f64,
                                                get_p50_us: snapshot.get_p50_us as f64,
                                                get_p90_us: snapshot.get_p90_us as f64,
                                                get_p95_us: snapshot.get_p95_us as f64,
                                                get_p99_us: snapshot.get_p99_us as f64,
                                                put_ops: snapshot.put_ops,
                                                put_bytes: snapshot.put_bytes,
                                                put_mean_us: snapshot.put_mean_us as f64,
                                                put_p50_us: snapshot.put_p50_us as f64,
                                                put_p90_us: snapshot.put_p90_us as f64,
                                                put_p95_us: snapshot.put_p95_us as f64,
                                                put_p99_us: snapshot.put_p99_us as f64,
                                                meta_ops: snapshot.meta_ops,
                                                meta_mean_us: snapshot.meta_mean_us as f64,
                                                meta_p50_us: snapshot.meta_p50_us as f64,
                                                meta_p90_us: snapshot.meta_p90_us as f64,
                                                meta_p99_us: snapshot.meta_p99_us as f64,
                                                elapsed_s: elapsed_secs + (i as f64 + 1.0),  // Increment elapsed time
                                                completed: false,  // Still sending updates
                                                final_summary: None,
                                                status: 2,  // RUNNING
                                                error_message: String::new(),
                                                in_prepare_phase: false,
                                                prepare_objects_created: 0,
                                                prepare_objects_total: 0,
                                                prepare_summary: prepare_proto.clone(),
                                                cpu_user_percent: cpu_util.user_percent,
                                                cpu_system_percent: cpu_util.system_percent,
                                                cpu_iowait_percent: cpu_util.iowait_percent,
                                                cpu_total_percent: cpu_util.total_percent,
                                                agent_timestamp_ns: 0,
                                                sequence,
                                                // v0.8.9: Stage tracking from snapshot
                                                current_stage: snapshot.current_stage.to_proto_i32(),
                                                stage_name: snapshot.stage_name.clone(),
                                                stage_progress_current: snapshot.stage_progress_current,
                                                stage_progress_total: snapshot.stage_progress_total,
                                                stage_elapsed_s: snapshot.stage_elapsed_s,
                                                // v0.8.14: Concurrency from snapshot
                                                concurrency: snapshot.concurrency,
                                                // v0.8.26: Barrier coordination
                                                at_barrier: false,
                                                barrier_name: String::new(),
                                                barrier_sequence: 0,
                                                stage_summary: None,
                                                engine_replay: Vec::new(),
                                                ops_completed: 0, ops_in_flight: 0, ops_left_over: 0,
                                            };

                                            if tx_stats.send(running_msg).await.is_err() {
                                                error!("Stats writer: Failed to send running stats (interval {})", i);
                                                break;
                                            }

                                            // Wait 1 second before next update (except last iteration)
                                            if i < remaining_intervals - 1 {
                                                tokio::time::sleep(tokio::time::Duration::from_secs(1)).await;
                                            }
                                        }
                                    }

                                    // Now send COMPLETED message
                                    sequence += 1;

                                    // v0.8.14: Mark completion sent BEFORE sending message
                                    // This allows control reader to recognize normal disconnect
                                    agent_state.mark_completion_sent().await;

                                    let completed_msg = LiveStats {
                                        agent_id: agent_id.clone(),
                                        timestamp_s: snapshot.timestamp_secs() as f64,
                                        get_ops: snapshot.get_ops,
                                        get_bytes: snapshot.get_bytes,
                                        get_mean_us: snapshot.get_mean_us as f64,
                                        get_p50_us: snapshot.get_p50_us as f64,
                                        get_p90_us: snapshot.get_p90_us as f64,
                                        get_p95_us: snapshot.get_p95_us as f64,
                                        get_p99_us: snapshot.get_p99_us as f64,
                                        put_ops: snapshot.put_ops,
                                        put_bytes: snapshot.put_bytes,
                                        put_mean_us: snapshot.put_mean_us as f64,
                                        put_p50_us: snapshot.put_p50_us as f64,
                                        put_p90_us: snapshot.put_p90_us as f64,
                                        put_p95_us: snapshot.put_p95_us as f64,
                                        put_p99_us: snapshot.put_p99_us as f64,
                                        meta_ops: snapshot.meta_ops,
                                        meta_mean_us: snapshot.meta_mean_us as f64,
                                        meta_p50_us: snapshot.meta_p50_us as f64,
                                        meta_p90_us: snapshot.meta_p90_us as f64,
                                        meta_p99_us: snapshot.meta_p99_us as f64,
                                        elapsed_s: snapshot.elapsed_secs().max(MIN_STATS_DURATION_SECS),
                                        completed: true,
                                        final_summary: proto_summary,
                                        status: 4,  // COMPLETED
                                        error_message: String::new(),
                                        in_prepare_phase: false,
                                        prepare_objects_created: 0,
                                        prepare_objects_total: 0,
                                        prepare_summary: prepare_proto.clone(),
                                        cpu_user_percent: cpu_util.user_percent,
                                        cpu_system_percent: cpu_util.system_percent,
                                        cpu_iowait_percent: cpu_util.iowait_percent,
                                        cpu_total_percent: cpu_util.total_percent,
                                        agent_timestamp_ns: 0,
                                        sequence,
                                        // v0.8.9: Stage tracking from snapshot
                                        current_stage: snapshot.current_stage.to_proto_i32(),
                                        stage_name: snapshot.stage_name.clone(),
                                        stage_progress_current: snapshot.stage_progress_current,
                                        stage_progress_total: snapshot.stage_progress_total,
                                        stage_elapsed_s: snapshot.stage_elapsed_s,
                                        // v0.8.14: Concurrency from snapshot
                                        concurrency: snapshot.concurrency,
                                        // v0.8.26: Barrier coordination
                                        at_barrier: false,
                                        barrier_name: String::new(),
                                        barrier_sequence: 0,
                                        stage_summary: None,
                                        engine_replay: Vec::new(),
                                        ops_completed: 0, ops_in_flight: 0, ops_left_over: 0,
                                    };

                                    if tx_stats.send(completed_msg).await.is_err() {
                                        error!("Stats writer: Failed to send COMPLETED message");
                                    }

                                    // v0.8.12: Give gRPC stream time to flush completed message to controller
                                    // This prevents race condition where stream closes before controller receives final status
                                    debug!("Stats writer: Waiting {}s for COMPLETED message to flush", sai3_bench::constants::AGENT_ERROR_FLUSH_DELAY_SECS);
                                    tokio::time::sleep(tokio::time::Duration::from_secs(
                                        sai3_bench::constants::AGENT_ERROR_FLUSH_DELAY_SECS
                                    )).await;

                                    // Back to Idle, only if this job still owns the agent and is finished
                                    // (checked and changed under one lock).
                                    agent_state.release_finished_job(job, "workload completed").await;

                                    break;
                                }
                                Some(Err(e)) => {
                                    error!("Stats writer: Workload failed: {}", e);

                                    // v0.8.10: Clean up progress bars with error message
                                    if let Some(pb) = prepare_pb.take() {
                                        pb.abandon_with_message(format!("[{}] aborted", agent_id));
                                    }
                                    if let Some(pb) = workload_pb.take() {
                                        pb.abandon_with_message(format!("[{}] error: {}", agent_id, e));
                                    }

                                    // Send ERROR message
                                    let error_msg = LiveStats {
                                        agent_id: agent_id.clone(),
                                        timestamp_s: 0.0,
                                        get_ops: 0, get_bytes: 0, get_mean_us: 0.0, get_p50_us: 0.0, get_p90_us: 0.0, get_p95_us: 0.0, get_p99_us: 0.0,
                                        put_ops: 0, put_bytes: 0, put_mean_us: 0.0, put_p50_us: 0.0, put_p90_us: 0.0, put_p95_us: 0.0, put_p99_us: 0.0,
                                        meta_ops: 0, meta_mean_us: 0.0, meta_p50_us: 0.0, meta_p90_us: 0.0, meta_p99_us: 0.0,
                                        elapsed_s: 0.0,
                                        completed: false,
                                        final_summary: None,
                                        status: 3,  // ERROR
                                        error_message: e.clone(),
                                        in_prepare_phase: false,
                                        prepare_objects_created: 0,
                                        prepare_objects_total: 0,
                                        prepare_summary: None,
                                        cpu_user_percent: 0.0, cpu_system_percent: 0.0, cpu_iowait_percent: 0.0, cpu_total_percent: 0.0,
                                        agent_timestamp_ns: 0,
                                        sequence,
                                        // v0.8.9: Stage tracking (error state)
                                        current_stage: 0, stage_name: String::new(), stage_progress_current: 0, stage_progress_total: 0, stage_elapsed_s: 0.0,
                                        // v0.8.14: Concurrency (0 for error messages)
                                        concurrency: 0,
                                        // v0.8.26: Barrier coordination
                                        at_barrier: false,
                                        barrier_name: String::new(),
                                        barrier_sequence: 0,
                                        stage_summary: None,
                                        engine_replay: Vec::new(),
                                        ops_completed: 0, ops_in_flight: 0, ops_left_over: 0,
                                    };

                                    if tx_stats.send(error_msg).await.is_err() {
                                        error!("Stats writer: Failed to send ERROR message");
                                    }

                                    // The failed job gives the agent back as soon as nothing of it is left;
                                    // the next job must not wait for the flush below.
                                    agent_state.set_error_for(job, e.to_string()).await;
                                    agent_state.fail_job(job, &e).await;
                                    agent_state.release_finished_job(job, "error sent").await;

                                    // v0.8.12: Give gRPC stream time to flush error message to controller
                                    // This prevents race condition where stream closes before controller receives error
                                    info!("Stats writer: Waiting {}s for error message to flush", sai3_bench::constants::AGENT_ERROR_FLUSH_DELAY_SECS);
                                    tokio::time::sleep(tokio::time::Duration::from_secs(
                                        sai3_bench::constants::AGENT_ERROR_FLUSH_DELAY_SECS
                                    )).await;

                                    break;
                                }
                                None => {
                                    error!("Stats writer: Workload task terminated unexpectedly");

                                    // v0.8.10: Clean up progress bars
                                    if let Some(pb) = prepare_pb.take() {
                                        pb.abandon_with_message(format!("[{}] terminated", agent_id));
                                    }
                                    if let Some(pb) = workload_pb.take() {
                                        pb.abandon_with_message(format!("[{}] terminated", agent_id));
                                    }

                                    break;
                                }
                            }
                        }

                        // Send periodic RUNNING stats
                        _ = interval.tick() => {
                            let snapshot = tracker.snapshot();
                            let cpu_util = cpu_monitor.sample()
                                .ok()
                                .flatten()
                                .unwrap_or(CpuUtilization {
                                    user_percent: 0.0,
                                    system_percent: 0.0,
                                    iowait_percent: 0.0,
                                    total_percent: 0.0,
                                });

                            // v0.8.10: Update progress bars based on current stage
                            let current_stage = snapshot.current_stage.to_proto_i32();

                            // Handle prepare phase (stage 1 = PREPARE)
                            if snapshot.in_prepare_phase {
                                // Create or update prepare progress bar
                                if prepare_pb.is_none() || last_prepare_total != snapshot.prepare_objects_total {
                                    // Finish old bar if switching totals
                                    if let Some(old_pb) = prepare_pb.take() {
                                        old_pb.finish_and_clear();
                                    }
                                    let pb = ProgressBar::new(snapshot.prepare_objects_total);
                                    pb.set_style(
                                        ProgressStyle::default_bar()
                                            .template("[{elapsed_precise}] [{bar:40.cyan/blue}] {pos}/{len} ({per_sec}) {msg}")
                                            .unwrap_or_else(|_| ProgressStyle::default_bar())
                                    );
                                    pb.set_message(format!("[{}] preparing...", agent_id));
                                    last_prepare_total = snapshot.prepare_objects_total;
                                    prepare_pb = Some(pb);
                                }

                                if let Some(pb) = prepare_pb.as_ref() {
                                    pb.set_position(snapshot.prepare_objects_created);
                                    // Show throughput in message
                                    let elapsed = snapshot.elapsed_secs();
                                    if elapsed > 0.0 {
                                        let rate = snapshot.prepare_objects_created as f64 / elapsed;
                                        pb.set_message(format!(
                                            "[{}] preparing ({:.1} obj/s)",
                                            agent_id, rate
                                        ));
                                    }
                                }
                            } else if prepare_pb.is_some() {
                                // Prepare phase finished - close the bar
                                if let Some(pb) = prepare_pb.take() {
                                    pb.finish_with_message(format!("[{}] prepare complete", agent_id));
                                }
                            }

                            // Handle workload phase (stage 2 = WORKLOAD)
                            if !snapshot.in_prepare_phase && (snapshot.get_ops > 0 || snapshot.put_ops > 0 || current_stage == 2) {
                                if workload_pb.is_none() {
                                    // Create workload spinner
                                    let pb = ProgressBar::new_spinner();
                                    pb.set_style(
                                        ProgressStyle::default_spinner()
                                            .template("{spinner:.green} [{elapsed_precise}] {msg}")
                                            .unwrap_or_else(|_| ProgressStyle::default_spinner())
                                    );
                                    pb.set_message(format!("[{}] workload running...", agent_id));
                                    workload_pb = Some(pb);
                                }

                                if let Some(pb) = workload_pb.as_ref() {
                                    pb.tick();
                                    // Show throughput stats
                                    let elapsed = snapshot.elapsed_secs();
                                    let total_ops = snapshot.get_ops + snapshot.put_ops;
                                    let total_bytes = snapshot.get_bytes + snapshot.put_bytes;
                                    if elapsed > 0.0 {
                                        let ops_rate = total_ops as f64 / elapsed;
                                        let mb_rate = total_bytes as f64 / (1024.0 * 1024.0) / elapsed;
                                        pb.set_message(format!(
                                            "[{}] GET:{} PUT:{} | {:.1} op/s | {:.1} MiB/s",
                                            agent_id, snapshot.get_ops, snapshot.put_ops,
                                            ops_rate, mb_rate
                                        ));
                                    }
                                }
                            }

                            let running_msg = LiveStats {
                                agent_id: agent_id.clone(),
                                timestamp_s: snapshot.timestamp_secs() as f64,
                                get_ops: snapshot.get_ops,
                                get_bytes: snapshot.get_bytes,
                                get_mean_us: snapshot.get_mean_us as f64,
                                get_p50_us: snapshot.get_p50_us as f64,
                                get_p90_us: snapshot.get_p90_us as f64,
                                get_p95_us: snapshot.get_p95_us as f64,
                                get_p99_us: snapshot.get_p99_us as f64,
                                put_ops: snapshot.put_ops,
                                put_bytes: snapshot.put_bytes,
                                put_mean_us: snapshot.put_mean_us as f64,
                                put_p50_us: snapshot.put_p50_us as f64,
                                put_p90_us: snapshot.put_p90_us as f64,
                                put_p95_us: snapshot.put_p95_us as f64,
                                put_p99_us: snapshot.put_p99_us as f64,
                                meta_ops: snapshot.meta_ops,
                                meta_mean_us: snapshot.meta_mean_us as f64,
                                meta_p50_us: snapshot.meta_p50_us as f64,
                                meta_p90_us: snapshot.meta_p90_us as f64,
                                meta_p99_us: snapshot.meta_p99_us as f64,
                                elapsed_s: snapshot.elapsed_secs(),
                                completed: false,
                                final_summary: None,
                                status: 2,  // RUNNING
                                error_message: String::new(),
                                in_prepare_phase: snapshot.in_prepare_phase,
                                prepare_objects_created: snapshot.prepare_objects_created,
                                prepare_objects_total: snapshot.prepare_objects_total,
                                prepare_summary: None,
                                cpu_user_percent: cpu_util.user_percent,
                                cpu_system_percent: cpu_util.system_percent,
                                cpu_iowait_percent: cpu_util.iowait_percent,
                                cpu_total_percent: cpu_util.total_percent,
                                agent_timestamp_ns: 0,
                                sequence,
                                // v0.8.9: Stage tracking from snapshot
                                current_stage: snapshot.current_stage.to_proto_i32(),
                                stage_name: snapshot.stage_name.clone(),
                                stage_progress_current: snapshot.stage_progress_current,
                                stage_progress_total: snapshot.stage_progress_total,
                                stage_elapsed_s: snapshot.stage_elapsed_s,
                                // v0.8.14: Concurrency from snapshot
                                concurrency: snapshot.concurrency,
                                // v0.8.26: Barrier coordination
                                at_barrier: false,
                                barrier_name: String::new(),
                                barrier_sequence: 0,
                                stage_summary: None,
                                engine_replay: Vec::new(),
                                // B-005: what a controller needs to see progress
                                ops_in_flight: sai3_bench::job_gate::gate().operations() as u64,
                                ops_completed: sai3_bench::job_gate::gate().completed(),
                                ops_left_over: sai3_bench::job_gate::gate().left_over_in_job(),
                            };
                            sequence += 1;

                            if tx_stats.send(running_msg).await.is_err() {
                                error!("Stats writer: Failed to send RUNNING message (controller disconnected?)");

                                // v0.8.10: Clean up progress bars on disconnect
                                if let Some(pb) = prepare_pb.take() {
                                    pb.abandon_with_message(format!("[{}] disconnected", agent_id));
                                }
                                if let Some(pb) = workload_pb.take() {
                                    pb.abandon_with_message(format!("[{}] disconnected", agent_id));
                                }

                                break;
                            }
                        }
                    }
                }

                // v0.8.10: Final cleanup of any remaining progress bars
                if let Some(pb) = prepare_pb {
                    pb.finish_and_clear();
                }
                if let Some(pb) = workload_pb {
                    pb.finish_and_clear();
                }

                info!("Stats writer task exiting");
            });
        }

        // Control reader task (this function continues)
        // Process control messages from controller
        let agent_state_reader = agent_state.clone();
        let agent_op_log_path_reader = agent_op_log_path.clone();
        let tx_stats_for_control = tx_stats.clone();

        // Spawn control message processor with timeout enforcement
        tokio::spawn(async move {
            // Import timeout configuration from constants module
            use sai3_bench::constants::{AGENT_READY_TIMEOUT_SECS, TIMEOUT_MONITOR_INTERVAL_SECS};

            let mut last_message_time = tokio::time::Instant::now();
            let mut timeout_monitor = tokio::time::interval(tokio::time::Duration::from_secs(
                TIMEOUT_MONITOR_INTERVAL_SECS,
            ));
            timeout_monitor.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

            // The job this connection started (None until its START was accepted). Only the
            // owner of the current job may stop it, release it or release its barriers.
            let mut my_job: Option<u64> = None;
            let mut loop_iteration = 0u64;
            loop {
                loop_iteration += 1;
                if loop_iteration.is_multiple_of(100) {
                    debug!(
                        "Control reader: loop iteration {} - waiting for messages",
                        loop_iteration
                    );
                }
                tokio::select! {
                            // Receive control messages from controller
                            control_msg_result = control_stream.next() => {
                                debug!("Control reader: Received message from control_stream (iteration {})", loop_iteration);
                                match control_msg_result {
                                    Some(Ok(control_msg)) => {
                                        debug!("Control reader: Got command={} barrier_name='{}' barrier_seq={}",
                                               control_msg.command, control_msg.barrier_name, control_msg.barrier_sequence);
                                        last_message_time = tokio::time::Instant::now();

                                        match Command::try_from(control_msg.command) {
                                            Ok(Command::Ping) => {
                                                debug!("Control reader: Received PING keepalive");

                                                // Respond with ACKNOWLEDGE message
                                                let agent_id = agent_state_reader.get_agent_id().await.unwrap_or_else(|| "unknown".to_string());
                                                let ack_msg = LiveStats {
                                                    agent_id: agent_id.clone(),
                                                    timestamp_s: 0.0,
                                                    get_ops: 0, get_bytes: 0, get_mean_us: 0.0, get_p50_us: 0.0, get_p90_us: 0.0, get_p95_us: 0.0, get_p99_us: 0.0,
                                                    put_ops: 0, put_bytes: 0, put_mean_us: 0.0, put_p50_us: 0.0, put_p90_us: 0.0, put_p95_us: 0.0, put_p99_us: 0.0,
                                                    meta_ops: 0, meta_mean_us: 0.0, meta_p50_us: 0.0, meta_p90_us: 0.0, meta_p99_us: 0.0,
                                                    elapsed_s: 0.0,
                                                    completed: false,
                                                    final_summary: None,
                                                    status: 6,  // ACKNOWLEDGE (new status code for PING response)
                                                    error_message: String::new(),
                                                    in_prepare_phase: false,
                                                    prepare_objects_created: 0,
                                                    prepare_objects_total: 0,
                                                    prepare_summary: None,
                                                    cpu_user_percent: 0.0,
                                                    cpu_system_percent: 0.0,
                                                    cpu_iowait_percent: 0.0,
                                                    cpu_total_percent: 0.0,
                                                    agent_timestamp_ns: 0,
                                                    sequence: 0,
                                                    // v0.8.9: Stage tracking (ack has no stage)
                                                    current_stage: 0, stage_name: String::new(), stage_progress_current: 0, stage_progress_total: 0, stage_elapsed_s: 0.0,
                                                    // v0.8.14: Concurrency (0 for ack messages)
                                                    concurrency: 0,
                                                    // v0.8.26: Barrier coordination
                                                    at_barrier: false,
                                                    barrier_name: String::new(),
                                                    barrier_sequence: 0,
                                                    stage_summary: None,
                                                    engine_replay: Vec::new(),
                                                    ops_completed: 0, ops_in_flight: 0, ops_left_over: 0,
                                                };

                                                if let Err(e) = tx_stats_for_control.send(ack_msg).await {
                                                    error!("Control reader: Failed to send ACKNOWLEDGE: {}", e);
                                                    break;
                                                }

                                                debug!("Control reader: Sent ACKNOWLEDGE response to PING");
                                            }
                                    Ok(Command::Start) => {
                                        // Accept the job: only when no other job owns the agent. A finished or
                                        // failed job (its last messages may still be flushing) does not count.
                                        // From here on this connection owns the agent until the job is released.
                                        let executing_state = WorkloadState::AtStage {
                                            stage_index: 0,
                                            stage_name: "preflight".to_string(),
                                            ready_for_next: false,  // Executing NOW
                                        };
                                        match agent_state_reader.claim_job(executing_state).await {
                                            Err(reason) => {
                                                // Not reject_job: the state and its error text belong to the job that is running.
                                                let agent_id = control_msg.agent_id.clone();
                                                error!("Control reader: rejecting job: {}", reason);
                                                let _ = tx_stats_for_control.send(error_stats(&agent_id, reason)).await;
                                                return;
                                            }
                                            Ok(accepted) => my_job = Some(accepted),
                                        }
                                        let job = my_job.expect("job just accepted");

                                        {
                                            // First START: Validate config and send READY
                                            // v0.8.29: No longer use deprecated Validating state - validation is synchronous
                                            info!("Control reader: Received initial START command - validating config");

                                            // Extract config from START message
                                            let config_yaml = control_msg.config_yaml;
                                            let agent_id = control_msg.agent_id;
                                            let path_prefix = control_msg.path_prefix;
                                            let shared_storage = control_msg.shared_storage;
                                            let agent_index = control_msg.agent_index;
                                            let num_agents = control_msg.num_agents;

                                            // Store agent_id in state for stats writer
                                            agent_state_reader.set_agent_id(agent_id.clone()).await;

                                            // v0.8.14: Reset completion_sent flag for new workload
                                            agent_state_reader.reset_completion_sent().await;

                                            // Store agent_index and num_agents for distributed cleanup
                                            agent_state_reader.set_agent_index(agent_index).await;
                                            agent_state_reader.set_num_agents(num_agents).await;
                                            agent_state_reader.set_shared_storage(shared_storage).await;  // v0.8.24

                                            // Store config_yaml for later use
                                            agent_state_reader.set_config_yaml(config_yaml.clone()).await;

                                            // Parse and validate config
                                            let mut config: sai3_bench::config::Config = match serde_yaml::from_str(&config_yaml) {
                                                Ok(c) => c,
                                                Err(e) => {
                                                    reject_job(&agent_state_reader, &tx_stats_for_control, &agent_id, job, format!("Invalid YAML config: {}", e)).await;
                                                    return;
                                                }
                                            };

                                            // Apply credentials forwarded from the controller (v0.8.92+)
                                            apply_distributed_env(&config);

                                            // Apply s3dlio optimization settings as environment variables (v0.8.63+)
                                            // apply_thread_counts must be called FIRST so S3DLIO_RT_THREADS is set
                                            // before the s3dlio global runtime is lazily initialised (v0.8.92).
                                            if let Some(ref s3dlio_opt) = config.s3dlio_optimization {
                                                s3dlio_opt.apply_thread_counts(config.concurrency as usize);
                                                s3dlio_opt.apply();
                                                info!("Applied s3dlio optimization configuration from YAML (workload)");
                                            } else {
                                                sai3_bench::config::auto_apply_rt_threads(config.concurrency as usize);
                                            }
                                            // GCS smart defaults: auto channel count + optional concurrency scaling (v0.9.65+)
                                            config.apply_gcs_defaults();

                                            if let Err(e) = config.apply_agent_prefix(&agent_id, &path_prefix, shared_storage) {
                                                reject_job(&agent_state_reader, &tx_stats_for_control, &agent_id, job, format!("Failed to apply path prefix: {}", e)).await;
                                                return;
                                            }

                                            // Validate config
                                            if let Err(e) = validate_workload_config(&config).await {
                                                reject_job(&agent_state_reader, &tx_stats_for_control, &agent_id, job, format!("Config validation failed: {}", e)).await;
                                                return;
                                            }

                                            // Phase 2b: Parse YAML-driven stages if configured
                                            // If stages exist, agent will use AtStage state machine
                                            let stages = if let Some(ref distributed_config) = config.distributed {
                                                match distributed_config.get_sorted_stages() {
                                                    Ok(stage_vec) => {
                                                        if !stage_vec.is_empty() {
                                                            info!("Control reader: Parsed {} YAML-driven stages (stage 0 = preflight, YAML stages start at 1)", stage_vec.len());
                                                            for (i, stage) in stage_vec.iter().enumerate() {
                                                                info!("  Stage {}: {} ({})", i + 1, stage.name,
                                                                    match &stage.config {
                                                                        sai3_bench::config::StageSpecificConfig::Execute { .. } => "execute",
                                                                        sai3_bench::config::StageSpecificConfig::Prepare { .. } => "prepare",
                                                                        sai3_bench::config::StageSpecificConfig::Cleanup { .. } => "cleanup",
                                                                        sai3_bench::config::StageSpecificConfig::Custom { .. } => "custom",
                                                                        sai3_bench::config::StageSpecificConfig::Hybrid { .. } => "hybrid",
                                                                        sai3_bench::config::StageSpecificConfig::Validation => "validation",
                                                                        sai3_bench::config::StageSpecificConfig::EngineReplay(_) => "engine replay",
                                                                    }
                                                                );
                                                            }
                                                            Some(stage_vec)
                                                        } else {
                                                            info!("Control reader: No stages configured, using hardcoded state flow");
                                                            None
                                                        }
                                                    }
                                                    Err(e) => {
                                                        reject_job(&agent_state_reader, &tx_stats_for_control, &agent_id, job, format!("Failed to parse stages: {}", e)).await;
                                                        return;
                                                    }
                                                }
                                            } else {
                                                info!("Control reader: No distributed config, using hardcoded state flow");
                                                None
                                            };

                                            // Setup op_log_path
                                            let final_op_log_path = config.op_log_path.as_ref()
                                                .or(agent_op_log_path_reader.as_ref())
                                                .cloned();

                                            // Op-log session (one per agent PROCESS, see
                                            // `sai3_bench::oplog_session`): start it, or continue the
                                            // active one, BEFORE any stage runs (prepare and cleanup
                                            // included). A job asking for a different path is rejected
                                            // here, before any storage mutation. Finalized once at shutdown.
                                            if let Some(ref op_log_base) = final_op_log_path {
                                                let op_log_path = staged_op_log_path(op_log_base, &agent_id);
                                                info!("Control reader: starting/continuing op-log session: {}", op_log_path.display());
                                                if let Err(e) = sai3_bench::oplog_session::begin(&op_log_path) {
                                                    // Nothing has run yet, so tell the controller directly.
                                                    reject_job(&agent_state_reader, &tx_stats_for_control, &agent_id, job, format!("Op-log rejected: {:#}", e)).await;
                                                    return;
                                                }
                                            }

                                            // Store stages in AgentState for use during execution
                                            if stages.is_none() {
                                                reject_job(&agent_state_reader, &tx_stats_for_control, &agent_id, job, "The job has no distributed.stages (stages are required)".to_string()).await;
                                                return;
                                            }
                                            agent_state_reader.set_stages(stages).await;

                                            // Preflight is always stage 0; YAML-driven stages begin at index 1.
                                            info!("Control reader: Config validated - starting stage 0 execution immediately");

                                            // Spawn workload execution task immediately (transition = implicit start)
                                            let agent_id = agent_state_reader.get_agent_id().await.unwrap_or_else(|| "unknown".to_string());

                                            // Create live stats tracker
                                            let tracker = Arc::new(sai3_bench::live_stats::LiveStatsTracker::new_with_concurrency(
                                                config.concurrency as u32
                                            ));

                                            // Store tracker in state (used by status queries and RESET)
                                            agent_state_reader.set_tracker(tracker.clone()).await;

                                            agent_state_reader.set_op_log_path(
                                                final_op_log_path.as_ref().map(|p| p.display().to_string())
                                            ).await;

                                            if gate().is_closed() {
                                                reject_job(&agent_state_reader, &tx_stats_for_control, &agent_id, job, "The job was stopped before its first stage".to_string()).await;
                                                return;
                                            }

                                            // The job is accepted: tell the controller (READY) BEFORE any stage
                                            // can report anything, then hand the tracker to the stats writer.
                                            if tx_stats_for_control.send(ready_stats(&agent_id)).await.is_err() {
                                                warn!("Control reader: controller went away before READY could be sent");
                                                // No stage was started: give the agent back, or every later job is refused as busy.
                                                agent_state_reader.give_up_job(job, "controller went away before READY").await;
                                                return;
                                            }
                                            if let Some(tx_start) = tx_start.take() {
                                                let _ = tx_start.send((job, tracker.clone()));
                                            }

                                            // Spawn workload execution task
                                            let mut config_exec = config.clone();
                                            let agent_id_exec = agent_id.clone();
                                            let tx_done_exec = tx_done.clone();
                                            let tx_prepare_exec = tx_prepare.clone();
                                            let tx_stats_exec = tx_stats_for_control.clone();
                                            let tracker_for_prepare = tracker.clone();
                                            let agent_state_for_task = agent_state_reader.clone();

                                            tokio::spawn(async move {
                                                // Wire tracker into config for live stats collection
                                                config_exec.live_stats_tracker = Some(tracker_for_prepare.clone());

                                                // Get agent_index and num_agents for distributed prepare/cleanup
                                                let agent_index = agent_state_for_task.get_agent_index().await.unwrap_or(0) as usize;
                                                let num_agents = agent_state_for_task.get_num_agents().await.unwrap_or(1) as usize;
                                                let shared_storage = agent_state_for_task.get_shared_storage().await.unwrap_or(true);

                                                // Get YAML-driven stages
                                                let stages = agent_state_for_task.get_stages().await
                                                    .expect("FATAL: No stages found - distributed mode requires YAML-driven stages");

                                                info!("Starting YAML-driven stage execution ({} stages)", stages.len());

                                                // Every storage operation of this job has the job's time limit (B-005).
                                                sai3_bench::job_gate::begin_job(config.op_limit_secs());
                                                // The stages of a job share their buffers; the agent lives on without them.
                                                let _give_back = sai3_bench::allocator::GiveBackAtEnd;
                                                // Execute stage-driven workflow
                                                let work = execute_stages_workflow(
                                                    stages,
                                                    config_exec.clone(),
                                                    agent_state_for_task.clone(),
                                                    tracker_for_prepare.clone(),
                                                    tx_done_exec.clone(),
                                                    tx_prepare_exec.clone(),
                                                    tx_stats_exec.clone(),
                                                    agent_id_exec.clone(),
                                                    agent_index,
                                                    num_agents,
                                                    shared_storage,
                                                    job,
                                                );
                                                let work = futures::FutureExt::catch_unwind(std::panic::AssertUnwindSafe(work));
                                                let stage_result = match gate().run_job(work).await {
                                                    Some(Ok(result)) => result,
                                                    Some(Err(panic)) => {
                                                        let what = panic
                                                            .downcast_ref::<String>()
                                                            .map(String::as_str)
                                                            .or_else(|| panic.downcast_ref::<&str>().copied())
                                                            .unwrap_or("no message");
                                                        let place = match agent_state_for_task.get_state().await {
                                                            WorkloadState::AtStage { stage_name, .. } => format!("in stage '{stage_name}'"),
                                                            _ => "while it was stopping".to_string(),
                                                        };
                                                        Err(format!("The job has crashed {place}: {what}"))
                                                    }
                                                    None => Err("The job was stopped".to_string()),
                                                };

                                                // The job is over when nothing of it is left, and not before: workers of a failed job
                                                // and operations that were given up (timeouts) may still be under way. The result does
                                                // not wait for that for long.
                                                let over = async {
                                                    gate().finish().await;
                                                    agent_state_for_task.job_is_over(job).await;
                                                };
                                                tokio::pin!(over);
                                                let ended = tokio::time::timeout(sai3_bench::constants::JOB_RESULT_GRACE, &mut over).await.is_ok();
                                                let _ = tx_done_exec.send(stage_result).await;
                                                if !ended {
                                                    over.await;
                                                }
                                            });

                                            info!("Control reader: Stage 0 execution task spawned");

                                        }
                                    }
                                    Ok(Command::Abort) => {
                                        warn!("Control reader: Received ABORT command");
                                        let job = match my_job {
                                            Some(j) if agent_state_reader.owns(j).await => j,
                                            _ => {
                                                warn!("Control reader: ABORT ignored, this connection does not own the running job");
                                                continue;
                                            }
                                        };

                                        let current_state = agent_state_reader.get_state().await;
                                        info!("Control reader: Current state is {:?}, initiating abort", current_state);

                                        agent_state_reader.stop_job(Some(job), "ABORT command").await;

                                        // Send ABORTED status immediately
                                        let agent_id = agent_state_reader.get_agent_id().await.unwrap_or_else(|| "unknown".to_string());
                                        let aborted_msg = LiveStats {
                                            agent_id: agent_id.clone(),
                                            timestamp_s: 0.0,
                                            get_ops: 0, get_bytes: 0, get_mean_us: 0.0, get_p50_us: 0.0, get_p90_us: 0.0, get_p95_us: 0.0, get_p99_us: 0.0,
                                            put_ops: 0, put_bytes: 0, put_mean_us: 0.0, put_p50_us: 0.0, put_p90_us: 0.0, put_p95_us: 0.0, put_p99_us: 0.0,
                                            meta_ops: 0, meta_mean_us: 0.0, meta_p50_us: 0.0, meta_p90_us: 0.0, meta_p99_us: 0.0,
                                            elapsed_s: 0.0,
                                            completed: false,
                                            final_summary: None,
                                            status: 5,  // ABORTED
                                            error_message: "Aborted by controller".to_string(),
                                            in_prepare_phase: false,
                                            prepare_objects_created: 0,
                                            prepare_objects_total: 0,
                                            prepare_summary: None,
                                            cpu_user_percent: 0.0,
                                            cpu_system_percent: 0.0,
                                            cpu_iowait_percent: 0.0,
                                            cpu_total_percent: 0.0,
                                            agent_timestamp_ns: 0,
                                            sequence: 0,
                                            // v0.8.9: Stage tracking (aborted)
                                            current_stage: 0, stage_name: String::new(), stage_progress_current: 0, stage_progress_total: 0, stage_elapsed_s: 0.0,
                                            // v0.8.14: Concurrency (0 for aborted messages)
                                            concurrency: 0,
                                            // v0.8.26: Barrier coordination
                                            at_barrier: false,
                                            barrier_name: String::new(),
                                            barrier_sequence: 0,
                                            stage_summary: None,
                                            engine_replay: Vec::new(),
                                            ops_completed: 0, ops_in_flight: 0, ops_left_over: 0,
                                        };

                                        if let Err(e) = tx_stats_for_control.send(aborted_msg).await {
                                            error!("Control reader: Failed to send ABORTED status: {}", e);
                                        }

                                        // The agent is free again when nothing of the job is left (see `job_is_over`).
                                    }
                                    Ok(Command::Preflight) => {
                                        info!("Control reader: Received PREFLIGHT command - running validation");

                                        // Extract config from PREFLIGHT message (same fields as START)
                                        let config_yaml = control_msg.config_yaml;
                                        let agent_id = control_msg.agent_id;

                                        // Run filesystem validation
                                        let fs_summary = match serde_yaml::from_str::<sai3_bench::config::Config>(&config_yaml) {
                                            Ok(config) => {
                                                // Extract filesystem path from target URI
                                                if let Some(fs_path) = extract_filesystem_path_from_config(&config) {
                                                    match sai3_bench::preflight::filesystem::validate_filesystem(
                                                        &fs_path,
                                                        true,  // check_write = true
                                                        Some(1024 * 1024),  // require at least 1 MB free space
                                                    ).await {
                                                        Ok(summary) => summary,
                                                        Err(e) => {
                                                            error!("Control reader: Filesystem validation error: {}", e);
                                                            sai3_bench::preflight::ValidationSummary::new(vec![
                                                                sai3_bench::preflight::ValidationResult {
                                                                    level: sai3_bench::preflight::ResultLevel::Error,
                                                                    error_type: Some(sai3_bench::preflight::ErrorType::System),
                                                                    message: format!("Validation error: {}", e),
                                                                    suggestion: "Check filesystem permissions and disk space".to_string(),
                                                                    details: None,
                                                                    test_phase: "validation".to_string(),
                                                                }
                                                            ])
                                                        }
                                                    }
                                                } else {
                                                    // Not a filesystem target - skip validation
                                                    sai3_bench::preflight::ValidationSummary::new(vec![
                                                        sai3_bench::preflight::ValidationResult {
                                                            level: sai3_bench::preflight::ResultLevel::Info,
                                                            error_type: None,
                                                            message: "Skipping filesystem validation (target is object storage)".to_string(),
                                                            suggestion: String::new(),
                                                            details: None,
                                                            test_phase: "filesystem".to_string(),
                                                        }
                                                    ])
                                                }
                                            }
                                            Err(e) => {
                                                // Config parse error becomes a validation error
                                                error!("Control reader: Failed to parse config for pre-flight: {}", e);
                                                sai3_bench::preflight::ValidationSummary::new(vec![
                                                    sai3_bench::preflight::ValidationResult {
                                                        level: sai3_bench::preflight::ResultLevel::Error,
                                                        error_type: Some(sai3_bench::preflight::ErrorType::Configuration),
                                                        message: format!("YAML parse error: {}", e),
                                                        suggestion: "Check YAML syntax and field names".to_string(),
                                                        details: None,
                                                        test_phase: "config_parse".to_string(),
                                                    }
                                                ])
                                            }
                                        };

                                        // Convert to proto and send via LiveStats status=7 (PREFLIGHT_RESULT)
                                        // We encode validation results in error_message as JSON for now
                                        // Future: Add proper PreFlightResult field to LiveStats message (requires proto change)
                                        let passed = !fs_summary.has_errors();
                                        let results_json = serde_json::json!({
                                            "passed": passed,
                                            "error_count": fs_summary.error_count(),
                                            "warning_count": fs_summary.warning_count(),
                                            "info_count": fs_summary.info_count(),
                                            "results": fs_summary.results.iter().map(|r| {
                                                serde_json::json!({
                                                    "level": format!("{:?}", r.level),
                                                    "error_type": format!("{:?}", r.error_type),
                                                    "message": r.message,
                                                    "suggestion": r.suggestion,
                                                    "details": r.details,
                                                    "test_phase": r.test_phase,
                                                })
                                            }).collect::<Vec<_>>()
                                        }).to_string();

                                        let preflight_msg = LiveStats {
                                            agent_id,
                                            timestamp_s: 0.0,
                                            get_ops: 0, get_bytes: 0, get_mean_us: 0.0, get_p50_us: 0.0, get_p90_us: 0.0, get_p95_us: 0.0, get_p99_us: 0.0,
                                            put_ops: 0, put_bytes: 0, put_mean_us: 0.0, put_p50_us: 0.0, put_p90_us: 0.0, put_p95_us: 0.0, put_p99_us: 0.0,
                                            meta_ops: 0, meta_mean_us: 0.0, meta_p50_us: 0.0, meta_p90_us: 0.0, meta_p99_us: 0.0,
                                            elapsed_s: 0.0,
                                            completed: false,
                                            final_summary: None,
                                            status: 7,  // PREFLIGHT_RESULT (new status code)
                                            error_message: results_json,
                                            in_prepare_phase: false,
                                            prepare_objects_created: 0,
                                            prepare_objects_total: 0,
                                            prepare_summary: None,
                                            cpu_user_percent: 0.0,
                                            cpu_system_percent: 0.0,
                                            cpu_iowait_percent: 0.0,
                                            cpu_total_percent: 0.0,
                                            agent_timestamp_ns: 0,
                                            sequence: 0,
                                            current_stage: 0, stage_name: String::new(), stage_progress_current: 0, stage_progress_total: 0, stage_elapsed_s: 0.0,
                                            concurrency: 0,
                                            // v0.8.26: Barrier coordination
                                            at_barrier: false,
                                            barrier_name: String::new(),
                                            barrier_sequence: 0,
                                            stage_summary: None,
                                            engine_replay: Vec::new(),
                                            ops_completed: 0, ops_in_flight: 0, ops_left_over: 0,
                                        };

                                        if let Err(e) = tx_stats_for_control.send(preflight_msg).await {
                                            error!("Control reader: Failed to send PREFLIGHT_RESULT: {}", e);
                                            break;
                                        }

                                        info!("Control reader: Pre-flight validation completed (passed={}, errors={}, warnings={})",
                                              passed, fs_summary.error_count(), fs_summary.warning_count());
                                    }
                                    Ok(Command::Acknowledge) => {
                                        debug!("Control reader: Received ACK for sequence {}", control_msg.ack_sequence);
                                        // Controller acknowledged our message - could use this for reliability
                                    }
                                    Ok(Command::ReleaseBarrier) => {
                                        // v0.8.61: Controller releases barrier - notify workflow loop to proceed to next stage
                                        // barrier_sequence field in proto IS the stage index (0, 1, 2...)
                                        let barrier_index = control_msg.barrier_sequence;  // Stage index from controller
                                        info!("Control reader: Received RELEASE_BARRIER for stage {}", barrier_index);

                                        // Notify the execute_stages_workflow loop that this barrier is released
                                        // The running workflow will proceed to the next stage
                                        // Pass same value twice to match (barrier_index, barrier_sequence) tuple pattern
                                        match my_job {
                                            Some(j) if agent_state_reader.owns(j).await => {
                                                agent_state_reader.notify_barrier_release(
                                                    barrier_index,  // Stage index
                                                    barrier_index,  // Same value (retry sequence not used in proto)
                                                );
                                            }
                                            _ => warn!("Control reader: RELEASE_BARRIER ignored, this connection does not own the running job"),
                                        }
                                    }
                                    Ok(Command::EngineReplay) => {
                                        match my_job {
                                            Some(j) if agent_state_reader.owns(j).await => {
                                                match sai3_bench::engine_replay::multi::decode::<sai3_bench::engine_replay::multi::ToAgent>(&control_msg.engine_replay) {
                                                    Ok(message) => {
                                                        let to_stage = agent_state_reader.engine_replay_tx.lock().unwrap_or_else(|e| e.into_inner()).clone();
                                                        match to_stage {
                                                            Some(tx) => { let _ = tx.send(message); }
                                                            None => warn!("Control reader: engine replay message, but no engine replay runs"),
                                                        }
                                                    }
                                                    Err(e) => error!("Control reader: {e:#}"),
                                                }
                                            }
                                            _ => warn!("Control reader: ENGINE_REPLAY ignored, this connection does not own the running job"),
                                        }
                                    }
                                    Ok(Command::Goodbye) => {
                                        // v0.8.29: Graceful disconnect - controller is leaving, agent should return to Idle
                                        info!("Control reader: Received GOODBYE - controller is disconnecting gracefully");

                                        // Transition to Idle state (ready for new connection)
                                        // Only the job this connection started (if it still owns the agent).
                                        if let Some(j) = my_job {
                                            agent_state_reader.stop_job(Some(j), "graceful disconnect from controller").await;
                                        }

                                        // Break out of control reader loop - stream will close cleanly
                                        break;
                                    }
                                    Ok(Command::Reset) => {
                                        // v0.8.60: CRITICAL - Force agent back to Idle state (controller/agent desync recovery)
                                        warn!("Control reader: Received RESET - forcing agent back to Idle (desync recovery)");

                                        let job = match my_job {
                                            Some(j) if agent_state_reader.owns(j).await => j,
                                            _ => {
                                                warn!("Control reader: RESET ignored, this connection does not own the running job");
                                                continue;
                                            }
                                        };
                                        let current_state = agent_state_reader.get_state().await;
                                        info!("Control reader: Current state is {:?} before reset", current_state);


                                        // Clear error state directly
                                        *agent_state_reader.error_message.lock().await = None;

                                        *agent_state_reader.completion_sent.lock().await = false;

                                        // Clear cached config and tracker state
                                        *agent_state_reader.config_yaml.lock().await = None;
                                        *agent_state_reader.tracker.lock().await = None;
                                        *agent_state_reader.agent_index.lock().await = None;
                                        *agent_state_reader.num_agents.lock().await = None;
                                        *agent_state_reader.shared_storage.lock().await = None;
                                        *agent_state_reader.stages.lock().await = None;

                                        // Last, so that a job accepted from here on keeps its settings. The agent is free when the work has ended.
                                        agent_state_reader.stop_job(Some(job), "RESET").await;

                                        info!("RESET done: the agent is free as soon as nothing of its job is left");

                                        // Send acknowledgement that reset completed
                                        let agent_id = agent_state_reader.get_agent_id().await.unwrap_or_else(|| "unknown".to_string());
                                        let reset_ack = LiveStats {
                                            agent_id: agent_id.clone(),
                                            timestamp_s: 0.0,
                                            get_ops: 0, get_bytes: 0, get_mean_us: 0.0, get_p50_us: 0.0, get_p90_us: 0.0, get_p95_us: 0.0, get_p99_us: 0.0,
                                            put_ops: 0, put_bytes: 0, put_mean_us: 0.0, put_p50_us: 0.0, put_p90_us: 0.0, put_p95_us: 0.0, put_p99_us: 0.0,
                                            meta_ops: 0, meta_mean_us: 0.0, meta_p50_us: 0.0, meta_p90_us: 0.0, meta_p99_us: 0.0,
                                            elapsed_s: 0.0,
                                            completed: false,
                                            final_summary: None,
                                            status: 1,  // IDLE
                                            error_message: "Reset complete - back to Idle".to_string(),
                                             ..Default::default()
                                        };

                                        if let Err(e) = tx_stats_for_control.send(reset_ack).await {
                                            warn!("Control reader: Failed to send reset acknowledgement: {}", e);
                                        }
                                    }
                                    Ok(Command::SyncState) => {
                                        // v0.8.60: CRITICAL - Force agent to specific stage/phase (re-coordination)
                                        warn!(
                                            "Control reader: Received SYNC_STATE - forcing to stage {} '{}' (ready_for_next={})",
                                            control_msg.target_stage_index,
                                            control_msg.target_stage_name,
                                            control_msg.ready_for_next
                                        );

                                        let job = match my_job {
                                            Some(j) if agent_state_reader.owns(j).await => j,
                                            _ => {
                                                warn!("Control reader: SYNC_STATE ignored, this connection does not own the running job");
                                                continue;
                                            }
                                        };
                                        let current_state = agent_state_reader.get_state().await;
                                        info!("Control reader: Current state is {:?} before sync", current_state);

                                        // Force transition to target stage (bypasses normal state machine validation)
                                        // Controller is authoritative - we trust its view of where we should be
                                        let target_state = WorkloadState::AtStage {
                                            stage_index: control_msg.target_stage_index as usize,
                                            stage_name: control_msg.target_stage_name.clone(),
                                            ready_for_next: control_msg.ready_for_next,
                                        };

                                        {
                                            let mut st = agent_state_reader.state.lock().await;
                                            if agent_state_reader.job_gen.load(std::sync::atomic::Ordering::SeqCst) == job && !gate().is_closed() {
                                                *st = target_state.clone();
                                            }
                                        }

                                        info!(
                                            "✅ SYNC_STATE complete - agent now at stage {} '{}' (ready_for_next={})",
                                            control_msg.target_stage_index,
                                            control_msg.target_stage_name,
                                            control_msg.ready_for_next
                                        );

                                        // Send acknowledgement that sync completed
                                        let agent_id = agent_state_reader.get_agent_id().await.unwrap_or_else(|| "unknown".to_string());
                                        let status_code = if control_msg.ready_for_next { 2 } else { 1 };  // READY vs not

                                        let sync_ack = LiveStats {
                                            agent_id: agent_id.clone(),
                                            timestamp_s: 0.0,
                                            get_ops: 0, get_bytes: 0, get_mean_us: 0.0, get_p50_us: 0.0, get_p90_us: 0.0, get_p95_us: 0.0, get_p99_us: 0.0,
                                            put_ops: 0, put_bytes: 0, put_mean_us: 0.0, put_p50_us: 0.0, put_p90_us: 0.0, put_p95_us: 0.0, put_p99_us: 0.0,
                                            meta_ops: 0, meta_mean_us: 0.0, meta_p50_us: 0.0, meta_p90_us: 0.0, meta_p99_us: 0.0,
                                            elapsed_s: 0.0,
                                            completed: false,
                                            final_summary: None,
                                            status: status_code,
                                            error_message: format!(
                                                "Synced to stage {} '{}' (ready={})",
                                                control_msg.target_stage_index,
                                                control_msg.target_stage_name,
                                                control_msg.ready_for_next
                                            ),
                                             ..Default::default()
                                        };

                                        if let Err(e) = tx_stats_for_control.send(sync_ack).await {
                                            warn!("Control reader: Failed to send sync acknowledgement: {}", e);
                                        }
                                    }
                                    Err(e) => {
                                        warn!("Control reader: Unknown command: {}", e);
                                    }
                                }
                            }
                            Some(Err(e)) => {
                                // Check if workload is already complete - if so, this is normal disconnect
                                let current_state = agent_state_reader.get_state().await;
                                if current_state == WorkloadState::Idle {
                                    // v0.8.13: Downgrade to debug - h2 errors after completion are normal
                                    // Controller disconnects while agent still has buffered data
                                    debug!("Control reader: Stream closed after workload completion (normal h2 shutdown)");
                                } else {
                                    error!("Control reader: Error receiving control message: {}", e);

                                    // Connection lost during active workload - send error and exit
                                    let agent_id = agent_state_reader.get_agent_id().await.unwrap_or_else(|| "unknown".to_string());
                                    let error_msg = LiveStats {
                                        agent_id,
                                        timestamp_s: 0.0,
                                        get_ops: 0, get_bytes: 0, get_mean_us: 0.0, get_p50_us: 0.0, get_p90_us: 0.0, get_p95_us: 0.0, get_p99_us: 0.0,
                                        put_ops: 0, put_bytes: 0, put_mean_us: 0.0, put_p50_us: 0.0, put_p90_us: 0.0, put_p95_us: 0.0, put_p99_us: 0.0,
                                        meta_ops: 0, meta_mean_us: 0.0, meta_p50_us: 0.0, meta_p90_us: 0.0, meta_p99_us: 0.0,
                                        elapsed_s: 0.0,
                                        completed: false,
                                        final_summary: None,
                                        status: 3,  // ERROR
                                        error_message: format!("Connection error: {}", e),
                                        in_prepare_phase: false,
                                        prepare_objects_created: 0,
                                        prepare_objects_total: 0,
                                        prepare_summary: None,
                                        cpu_user_percent: 0.0,
                                        cpu_system_percent: 0.0,
                                        cpu_iowait_percent: 0.0,
                                        cpu_total_percent: 0.0,
                                        agent_timestamp_ns: 0,
                                        sequence: 0,
                                        // v0.8.9: Stage tracking (connection error)
                                        current_stage: 0, stage_name: String::new(), stage_progress_current: 0, stage_progress_total: 0, stage_elapsed_s: 0.0,
                                        // v0.8.14: Concurrency (0 for error messages)
                                        concurrency: 0,
                                        // v0.8.26: Barrier coordination
                                        at_barrier: false,
                                        barrier_name: String::new(),
                                        barrier_sequence: 0,
                                        stage_summary: None,
                                        engine_replay: Vec::new(),
                                        ops_completed: 0, ops_in_flight: 0, ops_left_over: 0,
                                    };

                                    let _ = tx_stats_for_control.send(error_msg).await;
                                }
                                break;
                            }
                            None => {
                                info!("Control reader: Stream ended (controller disconnected gracefully)");
                                break;
                            }
                        }
                    }

                    // Timeout monitoring - only check for hung READY state (awaiting coordinated start)
                    // IMPORTANT: IDLE state has NO timeout - agents wait indefinitely for controllers
                    // This allows agents to run continuously as long-lived services
                    _ = timeout_monitor.tick() => {
                        let current_state = agent_state_reader.get_state().await;
                        let elapsed = last_message_time.elapsed();

                        // v0.8.29: READY state is now AtStage { stage_name: "validated", ready_for_next: true }
                        // Only this state has a timeout - waiting too long for coordinated START
                        // IDLE state: No timeout (agent waits forever for controller)
                        // AtStage { ready_for_next: false }: No timeout (actively executing stage)
                        // Only for the job this connection started.
                        let owns_job = match my_job {
                            Some(j) => agent_state_reader.owns(j).await,
                            None => false,
                        };
                        let timeout_exceeded = owns_job && match &current_state {
                            WorkloadState::AtStage { stage_name, ready_for_next: true, .. }
                                if stage_name == "validated" => elapsed.as_secs() > AGENT_READY_TIMEOUT_SECS,
                            _ => false,  // All other states have no timeout
                        };

                        if timeout_exceeded {
                            error!(
                                "Control reader: Timeout in READY state ({}s since last message, limit {}s) - controller failed to send coordinated START",
                                elapsed.as_secs(),
                                AGENT_READY_TIMEOUT_SECS,
                            );

                            // Send ERROR status
                            let agent_id = agent_state_reader.get_agent_id().await.unwrap_or_else(|| "unknown".to_string());
                            let timeout_msg = LiveStats {
                                agent_id,
                                timestamp_s: 0.0,
                                get_ops: 0, get_bytes: 0, get_mean_us: 0.0, get_p50_us: 0.0, get_p90_us: 0.0, get_p95_us: 0.0, get_p99_us: 0.0,
                                put_ops: 0, put_bytes: 0, put_mean_us: 0.0, put_p50_us: 0.0, put_p90_us: 0.0, put_p95_us: 0.0, put_p99_us: 0.0,
                                meta_ops: 0, meta_mean_us: 0.0, meta_p50_us: 0.0, meta_p90_us: 0.0, meta_p99_us: 0.0,
                                elapsed_s: 0.0,
                                completed: false,
                                final_summary: None,
                                status: 3,  // ERROR
                                error_message: format!("Timeout in READY state after {}s - controller did not send coordinated START", elapsed.as_secs()),
                                in_prepare_phase: false,
                                prepare_objects_created: 0,
                                prepare_objects_total: 0,
                                prepare_summary: None,
                                cpu_user_percent: 0.0,
                                cpu_system_percent: 0.0,
                                cpu_iowait_percent: 0.0,
                                cpu_total_percent: 0.0,
                                agent_timestamp_ns: 0,
                                sequence: 0,
                                // v0.8.9: Stage tracking (timeout)
                                current_stage: 0, stage_name: String::new(), stage_progress_current: 0, stage_progress_total: 0, stage_elapsed_s: 0.0,
                                // v0.8.14: Concurrency (0 for timeout messages)
                                concurrency: 0,
                                // v0.8.26: Barrier coordination
                                at_barrier: false,
                                barrier_name: String::new(),
                                barrier_sequence: 0,
                                stage_summary: None,
                                engine_replay: Vec::new(),
                                ops_completed: 0, ops_in_flight: 0, ops_left_over: 0,
                            };

                            let _ = tx_stats_for_control.send(timeout_msg).await;

                            // Transition to Failed, then immediately back to Idle so agent can accept new connections
                            if let Some(j) = my_job {
                                agent_state_reader.set_error_for(j, "READY state timeout".to_string()).await;
                                agent_state_reader.stop_job(Some(j), "auto-reset after READY timeout").await;
                            }

                            break;
                        }
                    }
                }
            }

            info!("Control reader: Stream ended (controller disconnected)");

            // The stream is gone. Stop and release the job this connection started, if it still
            // owns the agent (normal after a finished job; an abort after a job that was still
            // running). A connection that never had a job accepted, or whose job was replaced
            // by a later one, must not touch the agent.
            debug!(
                "Control reader: completion message sent: {}",
                agent_state_reader.is_completion_sent().await
            );
            match my_job {
                Some(job) => {
                    agent_state_reader
                        .stop_job(Some(job), "the control stream has ended")
                        .await;
                }
                None => info!("Control reader: stream ended, no job was started on it"),
            }
        });

        // Convert stats channel to stream, wrapping each LiveStats in Ok()
        let output_stream = tokio_stream::wrappers::ReceiverStream::new(rx_stats).map(Ok);

        Ok(Response::new(Box::pin(output_stream)))
    }
}

/// Check that the target of `config` can be reached and used.
async fn validate_targets(
    config: &sai3_bench::config::Config,
    agent_id: &str,
) -> Result<sai3_bench::preflight::ValidationSummary, Status> {
    // Run filesystem validation only if target is file:// or direct://
    let fs_path = extract_filesystem_path_from_config(config);
    let summary = if let Some(path) = fs_path {
        sai3_bench::preflight::filesystem::validate_filesystem(
            &path,
            true,              // check_write = true
            Some(1024 * 1024), // require at least 1 MB free space
        )
        .await
        .map_err(|e| {
            error!("Filesystem validation failed: {}", e);
            Status::internal(format!("Filesystem validation error: {}", e))
        })?
    } else {
        // Object storage target — do a quick bucket accessibility check.
        // Pass agent_id so we validate ONLY this agent's own endpoints, not the full
        // global multi_endpoint list (which may cover all agents' buckets).
        let obj_endpoints = extract_object_storage_endpoints_from_config(config, Some(agent_id));
        if !obj_endpoints.is_empty() {
            // Run a write probe only when the workload has PUT/DELETE ops.
            // Skip for GET-only workloads where write permission is irrelevant.
            let has_write_ops = config.workload.iter().any(|w| {
                matches!(
                    w.spec,
                    sai3_bench::config::OpSpec::Put { .. }
                        | sai3_bench::config::OpSpec::Delete { .. }
                )
            });
            sai3_bench::preflight::object_storage::validate_object_storage(
                &obj_endpoints,
                has_write_ops,
            )
            .await
            .map_err(|e| {
                error!("Object storage validation failed: {}", e);
                Status::internal(format!("Object storage validation error: {}", e))
            })?
        } else {
            // No recognizable target found — report as info
            sai3_bench::preflight::ValidationSummary::new(vec![
                sai3_bench::preflight::ValidationResult {
                    level: sai3_bench::preflight::ResultLevel::Info,
                    error_type: None,
                    message: "Skipping filesystem validation (target is object storage)"
                        .to_string(),
                    suggestion: String::new(),
                    details: None,
                    test_phase: "filesystem".to_string(),
                },
            ])
        }
    };
    Ok(summary)
}

/// Op-log file written for a staged (`ExecuteWorkload`) job: `<stem>_<agent_id>.tsv.zst`,
/// where `<stem>` is the configured path without its `.tsv.zst` / `.tsv` suffix.
fn staged_op_log_path(base: &std::path::Path, agent_id: &str) -> std::path::PathBuf {
    if let Some(parent) = base.parent() {
        let filename = base
            .file_name()
            .and_then(|f| f.to_str())
            .unwrap_or("oplog.tsv.zst");
        let base_name = if filename.ends_with(".tsv.zst") {
            filename.strip_suffix(".tsv.zst").unwrap()
        } else if filename.ends_with(".tsv") {
            filename.strip_suffix(".tsv").unwrap()
        } else {
            filename
        };
        parent.join(format!("{}_{}.tsv.zst", base_name, agent_id))
    } else {
        base.join(format!("oplog_{}.tsv.zst", agent_id))
    }
}

/// Op-log file written for a unary `RunWorkload` job: `<stem>-<agent_id><ext>`
/// (e.g. `oplog.tsv.zst` -> `oplog-agent1.tsv.zst`).
fn unary_op_log_path(base: &std::path::Path, agent_id: &str) -> std::path::PathBuf {
    let filename = base
        .file_name()
        .and_then(|f| f.to_str())
        .unwrap_or("oplog.tsv.zst");
    if let Some(parent) = base.parent() {
        let base_name = if filename.ends_with(".tsv.zst") {
            filename.strip_suffix(".tsv.zst").unwrap()
        } else if filename.ends_with(".tsv") {
            filename.strip_suffix(".tsv").unwrap()
        } else {
            filename
        };
        let extension = if filename.ends_with(".tsv.zst") {
            ".tsv.zst"
        } else if filename.ends_with(".tsv") {
            ".tsv"
        } else {
            ""
        };
        parent.join(format!("{}-{}{}", base_name, agent_id, extension))
    } else {
        std::path::PathBuf::from(format!("{}-{}", filename, agent_id))
    }
}

/// One host's part of an engine replay stage: see `sai3_bench::engine_replay::multi`. The controller answers each step
/// when every host has reached it. A stop of the job ends every wait; the replay itself stops, and every operation it
/// began has ended before this returns.
async fn engine_replay_stage(
    stage: &sai3_bench::engine_replay::multi::EngineReplayStage,
    agent_id: &str,
    index: usize,
    hosts: usize,
    tx_stats: &tokio::sync::mpsc::Sender<LiveStats>,
    agent_state: &AgentState,
) -> Result<(), String> {
    use sai3_bench::engine_replay::cli::{prepare, run_engines, Hosts};
    use sai3_bench::engine_replay::multi::*;
    use sai3_bench::engine_replay::virtual_driver::StretchEnds;
    use std::sync::Mutex as StdMutex;
    let fail = |what: &str, e: anyhow::Error| format!("engine replay: {what}: {e:#}");
    let total = stage.args.engines.unwrap_or(1);
    if total < hosts as u32 {
        return Err(format!(
            "engine replay: {total} engines for {hosts} hosts; each host needs at least one"
        ));
    }
    if stage.args.report.is_some() {
        return Err(
            "engine replay: `report` is written by the controller on several hosts; leave it out"
                .to_string(),
        );
    }
    if stage.prefill != Prefill::None && (stage.args.simulate.is_some() || stage.present.is_none())
    {
        return Err(
            "engine replay: `prefill` needs `present` and a target (not `simulate`)".to_string(),
        );
    }
    let range = engine_range(total, hosts as u32, index as u32);
    // Moved returns on each node's own storage must land on another host.
    let per_node = stage.args.moved_share.unwrap_or(0.0) > 0.0
        && stage.args.moved_storage
            == Some(sai3_bench::engine_replay::moved::MovedStorage::PerNode);
    if per_node {
        sai3_bench::engine_replay::moved::check_hosts(total, hosts as u32)
            .map_err(|e| format!("engine replay: {e:#}"))?;
    }
    let to_controller = |m: &ToController| LiveStats {
        agent_id: agent_id.to_string(),
        status: 2,
        engine_replay: encode(m),
        ..Default::default()
    };

    // The controller's messages: states of the others to a watch, steps to a queue. A stop of the job is a refusal.
    let (tx, mut from_controller) = tokio::sync::mpsc::unbounded_channel::<ToAgent>();
    *agent_state
        .engine_replay_tx
        .lock()
        .unwrap_or_else(|e| e.into_inner()) = Some(tx.clone());
    let (remote_tx, remote_rx) = tokio::sync::watch::channel(Remote::Nothing);
    let (stop_tx, stop_rx) = tokio::sync::watch::channel(false);
    let (step_tx, step_rx) = std::sync::mpsc::channel::<ToAgent>();
    let (echo_stats, echo_agent) = (tx_stats.clone(), agent_id.to_string());
    let dispatcher = tokio::spawn(async move {
        loop {
            let message = tokio::select! {
                m = from_controller.recv() => m,
                _ = gate().wait_closed() => Some(ToAgent::Refused("the job was stopped".to_string())),
            };
            let Some(message) = message else { return };
            match message {
                ToAgent::AllDone => {
                    remote_tx.send_replace(Remote::AllDone);
                }
                ToAgent::TooSlow(e) => {
                    remote_tx.send_replace(Remote::TooSlow(e));
                }
                // At once: the time between probe and answer is the uncertainty of this host's clock.
                ToAgent::Probe(sent_ns) => {
                    let echo = ToController::Echo {
                        sent_ns,
                        host_ns: host_clock_ns(),
                    };
                    let stats = LiveStats {
                        agent_id: echo_agent.clone(),
                        status: 2,
                        engine_replay: encode(&echo),
                        ..Default::default()
                    };
                    let _ = echo_stats.send(stats).await;
                }
                // Another host failed: the replay here stops, and so does any wait for a step.
                ToAgent::Failed(why) => {
                    remote_tx.send_replace(Remote::Failed(why.clone()));
                    let _ = step_tx.send(ToAgent::Refused(format!("another host failed: {why}")));
                }
                ToAgent::Refused(why) => {
                    stop_tx.send_replace(true);
                    let _ = step_tx.send(ToAgent::Refused(why));
                    return;
                }
                other => {
                    let _ = step_tx.send(other);
                }
            }
        }
    });
    let steps = Arc::new(StdMutex::new(step_rx));
    // The next step, in a blocking thread.
    let next_step = {
        let steps = Arc::clone(&steps);
        move || -> anyhow::Result<ToAgent> {
            let steps = steps.lock().unwrap_or_else(|e| e.into_inner());
            match steps.recv() {
                Ok(ToAgent::Refused(why)) => anyhow::bail!("refused: {why}"),
                Ok(m) => Ok(m),
                Err(_) => anyhow::bail!("the controller is gone"),
            }
        }
    };
    let ask = |next: &(dyn Fn() -> anyhow::Result<ToAgent> + Send + Sync)| -> anyhow::Result<()> {
        match next()? {
            ToAgent::Proceed => Ok(()),
            other => anyhow::bail!("unexpected message {other:?}"),
        }
    };
    let blocking = |f: Box<dyn FnOnce() -> anyhow::Result<()> + Send>| async move {
        sai3_bench::job_gate::spawn_blocking(f)
            .await
            .map_err(|e| anyhow::anyhow!("{e}"))?
    };

    let result: anyhow::Result<()> = async {
        // 1. Same trace and program everywhere.
        let op_log = stage.op_log.clone();
        let sha = tokio::task::spawn_blocking(move || file_sha256(&op_log)).await??;
        let identity = HostIdentity {
            agent: agent_id.to_string(),
            trace_sha256: sha,
            version: env!("CARGO_PKG_VERSION").to_string(),
            build: sai3_bench::constants::BUILD_ID.to_string(),
        };
        tx_stats
            .send(to_controller(&ToController::Identity(identity)))
            .await?;
        let next = next_step.clone();
        blocking(Box::new(move || ask(&next))).await?;

        // 2. The trace, and the objects present at each start.
        let (op_log, target, args) = (
            stage.op_log.clone(),
            stage.target.clone(),
            stage.args.clone(),
        );
        let prepared = tokio::task::spawn_blocking(move || {
            prepare(&op_log, target.is_some(), false, false, &args)
        })
        .await??
        .ok_or_else(|| anyhow::anyhow!("nothing to replay"))?;
        let prepared = Arc::new(prepared);
        let writes_here = match stage.prefill {
            Prefill::None => None,
            Prefill::PerHost => Some(Some(range.clone())),
            Prefill::OneHost => (index == 0).then_some(None),
        };
        if let Some(only) = writes_here {
            let present = stage.present.clone().expect("checked");
            let target = stage
                .target
                .clone()
                .ok_or_else(|| anyhow::anyhow!("prefill needs a target"))?;
            let a = &stage.args;
            let prefill_args = sai3_bench::engine_replay::prefill::PrefillArgs {
                present,
                target,
                engines: total,
                start_from: a.start_from,
                start_to: a.start_to,
                clear: false,
                op_log: None,
                writes_at_once: sai3_bench::constants::PREFILL_WRITES_AT_ONCE,
                only,
                gpus_per_engine: a.gpus_per_engine,
                store_ranks: a.store_ranks,
            };
            blocking(Box::new(move || {
                sai3_bench::engine_replay::prefill::run_cli(prefill_args)
            }))
            .await?;
        }
        tx_stats
            .send(to_controller(&ToController::PrefillDone))
            .await?;
        let next = next_step.clone();
        blocking(Box::new(move || ask(&next))).await?;

        // 3. The replay, in a thread of its own; the job is not over before it is.
        let (local_tx, mut local_rx) = tokio::sync::mpsc::unbounded_channel::<LocalEvent>();
        let forward = {
            let tx_stats = tx_stats.clone();
            let agent_id = agent_id.to_string();
            tokio::spawn(async move {
                while let Some(e) = local_rx.recv().await {
                    let m = match e {
                        LocalEvent::StretchDone => ToController::StretchDone,
                        LocalEvent::TooSlow(engine) => ToController::TooSlow(engine),
                        LocalEvent::Failed(why) => ToController::Failed(why),
                        LocalEvent::Progress(p) => ToController::Progress(p),
                    };
                    let stats = LiveStats {
                        agent_id: agent_id.clone(),
                        status: 2,
                        engine_replay: encode(&m),
                        ..Default::default()
                    };
                    if tx_stats.send(stats).await.is_err() {
                        return;
                    }
                }
            })
        };
        let tx_blocking = tx_stats.clone();
        let agent = agent_id.to_string();
        let (target, args, p) = (
            stage.target.clone(),
            stage.args.clone(),
            Arc::clone(&prepared),
        );
        let only = range.clone();
        let next = next_step.clone();
        let outcome =
            sai3_bench::job_gate::spawn_blocking(move || -> anyhow::Result<HostResult> {
                let say = |m: &ToController| {
                    let stats = LiveStats {
                        agent_id: agent.clone(),
                        status: 2,
                        engine_replay: encode(m),
                        ..Default::default()
                    };
                    tx_blocking
                        .blocking_send(stats)
                        .map_err(|_| anyhow::anyhow!("the controller is gone"))
                };
                let combine = |mine: StretchEnds| -> anyhow::Result<StretchEnds> {
                    say(&ToController::StretchEnds(mine))?;
                    match next()? {
                        ToAgent::Combined(all) => Ok(all),
                        other => anyhow::bail!("unexpected message {other:?}"),
                    }
                };
                let start_next = next.clone();
                let start_say = {
                    let tx = tx_blocking.clone();
                    let agent = agent.clone();
                    move || -> anyhow::Result<i64> {
                        let stats = LiveStats {
                            agent_id: agent,
                            status: 2,
                            engine_replay: encode(&ToController::Prepared),
                            ..Default::default()
                        };
                        tx.blocking_send(stats)
                            .map_err(|_| anyhow::anyhow!("the controller is gone"))?;
                        match start_next()? {
                            ToAgent::StartAt(at) => Ok(at),
                            other => anyhow::bail!("unexpected message {other:?}"),
                        }
                    }
                };
                let hosts = Hosts::Several {
                    link: HostLink {
                        to_others: local_tx,
                        from_others: remote_rx,
                    },
                    combine: &combine,
                    interrupt: stop_rx,
                    start: Box::new(start_say),
                };
                let (runs, ending, _) = run_engines(&p, only.clone(), target, &args, hosts)?;
                Ok(HostResult {
                    agent: agent.clone(),
                    first_engine: *only.start(),
                    last_engine: *only.end(),
                    runs,
                    error: ending.error,
                    direct_io: ending.direct_io,
                    cannot_keep_up: ending.cannot_keep_up,
                    started_at_ns: ending.started_at_ns,
                    skipped_rows: p.trace.skipped_rows,
                    clock_offset_ns: None,
                    clock_uncertainty_ns: None,
                })
            })
            .await
            .map_err(|e| anyhow::anyhow!("the replay crashed: {e}"))??;
        // The replay has dropped its end of the channel: what it said last (too slow, failed) is passed on before the
        // forwarder ends.
        let _ = forward.await;

        // 4. Everything the engines did, to the controller.
        for part in result_parts(&outcome)? {
            tx_stats.send(to_controller(&part)).await?;
        }
        Ok(())
    }
    .await;
    // A failure here (not one of another host, nor a refusal) stops the others too.
    if let Err(e) = &result {
        let why = format!("{e:#}");
        if !why.contains("another host failed") && !why.starts_with("refused:") {
            let _ = tx_stats
                .send(to_controller(&ToController::Failed(why)))
                .await;
        }
    }
    *agent_state
        .engine_replay_tx
        .lock()
        .unwrap_or_else(|e| e.into_inner()) = None;
    dispatcher.abort();
    drop(tx);
    result.map_err(|e| fail("this host", e))
}

// Phase 2b: YAML-driven stage execution workflow
// Executes stages in order, checking completion criteria and transitioning state
#[allow(dead_code)] // Will be used when stages are configured
#[allow(clippy::too_many_arguments)]
async fn execute_stages_workflow(
    stages: Vec<sai3_bench::config::StageConfig>,
    mut config: sai3_bench::config::Config,
    agent_state: AgentState,
    tracker: Arc<sai3_bench::live_stats::LiveStatsTracker>,
    _tx_done: tokio::sync::mpsc::Sender<Result<sai3_bench::workload::Summary, String>>,
    tx_prepare: tokio::sync::mpsc::Sender<sai3_bench::workload::PrepareMetrics>,
    tx_stats: tokio::sync::mpsc::Sender<LiveStats>, // v0.8.26: For barrier coordination
    agent_id: String,
    agent_index: usize,
    num_agents: usize,
    shared_storage: bool,
    job: u64,
) -> Result<sai3_bench::workload::Summary, String> {
    info!(
        "Starting YAML-driven stage workflow with {} stages",
        stages.len()
    );

    // v0.8.60: Create results directory for metadata cache and stage outputs
    let results_base = std::env::temp_dir();
    let timestamp = chrono::Local::now().format("%Y%m%d-%H%M");
    let results_dir_name = format!("sai3-agent-{}-{}", timestamp, agent_id);
    let results_dir = results_base.join(&results_dir_name);
    if let Err(e) = std::fs::create_dir_all(&results_dir) {
        warn!("Failed to create results directory (cache disabled): {}", e);
    }
    info!("📁 Agent results directory: {}", results_dir.display());

    // Wire tracker into config
    config.live_stats_tracker = Some(tracker.clone());

    // Storage for prepared objects (needed for cleanup stages)
    let mut prepared_objects: Vec<sai3_bench::prepare::PreparedObject> = Vec::new();
    let mut tree_manifest = None; // Type inferred from prepare_objects return

    // v0.8.87: Pre-synthesize TreeManifest from directory_structure config when there is no
    // prepare stage in the stage list.  This enables "GET-only" runs after data has already
    // been written by a previous prepare+execute run — without performing any object listing.
    //
    // Why this is safe:
    //   • Object names are deterministic: they follow the dir_mask / file naming pattern
    //     in directory_structure, so we can compute every path with pure arithmetic.
    //   • DirectoryTree::new() is O(1) relative to storage — pure in-memory computation
    //     that completes in milliseconds even for 50 M objects.
    //   • workload::run() selects files via PathSelector when tree_manifest.is_some(),
    //     which means prefetch_uris_multi_backend (the GCS listing call) is bypassed
    //     entirely during the execute stage.
    //
    // Without this fix: tree_manifest stays None → workload falls back to listing GCS
    // using the full glob URI (e.g. "gs://bucket/prefix/scan.d*_w*.dir/**/*") → listing
    // with a wildcard prefix returns 0 results in < 100 ms → "No URIs found" error,
    // even though the objects exist.  For very large datasets a listing would take hours.
    let has_prepare_stage = stages.iter().any(|s| {
        matches!(
            &s.config,
            sai3_bench::config::StageSpecificConfig::Prepare { .. }
        )
    });
    if !has_prepare_stage {
        if let Some(ref prepare_cfg) = config.prepare {
            if let Some(ref dir_config) = prepare_cfg.directory_structure {
                info!(
                    "No prepare stage in workflow — synthesizing TreeManifest from \
                       directory_structure config (no object listing needed)"
                );
                match sai3_bench::directory_tree::DirectoryTree::new(dir_config.clone()) {
                    Ok(tree) => {
                        let manifest = sai3_bench::directory_tree::TreeManifest::from_tree(&tree);
                        info!(
                            "TreeManifest synthesized: {} dirs, {} files \
                               (width={}, depth={}, files_per_dir={})",
                            manifest.total_dirs,
                            manifest.total_files,
                            dir_config.width,
                            dir_config.depth,
                            dir_config.files_per_dir
                        );
                        tree_manifest = Some(manifest);
                    }
                    Err(e) => {
                        // Non-fatal: log the warning and continue; workload::run() will
                        // attempt GCS listing as the fallback (which may fail for large
                        // buckets with wildcard patterns, but gives a clear error).
                        warn!(
                            "Failed to synthesize TreeManifest from directory_structure: {} \
                               — falling back to object listing (may be slow or fail for \
                               large buckets)",
                            e
                        );
                    }
                }
            }
        }
    }

    // Iterate through stages in order.
    // Stage index 0 is always reserved for pre-flight; YAML stages start at 1.
    for (i, stage) in stages.iter().enumerate() {
        let stage_index = i + 1; // 0 = preflight, 1+ = YAML stages
        info!(
            "=== Stage {}/{}: {} ===",
            stage_index,
            stages.len(),
            stage.name
        );

        // Transition to AtStage (ready_for_next=false, executing)
        let at_stage = WorkloadState::AtStage {
            stage_index,
            stage_name: stage.name.clone(),
            ready_for_next: false,
        };

        if let Err(e) = agent_state
            .transition_for(job, at_stage, &format!("starting stage {}", stage.name))
            .await
        {
            error!("Failed to transition to AtStage: {}", e);
            return Err(format!("State transition failed: {}", e));
        }

        // v0.8.27: Reset stats for this stage to get accurate per-stage metrics
        let live_stage = match &stage.config {
            sai3_bench::config::StageSpecificConfig::Prepare { .. } => {
                sai3_bench::live_stats::WorkloadStage::Prepare
            }
            sai3_bench::config::StageSpecificConfig::Execute { .. } => {
                sai3_bench::live_stats::WorkloadStage::Workload
            }
            sai3_bench::config::StageSpecificConfig::Cleanup { .. } => {
                sai3_bench::live_stats::WorkloadStage::Cleanup
            }
            sai3_bench::config::StageSpecificConfig::Custom { .. } => {
                sai3_bench::live_stats::WorkloadStage::Custom
            }
            sai3_bench::config::StageSpecificConfig::Hybrid { .. } => {
                sai3_bench::live_stats::WorkloadStage::Custom
            }
            sai3_bench::config::StageSpecificConfig::Validation
            | sai3_bench::config::StageSpecificConfig::EngineReplay(_) => {
                sai3_bench::live_stats::WorkloadStage::Custom
            }
        };
        tracker.reset_for_stage(&stage.name, live_stage);

        // v0.8.28: Capture per-bucket histogram data from stage execution
        // This is used to create per-size-bucket rows in the TSV output (matching legacy format)
        let mut stage_get_hists: Option<sai3_bench::metrics::OpHists> = None;
        let mut stage_put_hists: Option<sai3_bench::metrics::OpHists> = None;
        let mut stage_meta_hists: Option<sai3_bench::metrics::OpHists> = None;
        let mut stage_get_bins: Option<sai3_bench::workload::SizeBins> = None;
        let mut stage_put_bins: Option<sai3_bench::workload::SizeBins> = None;
        let mut stage_meta_bins: Option<sai3_bench::workload::SizeBins> = None;
        let mut stage_direct = DirectTransfers::default();

        // Execute stage based on type. A stage with `timeout_secs` that runs longer fails (B-005); none by default.
        let stage_body = async {
            match &stage.config {
                sai3_bench::config::StageSpecificConfig::Prepare { .. } => {
                    info!("Executing PREPARE stage: {}", stage.name);

                    // Execute prepare logic (similar to existing prepare phase)
                    if let Some(ref prepare_config) = config.prepare {
                        use sai3_bench::live_stats::WorkloadStage;
                        let expected_objects: u64 =
                            prepare_config.ensure_objects.iter().map(|e| e.count).sum();
                        tracker.set_stage(WorkloadStage::Prepare, expected_objects);

                        use std::collections::HashMap;
                        use std::sync::{Arc as StdArc, Mutex as StdMutex};
                        let prepare_multi_ep_cache: sai3_bench::workload::MultiEndpointCache =
                            StdArc::new(StdMutex::new(HashMap::new()));

                        match sai3_bench::workload::prepare_objects(
                            prepare_config,
                            Some(&config.workload),
                            Some(tracker.clone()),
                            config.multi_endpoint.as_ref(),
                            &prepare_multi_ep_cache,
                            config.concurrency,
                            agent_index,
                            num_agents,
                            shared_storage,
                            if config.enable_metadata_cache {
                                Some(&results_dir)
                            } else {
                                None
                            }, // v0.8.89: Conditional metadata cache
                            if config.enable_metadata_cache {
                                Some(&config)
                            } else {
                                None
                            }, // v0.8.89: Conditional cache hash
                        )
                        .await
                        {
                            Ok((prepared, manifest, prepare_metrics)) => {
                                let failed = prepare_metrics.check_some_success();
                                info!("Prepare stage complete: {} objects", prepared.len());
                                prepared_objects = prepared;
                                tree_manifest = manifest;

                                // v0.8.28: Capture per-bucket histogram data for stage summary
                                // PREPARE only has PUT ops (object creation)
                                stage_put_hists = Some(prepare_metrics.put_hists.clone());
                                stage_put_bins = Some(prepare_metrics.put_bins.clone());

                                // v0.8.90: Write per-agent populate ledger (always-on, before send which moves prepare_metrics)
                                let ledger_row = sai3_bench::populate_ledger::LedgerRow {
                                    timestamp: chrono::Utc::now().to_rfc3339(),
                                    test_name: "distributed".to_string(),
                                    agent_id: agent_id.clone(),
                                    stage: stage.name.clone(),
                                    objects_created: prepare_metrics.objects_created,
                                    objects_existed: prepare_metrics.objects_existed,
                                    total_bytes: prepare_metrics.put.bytes,
                                    wall_seconds: prepare_metrics.wall_seconds,
                                };
                                if let Err(e) = sai3_bench::populate_ledger::append_row(
                                    &results_dir,
                                    &ledger_row,
                                ) {
                                    warn!("Failed to write populate ledger: {}", e);
                                } else {
                                    info!(
                                        "Populate ledger: {} objects, {} bytes (avg {:.0} bytes/obj)",
                                        ledger_row.objects_created,
                                        ledger_row.total_bytes,
                                        ledger_row.avg_bytes()
                                    );
                                }

                                // Send prepare metrics via channel (for legacy flow compatibility)
                                let _ = tx_prepare.send(prepare_metrics).await;
                                // After the ledger and the metrics are out.
                                failed.map_err(|e| {
                                    format!("Prepare stage '{}' failed: {:#}", stage.name, e)
                                })?;
                                // NOTE: Do NOT reset tracker here - stats must persist until
                                // stage summary is computed at barrier. reset_for_stage() at
                                // the start of the NEXT stage will clear stats.
                            }
                            Err(e) => {
                                return Err(format!(
                                    "Prepare stage '{}' failed: {:#}",
                                    stage.name, e
                                ));
                            }
                        }
                    } else {
                        warn!(
                            "PREPARE stage '{}' configured but config.prepare is None",
                            stage.name
                        );
                    }
                }

                sai3_bench::config::StageSpecificConfig::Execute { duration } => {
                    info!(
                        "Executing EXECUTE stage: {} (duration: {:?})",
                        stage.name, duration
                    );

                    // Set stage for progress tracking
                    use sai3_bench::live_stats::WorkloadStage;
                    tracker.set_stage(WorkloadStage::Workload, 0); // time-based

                    // The op-log session was started when the job was accepted (control reader) and
                    // stays active across stages and jobs; it is finalized once at agent shutdown.

                    // Override config.duration with stage duration
                    // NOTE: This is stage-local — the timer will be reset fresh inside workload::run()
                    // using Instant::now() at call time, independent of any previous stage elapsed time.
                    config.duration = *duration;
                    let exec_drain_budget = sai3_bench::job_gate::op_limit().as_secs()
                        + sai3_bench::constants::WORKER_DRAIN_MARGIN_SECS;
                    info!(
                        "⏱  Execute stage timer reset: duration={:.1}s, drain_budget={}s, \
                           total_max_wall={:.1}s (timer starts NOW inside workload::run)",
                        duration.as_secs_f64(),
                        exec_drain_budget,
                        duration.as_secs_f64() + exec_drain_budget as f64,
                    );

                    // Run workload
                    let exec_start = std::time::Instant::now();
                    match sai3_bench::workload::run(&config, tree_manifest.clone()).await {
                        Ok(summary) => {
                            info!(
                                "Execute stage complete in {:.1}s (configured: {:.1}s)",
                                exec_start.elapsed().as_secs_f64(),
                                duration.as_secs_f64()
                            );

                            // v0.8.28: Capture per-bucket histogram data for stage summary
                            // EXECUTE has GET, PUT, and META ops
                            stage_get_hists = Some(summary.get_hists.clone());
                            stage_put_hists = Some(summary.put_hists.clone());
                            stage_meta_hists = Some(summary.meta_hists.clone());
                            stage_get_bins = Some(summary.get_bins.clone());
                            stage_put_bins = Some(summary.put_bins.clone());
                            stage_meta_bins = Some(summary.meta_bins.clone());
                            stage_direct = summary.direct_transfers;
                        }
                        Err(e) => {
                            error!(
                                "Execute stage '{}' failed after {:.1}s: {:#}",
                                stage.name,
                                exec_start.elapsed().as_secs_f64(),
                                e
                            );
                            return Err(format!("Execute stage '{}' failed: {:#}", stage.name, e));
                        }
                    }
                }

                sai3_bench::config::StageSpecificConfig::Cleanup { .. } => {
                    info!("Executing CLEANUP stage: {}", stage.name);

                    use sai3_bench::live_stats::WorkloadStage;
                    tracker.set_stage(WorkloadStage::Cleanup, prepared_objects.len() as u64);

                    if let Some(ref prepare_config) = config.prepare {
                        let cleanup_mode = prepare_config.cleanup_mode;

                        if let Err(e) = sai3_bench::cleanup::cleanup_prepared_objects(
                            &prepared_objects,
                            tree_manifest.as_ref(),
                            agent_index,
                            num_agents,
                            cleanup_mode,
                            Some(tracker.clone()),
                        )
                        .await
                        {
                            return Err(format!("Cleanup stage '{}' failed: {:#}", stage.name, e));
                        }

                        info!("Cleanup stage complete");
                    } else {
                        warn!(
                            "CLEANUP stage '{}' configured but config.prepare is None",
                            stage.name
                        );
                    }
                }

                sai3_bench::config::StageSpecificConfig::Custom { command, args } => {
                    info!(
                        "Executing CUSTOM stage: {} (command: {} {:?})",
                        stage.name, command, args
                    );

                    use sai3_bench::live_stats::WorkloadStage;
                    tracker.set_stage(WorkloadStage::Custom, 0);

                    // Execute custom command
                    let mut own = tokio::process::Command::new(command);
                    own.args(args);
                    let output = gate().run_command(own).await.map_err(|e| {
                        format!("Custom command '{}' failed to execute: {}", command, e)
                    })?;

                    if !output.status.success() {
                        let stderr = String::from_utf8_lossy(&output.stderr);
                        return Err(format!(
                            "Custom command '{}' exited with status {}: {}",
                            command, output.status, stderr
                        ));
                    }

                    let stdout = String::from_utf8_lossy(&output.stdout);
                    if !stdout.is_empty() {
                        info!("Custom command output: {}", stdout.trim());
                    }

                    info!("Custom stage complete");
                }

                sai3_bench::config::StageSpecificConfig::Hybrid {
                    max_duration,
                    expected_tasks,
                } => {
                    info!(
                        "Executing HYBRID stage: {} (max_duration: {:?}, expected_tasks: {:?})",
                        stage.name, max_duration, expected_tasks
                    );

                    // Hybrid stage: prepare (if needed) + execute + cleanup (if needed)
                    // For now, just run execute portion with optional duration override
                    use sai3_bench::live_stats::WorkloadStage;
                    tracker.set_stage(WorkloadStage::Workload, expected_tasks.unwrap_or(0) as u64);

                    // Override duration if specified
                    if let Some(duration) = max_duration {
                        config.duration = *duration;
                    }

                    // Run workload
                    match sai3_bench::workload::run(&config, tree_manifest.clone()).await {
                        Ok(summary) => {
                            stage_direct = summary.direct_transfers;
                            info!("Hybrid stage complete");
                        }
                        Err(e) => {
                            return Err(format!("Hybrid stage '{}' failed: {:#}", stage.name, e));
                        }
                    }
                }

                sai3_bench::config::StageSpecificConfig::EngineReplay(replay) => {
                    info!("Executing ENGINE REPLAY stage: {}", stage.name);
                    engine_replay_stage(
                        replay,
                        &agent_id,
                        agent_index,
                        num_agents,
                        &tx_stats,
                        &agent_state,
                    )
                    .await?;
                    info!("Engine replay stage complete");
                }

                sai3_bench::config::StageSpecificConfig::Validation => {
                    info!(
                        "Executing VALIDATION stage: {} (timeout: {:?}s)",
                        stage.name, stage.timeout_secs
                    );

                    // v0.8.88: Query KV-cache checkpoint per ensure_objects spec and report
                    // coverage.  This adds observability without changing the pass/fail
                    // outcome (validation is still barrier-only at this point).
                    if let Some(ref prepare_config) = config.prepare {
                        let config_hash = sai3_bench::metadata_cache::generate_config_hash(&config);
                        for (spec_idx, spec) in prepare_config.ensure_objects.iter().enumerate() {
                            let multi_endpoint_uris = config
                                .multi_endpoint
                                .as_ref()
                                .map(|cfg| cfg.endpoints.as_slice());
                            match spec.get_base_uri(multi_endpoint_uris) {
                                Ok(endpoint_uri) => {
                                    match sai3_bench::metadata_cache::query_checkpoint_coverage(
                                        &endpoint_uri,
                                        Some(agent_index),
                                        &config_hash,
                                        spec.count,
                                    )
                                    .await
                                    {
                                        Ok(Some(cov)) => {
                                            if cov.covers_all {
                                                info!("  ✅ Spec[{}] KV cache: {}/{} objects Created (covers all)",
                                                    spec_idx, cov.created_count, spec.count);
                                            } else {
                                                warn!("  ⚠️  Spec[{}] KV cache: {}/{} Created, {}/{} Planned, {}/{} Failed",
                                                    spec_idx,
                                                    cov.created_count, spec.count,
                                                    cov.planned_count, spec.count,
                                                    cov.failed_count, spec.count);
                                            }
                                        }
                                        Ok(None) => {
                                            info!("  ℹ️  Spec[{}] No checkpoint found at {} — listing will run at prepare time",
                                                spec_idx, endpoint_uri);
                                        }
                                        Err(e) => {
                                            warn!(
                                                "  ⚠️  Spec[{}] Checkpoint query error (non-fatal): {}",
                                                spec_idx, e
                                            );
                                        }
                                    }
                                }
                                Err(e) => {
                                    warn!(
                                        "  ⚠️  Spec[{}] Could not determine endpoint URI: {}",
                                        spec_idx, e
                                    );
                                }
                            }
                        }
                    }

                    info!("Validation stage complete (pre-flight checks already passed)");
                }
            }
            Ok::<(), String>(())
        };
        match stage.timeout_secs {
            Some(secs) => {
                match tokio::time::timeout(std::time::Duration::from_secs(secs), stage_body).await {
                    Ok(result) => result?,
                    Err(_) => {
                        return Err(format!(
                            "Stage '{}' exceeded its time limit of {} s (timeout_secs)",
                            stage.name, secs
                        ))
                    }
                }
            }
            None => stage_body.await?,
        }

        // Check completion criteria
        match stage.completion {
            sai3_bench::config::CompletionCriteria::Duration => {
                // Duration-based stages complete naturally via workload::run() timeout
                info!("Stage '{}' completed via Duration criteria", stage.name);
            }
            sai3_bench::config::CompletionCriteria::TasksDone => {
                // Task-based stages (prepare/cleanup) complete when all tasks finish
                let snapshot = tracker.snapshot();
                let total_ops = snapshot.get_ops + snapshot.put_ops + snapshot.meta_ops;
                info!(
                    "Stage '{}' completed via TasksDone criteria ({} ops)",
                    stage.name, total_ops
                );
            }
            sai3_bench::config::CompletionCriteria::ScriptExit => {
                // Custom stages complete when script exits (already handled above)
                info!("Stage '{}' completed via ScriptExit criteria", stage.name);
            }
            sai3_bench::config::CompletionCriteria::ValidationPassed => {
                // Validation stages complete when checks pass
                // For now, assume validation passed if we got here without error
                info!(
                    "Stage '{}' completed via ValidationPassed criteria",
                    stage.name
                );
            }
            sai3_bench::config::CompletionCriteria::DurationOrTasks => {
                // Hybrid criterion - whichever completes first
                let snapshot = tracker.snapshot();
                let total_ops = snapshot.get_ops + snapshot.put_ops + snapshot.meta_ops;
                info!(
                    "Stage '{}' completed via DurationOrTasks criteria ({} ops, {:?} elapsed)",
                    stage.name, total_ops, snapshot.elapsed
                );
            }
        }

        // Transition to ready_for_next=true (at barrier)
        let ready_state = WorkloadState::AtStage {
            stage_index,
            stage_name: stage.name.clone(),
            ready_for_next: true,
        };

        if let Err(e) = agent_state
            .transition_for(
                job,
                ready_state,
                &format!("stage {} complete, at barrier", stage.name),
            )
            .await
        {
            error!("Failed to transition to ready state: {}", e);
            return Err(format!("State transition failed: {}", e));
        }

        info!(
            "Stage {}/{} complete, waiting at barrier",
            stage_index,
            stages.len()
        );

        // v0.8.27: Compute stage summary before barrier wait
        // This ensures stats are captured and sent immediately, preventing data loss
        let stage_snapshot = tracker.snapshot();
        let stage_type = match &stage.config {
            sai3_bench::config::StageSpecificConfig::Prepare { .. } => "prepare",
            sai3_bench::config::StageSpecificConfig::Execute { .. } => "execute",
            sai3_bench::config::StageSpecificConfig::Cleanup { .. } => "cleanup",
            sai3_bench::config::StageSpecificConfig::Custom { .. } => "custom",
            sai3_bench::config::StageSpecificConfig::Hybrid { .. } => "hybrid",
            sai3_bench::config::StageSpecificConfig::Validation => "validation",
            sai3_bench::config::StageSpecificConfig::EngineReplay(_) => "engine_replay",
        };

        // v0.8.28: Serialize per-bucket histograms for accurate aggregation
        // This matches the legacy format with 9 size buckets per operation type
        let serialize_ophists = |ophists: &sai3_bench::metrics::OpHists| -> Vec<u8> {
            use hdrhistogram::serialization::{Serializer, V2Serializer};
            let mut serializer = V2Serializer::new();
            let mut bytes = Vec::new();
            for bucket_hist in ophists.buckets.iter() {
                let hist = bucket_hist.lock().unwrap();
                if let Err(e) = serializer.serialize(&*hist, &mut bytes) {
                    warn!("Failed to serialize histogram bucket: {}", e);
                }
            }
            bytes
        };

        // Convert SizeBins to proto SizeBins
        let convert_size_bins =
            |bins: &sai3_bench::workload::SizeBins| -> crate::pb::iobench::SizeBins {
                use crate::pb::iobench::{SizeBins as ProtoSizeBins, SizeBucketData};
                let mut buckets = Vec::new();
                for (idx, (ops, bytes)) in &bins.by_bucket {
                    buckets.push(SizeBucketData {
                        bucket_idx: *idx as u32,
                        ops: *ops,
                        bytes: *bytes,
                    });
                }
                ProtoSizeBins { buckets }
            };

        // Serialize histograms - prefer captured per-bucket data, fall back to tracker
        let (hist_get, hist_put, hist_meta) =
            if stage_get_hists.is_some() || stage_put_hists.is_some() {
                // Use captured per-bucket histograms from Summary/PrepareMetrics
                let get = stage_get_hists
                    .as_ref()
                    .map(serialize_ophists)
                    .unwrap_or_default();
                let put = stage_put_hists
                    .as_ref()
                    .map(serialize_ophists)
                    .unwrap_or_default();
                let meta = stage_meta_hists
                    .as_ref()
                    .map(serialize_ophists)
                    .unwrap_or_default();
                (get, put, meta)
            } else {
                // Fall back to tracker's single histograms (for stages without Summary)
                tracker.serialize_histograms().unwrap_or_else(|e| {
                    warn!("Failed to serialize stage histograms: {}", e);
                    (Vec::new(), Vec::new(), Vec::new())
                })
            };

        // Convert captured size bins to proto format
        let proto_get_bins = stage_get_bins.as_ref().map(convert_size_bins);
        let proto_put_bins = stage_put_bins.as_ref().map(convert_size_bins);
        let proto_meta_bins = stage_meta_bins.as_ref().map(convert_size_bins);

        let stage_summary = StageSummary {
            stage_index: stage_index as u32,
            stage_name: stage.name.clone(),
            stage_type: stage_type.to_string(),
            wall_seconds: stage_snapshot.stage_elapsed_s,
            get_ops: stage_snapshot.get_ops,
            get_bytes: stage_snapshot.get_bytes,
            put_ops: stage_snapshot.put_ops,
            put_bytes: stage_snapshot.put_bytes,
            meta_ops: stage_snapshot.meta_ops,
            errors: 0, // Not tracked - LiveStatsTracker has no error counters (future: add to tracker)
            get: Some(OpAggregateMetrics {
                bytes: stage_snapshot.get_bytes,
                ops: stage_snapshot.get_ops,
                mean_us: stage_snapshot.get_mean_us,
                p50_us: stage_snapshot.get_p50_us,
                p95_us: stage_snapshot.get_p95_us,
                p99_us: stage_snapshot.get_p99_us,
            }),
            put: Some(OpAggregateMetrics {
                bytes: stage_snapshot.put_bytes,
                ops: stage_snapshot.put_ops,
                mean_us: stage_snapshot.put_mean_us,
                p50_us: stage_snapshot.put_p50_us,
                p95_us: stage_snapshot.put_p95_us,
                p99_us: stage_snapshot.put_p99_us,
            }),
            meta: Some(OpAggregateMetrics {
                bytes: 0, // META has no bytes
                ops: stage_snapshot.meta_ops,
                mean_us: stage_snapshot.meta_mean_us,
                p50_us: stage_snapshot.meta_p50_us,
                p95_us: stage_snapshot.meta_p95_us,
                p99_us: stage_snapshot.meta_p99_us,
            }),
            histogram_get: hist_get,
            histogram_put: hist_put,
            histogram_meta: hist_meta,
            // v0.8.28: Per-bucket size tracking (ops and bytes per size bucket)
            get_bins: proto_get_bins,
            put_bins: proto_put_bins,
            meta_bins: proto_meta_bins,
            endpoint_stats: Vec::new(), // Not tracked - LiveStatsTracker has no per-endpoint data (future: add endpoint tracking)
            direct_transfers: Some(direct_transfers_to_proto(stage_direct)),
        };

        info!(
            "Stage '{}' summary: {} GET ops, {} PUT ops, {} META ops in {:.2}s",
            stage.name,
            stage_snapshot.get_ops,
            stage_snapshot.put_ops,
            stage_snapshot.meta_ops,
            stage_snapshot.stage_elapsed_s
        );

        // v0.8.61: Barrier coordination implementation
        // Phase 3: Wait for controller to release barrier before proceeding to next stage
        // CRITICAL: The barrier ID must be 0-based across YAML stages so it matches
        // the controller's own 0-based barrier counter.  The stage_index is offset by 1
        // (preflight = 0, YAML stages = 1+), so subtract 1 to get the barrier counter.
        let barrier_index = (stage_index as u32).saturating_sub(1); // 0-based barrier counter
        let mut barrier_sequence = 0u32;

        // Get configurable barrier timeout from stage config or use default
        let barrier_timeout_secs = stage
            .barrier
            .as_ref()
            .map(|b| b.agent_barrier_timeout)
            .unwrap_or(120); // Default 2 minutes if no barrier config
        let barrier_timeout = std::time::Duration::from_secs(barrier_timeout_secs);
        let max_barrier_retries = 5;

        // Subscribe to barrier release notifications
        let mut barrier_rx = agent_state.subscribe_barrier_release();

        // Barrier waiting loop with timeout and retry
        let mut barrier_released = false;
        for retry in 0..=max_barrier_retries {
            if retry > 0 {
                warn!(
                    "Barrier retry {}/{} for stage {} (sequence {})",
                    retry, max_barrier_retries, barrier_index, barrier_sequence
                );
            }

            // Send barrier-ready notification to controller via LiveStats
            // Include stage_summary only on first send (not retries) to avoid duplicate processing
            let snapshot = tracker.snapshot();
            let barrier_stats = LiveStats {
                agent_id: agent_id.clone(),
                timestamp_s: snapshot.elapsed.as_secs_f64(),
                elapsed_s: snapshot.elapsed.as_secs_f64(),
                status: 2, // RUNNING
                at_barrier: true,
                barrier_name: String::new(), // EMPTY - not used, only barrier_sequence matters
                barrier_sequence: barrier_index, // Stage index IS the barrier ID
                // The figures of the stage that has just ended, complete: the controller shows them until the next
                // message. Its time is the time of the stage; the clock of the tracker goes on at the barrier.
                get_ops: snapshot.get_ops,
                get_bytes: snapshot.get_bytes,
                get_mean_us: snapshot.get_mean_us as f64,
                get_p50_us: snapshot.get_p50_us as f64,
                get_p90_us: snapshot.get_p90_us as f64,
                get_p95_us: snapshot.get_p95_us as f64,
                get_p99_us: snapshot.get_p99_us as f64,
                put_ops: snapshot.put_ops,
                put_bytes: snapshot.put_bytes,
                put_mean_us: snapshot.put_mean_us as f64,
                put_p50_us: snapshot.put_p50_us as f64,
                put_p90_us: snapshot.put_p90_us as f64,
                put_p95_us: snapshot.put_p95_us as f64,
                put_p99_us: snapshot.put_p99_us as f64,
                meta_ops: snapshot.meta_ops,
                meta_mean_us: snapshot.meta_mean_us as f64,
                meta_p50_us: snapshot.meta_p50_us as f64,
                meta_p90_us: snapshot.meta_p90_us as f64,
                meta_p99_us: snapshot.meta_p99_us as f64,
                stage_elapsed_s: stage_summary.wall_seconds,
                current_stage: snapshot.current_stage.to_proto_i32(),
                stage_name: snapshot.stage_name.clone(),
                stage_progress_current: snapshot.stage_progress_current,
                stage_progress_total: snapshot.stage_progress_total,
                concurrency: snapshot.concurrency,
                // v0.8.27: Include stage summary on first barrier notification
                stage_summary: if retry == 0 {
                    Some(stage_summary.clone())
                } else {
                    None
                },
                // Fill remaining fields from tracker
                ..Default::default()
            };

            if let Err(e) = tx_stats.send(barrier_stats).await {
                warn!(
                    "Failed to send barrier notification: {} - controller may have disconnected",
                    e
                );
                // Don't fail immediately - controller might reconnect
            }

            debug!(
                "Sent barrier notification for stage {} (sequence {}), waiting for release...",
                barrier_index, barrier_sequence
            );

            // Wait for barrier release with timeout
            let wait_result = tokio::time::timeout(barrier_timeout, async {
                loop {
                    match barrier_rx.recv().await {
                        Ok((released_index, seq)) => {
                            // A release names the barrier (stage index) only. `barrier_sequence` counts
                            // THIS agent's own retries after a timeout and is not in the release, so it
                            // must not be compared with it (an agent that had waited past one timeout
                            // would ignore the release for ever).
                            if released_index == barrier_index {
                                return Ok(());
                            }
                            // Received release for different barrier - keep waiting
                            debug!("Received barrier release for stage {} seq {} (waiting for stage {} seq {})",
                                   released_index, seq, barrier_index, barrier_sequence);
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(n)) => {
                            warn!("Barrier receiver lagged by {} messages", n);
                            // Continue waiting
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Closed) => {
                            return Err("Barrier channel closed - agent shutting down");
                        }
                    }
                }
            }).await;

            match wait_result {
                Ok(Ok(())) => {
                    info!(
                        "Barrier for stage {} released (sequence {}), proceeding to next stage",
                        barrier_index, barrier_sequence
                    );
                    barrier_released = true;
                    break;
                }
                Ok(Err(e)) => {
                    warn!("Barrier wait error: {}", e);
                    // Channel closed - likely shutting down
                    break;
                }
                Err(_) => {
                    // Timeout - increment sequence and retry
                    barrier_sequence += 1;
                    warn!(
                        "Barrier for stage {} timeout ({}s), incrementing to sequence {}",
                        barrier_index,
                        barrier_timeout.as_secs(),
                        barrier_sequence
                    );
                }
            }
        }

        if !barrier_released {
            // All retries exhausted - this is a critical failure
            error!(
                "Barrier for stage {} not released after {} retries - aborting workload",
                barrier_index, max_barrier_retries
            );
            return Err(format!(
                "Barrier coordination failed: stage {} not released after {}s x {} retries. Controller may be unresponsive.",
                barrier_index, barrier_timeout.as_secs(), max_barrier_retries
            ));
        }
    }

    // All stages complete - transition to Completed
    if let Err(e) = agent_state
        .transition_for(job, WorkloadState::Completed, "all stages complete")
        .await
    {
        error!("Failed to transition to Completed: {}", e);
    }

    info!("All {} stages completed successfully", stages.len());

    // Generate final summary from tracker
    let snapshot = tracker.snapshot();
    Ok(sai3_bench::workload::Summary {
        wall_seconds: snapshot.elapsed.as_secs_f64(),
        total_ops: snapshot.get_ops + snapshot.put_ops + snapshot.meta_ops,
        total_bytes: snapshot.get_bytes + snapshot.put_bytes,
        p50_us: snapshot.get_p50_us,
        p95_us: snapshot.get_p95_us,
        p99_us: snapshot.get_p99_us,
        get: sai3_bench::workload::OpAgg {
            ops: snapshot.get_ops,
            bytes: snapshot.get_bytes,
            mean_us: snapshot.get_mean_us,
            p50_us: snapshot.get_p50_us,
            p95_us: snapshot.get_p95_us,
            p99_us: snapshot.get_p99_us,
        },
        put: sai3_bench::workload::OpAgg {
            ops: snapshot.put_ops,
            bytes: snapshot.put_bytes,
            mean_us: snapshot.put_mean_us,
            p50_us: snapshot.put_p50_us,
            p95_us: snapshot.put_p95_us,
            p99_us: snapshot.put_p99_us,
        },
        meta: sai3_bench::workload::OpAgg {
            ops: snapshot.meta_ops,
            bytes: 0,
            mean_us: snapshot.meta_mean_us,
            p50_us: 0,
            p95_us: 0,
            p99_us: 0,
        },
        get_bins: Default::default(),
        put_bins: Default::default(),
        meta_bins: Default::default(),
        get_hists: Default::default(),
        put_hists: Default::default(),
        put_hists_setup: Default::default(),
        put_hists_io: Default::default(),
        meta_hists: Default::default(),
        total_errors: 0,
        error_rate: 0.0,
        endpoint_stats: None,
        direct_transfers: Default::default(),
        last_error: None,
    })
}

/// Convert endpoint stats to proto format (v0.8.22)
fn endpoint_stats_to_proto(
    endpoint_stats: Option<&Vec<sai3_bench::workload::EndpointStatsSnapshot>>,
) -> Vec<pb::iobench::EndpointStatsSnapshot> {
    endpoint_stats
        .map(|stats| {
            stats
                .iter()
                .map(|s| pb::iobench::EndpointStatsSnapshot {
                    uri: s.uri.clone(),
                    total_requests: s.total_requests,
                    bytes_read: s.bytes_read,
                    bytes_written: s.bytes_written,
                    error_count: s.error_count,
                    active_requests: s.active_requests as u64,
                })
                .collect()
        })
        .unwrap_or_default()
}

fn direct_transfers_to_proto(totals: DirectTransfers) -> pb::iobench::DirectTransfers {
    pb::iobench::DirectTransfers {
        transfers: totals.transfers,
        copied_because_unaligned: totals.copied_because_unaligned,
    }
}

/// Convert SizeBins to protobuf SizeBins message (v0.8.18)
fn size_bins_to_proto(bins: &sai3_bench::workload::SizeBins) -> pb::iobench::SizeBins {
    let buckets = bins
        .by_bucket
        .iter()
        .map(|(bucket_idx, (ops, bytes))| pb::iobench::SizeBucketData {
            bucket_idx: *bucket_idx as u32,
            ops: *ops,
            bytes: *bytes,
        })
        .collect();

    pb::iobench::SizeBins { buckets }
}

/// Convert Summary to WorkloadSummary protobuf (v0.7.5)
/// Helper to avoid duplication between blocking and streaming RPCs
async fn summary_to_proto(
    agent_id: &str,
    config_yaml: &str,
    summary: &sai3_bench::workload::Summary,
    op_log_path: Option<String>,
) -> Result<WorkloadSummary, Status> {
    // Create results directory and capture output
    let (
        metadata_json,
        tsv_content,
        results_path,
        _op_log_path,
        histogram_get,
        histogram_put,
        histogram_meta,
    ) = create_agent_results(agent_id, config_yaml, summary, op_log_path.clone())
        .await
        .map_err(|e| {
            error!("Failed to create agent results: {}", e);
            Status::internal(format!("Failed to create agent results: {}", e))
        })?;

    Ok(WorkloadSummary {
        agent_id: agent_id.to_string(),
        wall_seconds: summary.wall_seconds,
        total_ops: summary.total_ops,
        total_bytes: summary.total_bytes,
        console_log: String::new(),
        metadata_json,
        tsv_content,
        results_path,
        op_log_path: op_log_path.unwrap_or_default(),
        histogram_get,
        histogram_put,
        histogram_meta,
        get: Some(OpAggregateMetrics {
            bytes: summary.get.bytes,
            ops: summary.get.ops,
            mean_us: summary.get.mean_us,
            p50_us: summary.get.p50_us,
            p95_us: summary.get.p95_us,
            p99_us: summary.get.p99_us,
        }),
        put: Some(OpAggregateMetrics {
            bytes: summary.put.bytes,
            ops: summary.put.ops,
            mean_us: summary.put.mean_us,
            p50_us: summary.put.p50_us,
            p95_us: summary.put.p95_us,
            p99_us: summary.put.p99_us,
        }),
        meta: Some(OpAggregateMetrics {
            bytes: summary.meta.bytes,
            ops: summary.meta.ops,
            mean_us: summary.meta.mean_us,
            p50_us: summary.meta.p50_us,
            p95_us: summary.meta.p95_us,
            p99_us: summary.meta.p99_us,
        }),
        p50_us: summary.p50_us,
        p95_us: summary.p95_us,
        p99_us: summary.p99_us,
        get_bins: Some(size_bins_to_proto(&summary.get_bins)),
        put_bins: Some(size_bins_to_proto(&summary.put_bins)),
        meta_bins: Some(size_bins_to_proto(&summary.meta_bins)),
        endpoint_stats: endpoint_stats_to_proto(summary.endpoint_stats.as_ref()),
    })
}

/// Convert PrepareMetrics to PrepareSummary protobuf (v0.7.9)
/// Follows same pattern as summary_to_proto for consistency
async fn prepare_metrics_to_proto(
    agent_id: &str,
    metrics: &sai3_bench::workload::PrepareMetrics,
) -> Result<PrepareSummary, Status> {
    use hdrhistogram::serialization::{Serializer, V2Serializer};
    use sai3_bench::tsv_export::TsvExporter;
    use std::fs;

    // Get PID for unique naming (prevents collisions when multiple agents run on same host)
    let pid = std::process::id();

    // Create prepare results directory structure similar to workload results
    let agent_name = format!("{}-pid{}-prepare", agent_id, pid);
    let results_base = std::env::temp_dir();
    let results_path = results_base.join(&agent_name);

    // Create directory
    fs::create_dir_all(&results_path).map_err(|e| {
        Status::internal(format!("Failed to create prepare results directory: {}", e))
    })?;

    // Write TSV export to prepare_results.tsv
    let tsv_path = results_path.join("prepare_results.tsv");
    let exporter = TsvExporter::with_path(&tsv_path)
        .map_err(|e| Status::internal(format!("Failed to create TSV exporter: {}", e)))?;
    exporter
        .export_prepare_metrics(metrics)
        .map_err(|e| Status::internal(format!("Failed to export prepare metrics: {}", e)))?;

    // Read back TSV content for transmission
    let tsv_content = fs::read_to_string(&tsv_path)
        .map_err(|e| Status::internal(format!("Failed to read prepare TSV: {}", e)))?;

    // Serialize histograms for accurate aggregation (same pattern as workload)
    let mut serializer = V2Serializer::new();
    let mut put_hist_bytes = Vec::new();

    for bucket_hist in metrics.put_hists.buckets.iter() {
        let hist = bucket_hist.lock().unwrap();
        serializer
            .serialize(&*hist, &mut put_hist_bytes)
            .map_err(|e| Status::internal(format!("Failed to serialize PUT histogram: {}", e)))?;
    }

    Ok(PrepareSummary {
        agent_id: agent_id.to_string(),
        wall_seconds: metrics.wall_seconds,
        objects_created: metrics.objects_created,
        objects_existed: metrics.objects_existed,
        put: Some(OpAggregateMetrics {
            bytes: metrics.put.bytes,
            ops: metrics.put.ops,
            mean_us: metrics.put.mean_us,
            p50_us: metrics.put.p50_us,
            p95_us: metrics.put.p95_us,
            p99_us: metrics.put.p99_us,
        }),
        mkdir: Some(OpAggregateMetrics {
            bytes: metrics.mkdir.bytes,
            ops: metrics.mkdir.ops,
            mean_us: metrics.mkdir.mean_us,
            p50_us: metrics.mkdir.p50_us,
            p95_us: metrics.mkdir.p95_us,
            p99_us: metrics.mkdir.p99_us,
        }),
        mkdir_count: metrics.mkdir_count,
        histogram_put: put_hist_bytes,
        tsv_content,
        results_path: results_path.display().to_string(),
        put_bins: Some(size_bins_to_proto(&metrics.put_bins)),
        endpoint_stats: endpoint_stats_to_proto(metrics.endpoint_stats.as_ref()),
    })
}

/// Convert endpoint stats to proto format (v0.8.22)
/// Returns: (metadata_json, tsv_content, results_path, op_log_path, histogram_bytes)
async fn create_agent_results(
    agent_id: &str,
    config_yaml: &str,
    summary: &sai3_bench::workload::Summary,
    op_log_path: Option<String>,
) -> anyhow::Result<(
    String,
    String,
    String,
    Option<String>,
    Vec<u8>,
    Vec<u8>,
    Vec<u8>,
)> {
    use hdrhistogram::serialization::{Serializer, V2Serializer};
    use sai3_bench::results_dir::ResultsDir;
    use sai3_bench::tsv_export::TsvExporter;
    use std::fs;
    use std::io::Write;

    // Get PID for unique naming (prevents collisions when multiple agents run on same host)
    let pid = std::process::id();

    // Write config to temp file so ResultsDir can copy it
    let temp_config_path =
        std::env::temp_dir().join(format!("agent-{}-{}-config.yaml", agent_id, pid));
    {
        let mut temp_file = fs::File::create(&temp_config_path)?;
        temp_file.write_all(config_yaml.as_bytes())?;
    }

    // Create results directory in /tmp for agent (includes PID for uniqueness)
    let agent_name = format!("{}-pid{}", agent_id, pid);
    let results_base = std::env::temp_dir();
    let mut results_dir =
        ResultsDir::create(&temp_config_path, Some(&agent_name), Some(&results_base))?;

    // Clean up temp config file
    let _ = fs::remove_file(&temp_config_path);

    // Write TSV export
    let tsv_path = results_dir.tsv_path();
    let exporter = TsvExporter::with_path(&tsv_path)?;
    exporter.export_results(
        &summary.get_hists,
        &summary.put_hists,
        &summary.meta_hists,
        &summary.get_bins,
        &summary.put_bins,
        &summary.meta_bins,
        summary.wall_seconds,
    )?;

    // v0.8.2: Operation log path (if oplog was initialized, passed from caller)
    // Oplog files remain on agent's local filesystem (not transferred via gRPC)

    // Finalize results directory
    results_dir.finalize(summary.wall_seconds)?;

    // Read back the files we need to transfer
    let metadata_json = fs::read_to_string(results_dir.path().join("metadata.json"))?;
    let tsv_content = fs::read_to_string(&tsv_path)?;
    let results_path = results_dir.path().display().to_string();

    // Serialize histograms for accurate aggregation (v0.6.4)
    let mut serializer = V2Serializer::new();
    let mut get_hist_bytes = Vec::new();
    let mut put_hist_bytes = Vec::new();
    let mut meta_hist_bytes = Vec::new();

    // Serialize each histogram type
    for bucket_hist in summary.get_hists.buckets.iter() {
        let hist = bucket_hist.lock().unwrap();
        serializer
            .serialize(&*hist, &mut get_hist_bytes)
            .context("Failed to serialize GET histogram")?;
    }
    for bucket_hist in summary.put_hists.buckets.iter() {
        let hist = bucket_hist.lock().unwrap();
        serializer
            .serialize(&*hist, &mut put_hist_bytes)
            .context("Failed to serialize PUT histogram")?;
    }
    for bucket_hist in summary.meta_hists.buckets.iter() {
        let hist = bucket_hist.lock().unwrap();
        serializer
            .serialize(&*hist, &mut meta_hist_bytes)
            .context("Failed to serialize META histogram")?;
    }

    Ok((
        metadata_json,
        tsv_content,
        results_path,
        op_log_path,
        get_hist_bytes,
        put_hist_bytes,
        meta_hist_bytes,
    ))
}

fn to_status<E: std::fmt::Display>(e: E) -> Status {
    Status::internal(e.to_string())
}

fn apply_request_tuning(
    gcs_rapid_mode: i32,
    gcs_channel_count: u32,
    enable_range_downloads: Option<i32>,
    range_threshold_mb: Option<u32>,
    gcs_write_chunk_size_bytes: Option<u32>,
    gcs_project: &str,
) {
    let rapid_mode =
        TriStateToggle::try_from(gcs_rapid_mode).unwrap_or(TriStateToggle::Unspecified);
    match rapid_mode {
        TriStateToggle::On => {
            env::set_var("S3DLIO_GCS_RAPID", "true");
            s3dlio::set_gcs_rapid_mode(Some(true));
        }
        TriStateToggle::Off => {
            env::set_var("S3DLIO_GCS_RAPID", "false");
            s3dlio::set_gcs_rapid_mode(Some(false));
        }
        TriStateToggle::Unspecified => {}
    }

    if gcs_channel_count > 0 {
        env::set_var("S3DLIO_GCS_GRPC_CHANNELS", gcs_channel_count.to_string());
    }

    if let Some(toggle_raw) = enable_range_downloads {
        let toggle = TriStateToggle::try_from(toggle_raw).unwrap_or(TriStateToggle::Unspecified);
        match toggle {
            TriStateToggle::On => env::set_var("S3DLIO_ENABLE_RANGE_OPTIMIZATION", "1"),
            TriStateToggle::Off => env::set_var("S3DLIO_ENABLE_RANGE_OPTIMIZATION", "0"),
            TriStateToggle::Unspecified => {}
        }
    }

    if let Some(threshold_mb) = range_threshold_mb {
        if threshold_mb > 0 {
            env::set_var("S3DLIO_RANGE_THRESHOLD_MB", threshold_mb.to_string());
        }
    }

    if let Some(chunk_size) = gcs_write_chunk_size_bytes {
        if chunk_size > 0 {
            env::set_var("S3DLIO_GRPC_WRITE_CHUNK_SIZE", chunk_size.to_string());
        }
    }

    // GCS: project ID — forwarded from YAML config, overrides env var on agent
    if !gcs_project.is_empty() {
        env::set_var("GOOGLE_CLOUD_PROJECT", gcs_project);
    }
}

fn glob_match(pattern: &str, key: &str) -> bool {
    let escaped = regex::escape(pattern).replace(r"\*", ".*");
    let re = regex::Regex::new(&format!("^{}$", escaped)).unwrap();
    re.is_match(key)
}

/// Universal helper for listing keys from any URI backend
/// Works with s3://, file://, az://, gs://, etc.
async fn list_keys_for_uri(uri: &str) -> Result<Vec<String>> {
    // Try ObjectStore first (works for most backends)
    match store_for_uri(uri) {
        Ok(store) => {
            let keys = store
                .list(uri, false)
                .await
                .context("Failed to list objects")?;
            // Extract just the key portion (filename) from full URIs
            let base_uri = if let Some(pos) = uri.rfind('/') {
                &uri[..=pos]
            } else {
                uri
            };
            Ok(keys
                .into_iter()
                .map(|k| {
                    if let Some(stripped) = k.strip_prefix(base_uri) {
                        stripped.to_string()
                    } else {
                        k
                    }
                })
                .collect())
        }
        Err(_) => {
            // Fallback to AWS SDK for S3-specific URIs (for compatibility)
            if uri.starts_with("s3://") {
                let parts: Vec<&str> = uri.strip_prefix("s3://").unwrap().split('/').collect();
                if parts.is_empty() {
                    return Ok(Vec::new());
                }
                let bucket = parts[0];
                let prefix = if parts.len() > 1 {
                    parts[1..].join("/")
                } else {
                    String::new()
                };
                list_keys_async(bucket, &prefix).await
            } else {
                Err(anyhow::anyhow!("Unsupported URI scheme: {}", uri))
            }
        }
    }
}

/// Async helper that lists object keys under `prefix` for `bucket` using the AWS Rust SDK.
///
/// We do this here (instead of using `s3dlio::s3_utils::list_objects`) to avoid
/// calling a blocking `block_on` inside a Tokio runtime, which can panic.
async fn list_keys_async(bucket: &str, prefix: &str) -> Result<Vec<String>> {
    // Use the modern, non-deprecated loader
    let cfg = aws_config::load_defaults(BehaviorVersion::latest()).await;
    let client = s3::Client::new(&cfg);

    let mut out = Vec::new();
    let mut cont: Option<String> = None;
    loop {
        let mut req = client.list_objects_v2().bucket(bucket).prefix(prefix);
        if let Some(c) = cont.as_deref() {
            req = req.continuation_token(c);
        }
        let resp = req.send().await.map_err(|e| anyhow::anyhow!(e))?;

        // `resp.contents()` is a slice &[Object]
        for obj in resp.contents() {
            if let Some(k) = obj.key() {
                let key = k.strip_prefix(prefix).unwrap_or(k);
                out.push(key.to_string());
            }
        }
        match resp.next_continuation_token() {
            Some(tok) if !tok.is_empty() => cont = Some(tok.to_string()),
            _ => break,
        }
    }
    Ok(out)
}

/// v0.7.6: Validate workload configuration before execution
/// Checks for common errors that would cause workload startup to fail
async fn validate_workload_config(config: &sai3_bench::config::Config) -> Result<()> {
    use sai3_bench::config::OpSpec;

    // Check that workload has operations configured (unless cleanup-only mode)
    let is_cleanup_only = config
        .prepare
        .as_ref()
        .map(|p| p.cleanup_only.unwrap_or(false))
        .unwrap_or(false);

    if config.workload.is_empty() && !is_cleanup_only {
        anyhow::bail!("No operations configured in workload");
    }

    // Validate each operation
    for weighted_op in &config.workload {
        match &weighted_op.spec {
            OpSpec::Get { path, .. } => {
                // For file:// backends, verify files exist
                if path.starts_with("file://") {
                    let file_path = path.replace("file://", "");
                    // Check if it's a glob pattern
                    if file_path.contains('*') {
                        // v0.8.51: Use spawn_blocking to prevent executor starvation on large globs
                        let file_path_clone = file_path.clone();
                        let path_clone = path.clone();
                        let paths = tokio::task::spawn_blocking(
                            move || -> Result<Vec<std::path::PathBuf>> {
                                let paths: Vec<_> = glob::glob(&file_path_clone)
                                    .map_err(|e| {
                                        anyhow::anyhow!(
                                            "Invalid glob pattern '{}': {}",
                                            path_clone,
                                            e
                                        )
                                    })?
                                    .collect::<Result<Vec<_>, _>>()
                                    .map_err(|e| anyhow::anyhow!("Glob error: {}", e))?;
                                Ok(paths)
                            },
                        )
                        .await
                        .map_err(|e| anyhow::anyhow!("Blocking task failed: {}", e))??;

                        if paths.is_empty() {
                            anyhow::bail!("No files found matching GET pattern: {}", path);
                        }
                    }
                }
            }
            OpSpec::Put {
                path,
                object_size,
                size_spec,
                ..
            } => {
                // PUT operations need size configuration
                if object_size.is_none() && size_spec.is_none() {
                    anyhow::bail!(
                        "PUT operation at '{}' requires either 'object_size' or 'size_spec'",
                        path
                    );
                }
            }
            OpSpec::Delete { path, .. } => {
                // Delete needs a valid path
                if path.is_empty() {
                    anyhow::bail!("DELETE operation requires non-empty path");
                }
            }
            OpSpec::List { path, .. } => {
                // List needs a valid path
                if path.is_empty() {
                    anyhow::bail!("LIST operation requires non-empty path");
                }
            }
            OpSpec::Stat { path, .. } => {
                // Stat needs a valid path
                if path.is_empty() {
                    anyhow::bail!("STAT operation requires non-empty path");
                }
            }
            _ => {
                // Other operations (if any) are assumed valid
            }
        }
    }

    Ok(())
}

/// v0.7.13: Wait for shutdown signals (SIGINT or SIGTERM)
///
/// Returns signal name for logging. Provides graceful shutdown on Ctrl-C or systemd/Docker stop.
async fn wait_for_shutdown_signal() -> &'static str {
    use tokio::signal::unix::{signal, SignalKind};

    let mut sigint = signal(SignalKind::interrupt()).expect("failed to install SIGINT handler");
    let mut sigterm = signal(SignalKind::terminate()).expect("failed to install SIGTERM handler");

    tokio::select! {
        _ = sigint.recv() => "SIGINT",
        _ = sigterm.recv() => "SIGTERM",
    }
}

/// Finalize the process's op-log session (if any jobs started one) so the zstd stream is
/// complete. Runs once, after the gRPC server has stopped, on every exit from serving
/// (SIGINT/SIGTERM or a server error).
fn finalize_op_log_session() {
    if let Some(path) = sai3_bench::oplog_session::active_path() {
        info!("Finalizing op-log session: {}", path.display());
    }
    if let Err(e) = sai3_bench::oplog_session::end() {
        error!("Failed to finalize operation logger: {:#}", e);
    }
}

fn main() -> Result<()> {
    dotenv().ok();
    let args = Cli::parse();

    // Determine Tokio worker thread count (v0.8.92).
    //
    // Priority (highest → lowest):
    //   1. --worker-threads CLI flag
    //   2. TOKIO_WORKER_THREADS environment variable
    //   3. num_cpus (Tokio default)
    //
    // Must be resolved here, before the runtime is built.  The YAML config
    // field `s3dlio_optimization.tokio_worker_threads` is informational only —
    // by the time the controller sends the YAML, the runtime is already running.
    let worker_threads = args
        .worker_threads
        .or_else(|| {
            std::env::var("TOKIO_WORKER_THREADS")
                .ok()
                .and_then(|s| s.parse().ok())
        })
        .unwrap_or_else(num_cpus::get);

    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(worker_threads)
        .enable_all()
        .build()
        .context("Failed to build Tokio runtime")?;

    rt.block_on(async_main(args, worker_threads))
}

async fn async_main(args: Cli, worker_threads: usize) -> Result<()> {
    // Every store and every task of a job passes the gate, so that a job can be stopped (see `job_gate`).
    sai3_bench::job_gate::enable()?;

    // Initialize logging based on verbosity level
    // Map verbosity to appropriate levels for both agent/sai3_bench and s3dlio:
    // -v (1): agent=info, s3dlio=warn (default passthrough)
    // -vv (2): agent=debug, s3dlio=info (detailed agent, operational s3dlio)
    // -vvv (3+): agent=trace, s3dlio=debug (full debugging both crates)
    let (agent_level, s3dlio_level) = match args.verbose {
        0 => ("warn", "warn"),   // Default: only warnings and errors
        1 => ("info", "warn"),   // -v: info level for agent, minimal s3dlio
        2 => ("debug", "info"),  // -vv: debug agent, info s3dlio
        _ => ("trace", "debug"), // -vvv+: trace agent, debug s3dlio
    };

    use tracing_subscriber::{fmt, EnvFilter};
    let filter = EnvFilter::new(format!(
        "sai3bench_agent={},sai3_bench={},s3dlio={}",
        agent_level, agent_level, s3dlio_level
    ));
    fmt().with_env_filter(filter).with_target(false).init();

    debug!("Logging initialized at level: {}", agent_level);
    info!(
        "Tokio runtime started with {} worker threads (set via {})",
        worker_threads,
        if args.worker_threads.is_some() {
            "--worker-threads CLI flag"
        } else if std::env::var("TOKIO_WORKER_THREADS").is_ok() {
            "TOKIO_WORKER_THREADS env var"
        } else {
            "num_cpus default"
        }
    );

    let addr: SocketAddr = args.listen.parse().context("invalid listen addr")?;

    // Bind the listening socket ONCE and hand this very socket to tonic. (An earlier version
    // probe-bound the port, dropped the socket and let tonic bind again: during that gap a
    // client could connect to the probe socket, see it reset and then be refused, which
    // showed up as a "transport error" when a controller started right after the agent.)
    // A busy port still gets a clear, actionable message.
    let incoming = match TcpIncoming::bind(addr) {
        Ok(incoming) => incoming.with_nodelay(Some(true)),
        Err(e) if e.kind() == std::io::ErrorKind::AddrInUse => {
            eprintln!("ERROR: Port {} is already in use.", addr.port());
            eprintln!();
            eprintln!("sai3bench-agent cannot start because another process is already");
            eprintln!("listening on {} (port {}).", addr, addr.port());
            eprintln!();
            eprintln!("Common causes:");
            eprintln!("  - Another sai3bench-agent is already running on this host");
            eprintln!("  - Another application is occupying port {}", addr.port());
            eprintln!();
            eprintln!("Diagnostics:");
            eprintln!(
                "  ss -tlnp | grep {}    # show which process is using the port",
                addr.port()
            );
            eprintln!(
                "  lsof -i :{}           # alternative diagnostic",
                addr.port()
            );
            eprintln!();
            eprintln!("Solutions:");
            eprintln!("  - Stop the conflicting process, then restart sai3bench-agent");
            eprintln!("  - Use a different port:  sai3bench-agent --listen 0.0.0.0:<port>");
            std::process::exit(1);
        }
        Err(e) => return Err(anyhow::anyhow!("cannot bind to {}: {}", addr, e)),
    };
    // The address it got: with port 0 the system chooses a free one, and this line is how a caller learns it.
    let addr = incoming.local_addr().unwrap_or(addr);

    // Decide between plaintext and TLS
    if !args.tls {
        info!("Agent starting in PLAINTEXT mode on {}", addr);
        println!("sai3bench-agent listening (PLAINTEXT) on {}", addr);
        let agent_state = AgentState::new(args.op_log.clone());
        let served = Server::builder()
            .http2_keepalive_interval(Some(std::time::Duration::from_secs(
                sai3_bench::constants::AGENT_GRPC_KEEPALIVE_INTERVAL_SECS,
            )))
            .http2_keepalive_timeout(Some(std::time::Duration::from_secs(
                sai3_bench::constants::AGENT_GRPC_KEEPALIVE_TIMEOUT_SECS,
            )))
            .add_service(AgentServer::new(AgentSvc::new(agent_state)))
            .serve_with_incoming_shutdown(incoming, async {
                let sig = wait_for_shutdown_signal().await;
                info!("Received {} - initiating graceful shutdown", sig);
            })
            .await;
        gate().kill_commands();
        finalize_op_log_session();
        served.context("tonic server failed")?;
        info!("Agent shutdown complete");
        return Ok(());
    }

    // --- TLS path with self-signed cert generated at startup ---
    use rcgen::generate_simple_self_signed;
    use tonic::transport::{Identity, ServerTlsConfig};

    // Build SANs: use --tls-sans if provided (comma-separated), otherwise fallback to --tls-domain
    let sans: Vec<String> = if let Some(list) = &args.tls_sans {
        list.split(',')
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect()
    } else {
        vec![args.tls_domain.clone()]
    };

    let cert = generate_simple_self_signed(sans).context("generate self-signed cert")?;

    // rcgen 0.14: pull the PEM from the inner cert and the signing key
    let cert_pem = cert.cert.pem(); // certificate as PEM string
    let key_pem = cert.signing_key.serialize_pem(); // private key as PEM string

    // Optionally write them so the controller can trust with --agent-ca
    if let Some(dir) = args.tls_write_ca.as_ref() {
        fs::create_dir_all(dir).ok();
        fs::write(dir.join("agent_cert.pem"), &cert_pem).ok();
        fs::write(dir.join("agent_key.pem"), &key_pem).ok();
        println!("wrote self-signed cert & key to {}", dir.to_string_lossy());
    }

    let identity = Identity::from_pem(cert_pem.as_bytes(), key_pem.as_bytes());
    let tls = ServerTlsConfig::new().identity(identity);

    println!(
        "sai3bench-agent listening (TLS) on {} — SANs: {}",
        addr,
        if let Some(list) = &args.tls_sans {
            list
        } else {
            &args.tls_domain
        }
    );

    let agent_state = AgentState::new(args.op_log.clone());
    let served = Server::builder()
        .http2_keepalive_interval(Some(std::time::Duration::from_secs(
            sai3_bench::constants::AGENT_GRPC_KEEPALIVE_INTERVAL_SECS,
        )))
        .http2_keepalive_timeout(Some(std::time::Duration::from_secs(
            sai3_bench::constants::AGENT_GRPC_KEEPALIVE_TIMEOUT_SECS,
        )))
        .tls_config(tls)?
        .add_service(AgentServer::new(AgentSvc::new(agent_state)))
        .serve_with_incoming_shutdown(incoming, async {
            let sig = wait_for_shutdown_signal().await;
            info!("Received {} - initiating graceful shutdown", sig);
        })
        .await;
    gate().kill_commands();
    finalize_op_log_session();
    served.context("tonic server (TLS) failed")?;

    info!("Agent shutdown complete");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    // ============================================================================
    // State Transition Validation Tests (v0.8.14) - DEPRECATED
    // ============================================================================
    // NOTE: These tests use WorkloadState::Ready and WorkloadState::Running states
    // which were removed in v0.8.29 as part of the YAML-driven stage migration.
    // They are kept for historical reference but marked as #[ignore].
    // New state machine tests should use WorkloadState::AtStage instead.
    // ============================================================================

    #[test]
    fn direct_transfers_go_into_the_protocol_as_they_are() {
        let sent = direct_transfers_to_proto(DirectTransfers {
            transfers: 12,
            copied_because_unaligned: 3,
        });
        assert_eq!((sent.transfers, sent.copied_because_unaligned), (12, 3));
    }

    #[test]
    #[ignore = "Uses deprecated Ready/Running states removed in v0.8.29"]
    fn test_can_transition_valid_normal_flow() {
        // Test body removed - uses WorkloadState::Ready and WorkloadState::Running
        // which were replaced by WorkloadState::AtStage in v0.8.29
    }

    #[test]
    #[ignore = "Uses deprecated Ready/Running states removed in v0.8.29"]
    fn test_can_transition_valid_error_flow() {
        // Test body removed - uses deprecated states
    }

    #[test]
    #[ignore = "Uses deprecated Ready/Running states removed in v0.8.29"]
    fn test_can_transition_valid_abort_flow() {
        // Test body removed - uses deprecated states
    }

    #[test]
    fn test_can_transition_same_state_noop() {
        use WorkloadState::*;

        // v0.8.14: Same-state transitions are valid no-ops for race condition safety
        assert!(AgentState::can_transition(&Idle, &Idle));
        assert!(AgentState::can_transition(&Failed, &Failed));
    }

    #[test]
    #[ignore = "Uses deprecated Ready/Running states removed in v0.8.29"]
    fn test_can_transition_invalid_transitions() {
        // Test body removed - uses deprecated states
    }

    #[test]
    #[ignore = "Uses deprecated Ready/Running states removed in v0.8.29"]
    fn test_can_transition_all_same_state_except_running_ready() {
        // Test body removed - uses deprecated states
    }

    // ============================================================================
    // AgentState transition_for() Tests (async)
    // ============================================================================

    #[tokio::test]
    #[ignore = "Uses deprecated Ready/Running states removed in v0.8.29"]
    async fn test_transition_to_valid_transition() {
        // Test body removed - uses deprecated states
    }

    #[tokio::test]
    #[ignore = "Uses deprecated Ready/Running states removed in v0.8.29"]
    async fn test_transition_to_invalid_transition() {
        // Test body removed - uses deprecated states
    }

    #[tokio::test]
    async fn test_transition_to_same_state_noop() {
        let state = AgentState::new(None);

        // Same-state transition should succeed as no-op
        let result = state.transition_for(0, WorkloadState::Idle, "test").await;
        assert!(result.is_ok());
        assert_eq!(state.get_state().await, WorkloadState::Idle);
    }

    #[tokio::test]
    #[ignore = "Uses deprecated Ready/Running states removed in v0.8.29"]
    async fn test_transition_to_failed_same_state_noop() {
        // Test body removed - uses deprecated states
    }

    // ============================================================================
    // Completion Sent Flag Tests (v0.8.14)
    // ============================================================================

    #[tokio::test]
    async fn test_completion_sent_initial_state() {
        let state = AgentState::new(None);
        assert!(!state.is_completion_sent().await);
    }

    #[tokio::test]
    async fn test_completion_sent_mark_and_check() {
        let state = AgentState::new(None);

        state.mark_completion_sent().await;
        assert!(state.is_completion_sent().await);
    }

    #[tokio::test]
    async fn test_completion_sent_reset() {
        let state = AgentState::new(None);

        state.mark_completion_sent().await;
        assert!(state.is_completion_sent().await);

        state.reset_completion_sent().await;
        assert!(!state.is_completion_sent().await);
    }

    #[tokio::test]
    async fn test_completion_sent_shared_across_clones() {
        let state1 = AgentState::new(None);
        let state2 = state1.clone();

        // Set flag on state1
        state1.mark_completion_sent().await;

        // Should be visible on state2 (they share the same Arc)
        assert!(state2.is_completion_sent().await);

        // Reset on state2
        state2.reset_completion_sent().await;

        // Should be reflected in state1
        assert!(!state1.is_completion_sent().await);
    }

    // ============================================================================
    // Race Condition Scenario Tests (v0.8.14) - DEPRECATED
    // ============================================================================

    #[tokio::test]
    #[ignore = "Uses deprecated Ready/Running states removed in v0.8.29"]
    async fn test_race_condition_scenario_success_completion() {
        // Test body removed - uses deprecated states
    }

    #[tokio::test]
    #[ignore = "Uses deprecated Ready/Running states removed in v0.8.29"]
    async fn test_race_condition_scenario_control_reader_wins() {
        // Test body removed - uses deprecated states
    }

    #[tokio::test]
    #[ignore = "Uses deprecated Ready/Running states removed in v0.8.29"]
    async fn test_race_condition_scenario_error_path() {
        // Test body removed - uses deprecated states
    }

    // ========================================================================
    // Filesystem Path Extraction Tests (v0.8.60 - Critical Bug Fix)
    // Bug: extract_filesystem_path_from_config() didn't check
    //      distributed.agents[].multi_endpoint.endpoints
    // Impact: Filesystem validation was skipped for multi-endpoint configs
    // ========================================================================

    #[test]
    fn test_extract_filesystem_path_standalone_file_uri() {
        let yaml = r#"
target: "file:///tmp/test-data/"
concurrency: 16
duration: 60s
workload: []
"#;
        let config: sai3_bench::config::Config = serde_yaml::from_str(yaml).unwrap();

        let path = extract_filesystem_path_from_config(&config);
        assert!(
            path.is_some(),
            "Should extract file:// path from config.target"
        );
        assert_eq!(path.unwrap(), std::path::PathBuf::from("/tmp/test-data/"));
    }

    #[test]
    fn test_extract_filesystem_path_standalone_direct_uri() {
        let yaml = r#"
target: "direct:///mnt/nvme/test/"
concurrency: 16
duration: 60s
workload: []
"#;
        let config: sai3_bench::config::Config = serde_yaml::from_str(yaml).unwrap();

        let path = extract_filesystem_path_from_config(&config);
        assert!(
            path.is_some(),
            "Should extract direct:// path from config.target"
        );
        assert_eq!(path.unwrap(), std::path::PathBuf::from("/mnt/nvme/test/"));
    }

    #[test]
    fn test_extract_filesystem_path_multi_endpoint_top_level() {
        let yaml = r#"
concurrency: 16
duration: 60s
workload: []
multi_endpoint:
  strategy: round_robin
  endpoints:
    - "file:///mnt/disk1/"
    - "file:///mnt/disk2/"
"#;
        let config: sai3_bench::config::Config = serde_yaml::from_str(yaml).unwrap();

        let path = extract_filesystem_path_from_config(&config);
        assert!(
            path.is_some(),
            "Should extract file:// path from multi_endpoint.endpoints"
        );
        assert_eq!(path.unwrap(), std::path::PathBuf::from("/mnt/disk1/"));
    }

    #[test]
    fn test_extract_filesystem_path_prepare_ensure_objects() {
        let yaml = r#"
concurrency: 16
duration: 60s
workload: []
prepare:
  prepare_strategy: parallel
  ensure_objects:
    - base_uri: "file:///data/prepared/"
      count: 100
"#;
        let config: sai3_bench::config::Config = serde_yaml::from_str(yaml).unwrap();

        let path = extract_filesystem_path_from_config(&config);
        assert!(
            path.is_some(),
            "Should extract file:// path from prepare.ensure_objects[].base_uri"
        );
        assert_eq!(path.unwrap(), std::path::PathBuf::from("/data/prepared/"));
    }

    #[test]
    fn test_extract_filesystem_path_distributed_target_override() {
        let yaml = r#"
concurrency: 16
duration: 60s
workload: []
distributed:
  shared_filesystem: false
  tree_creation_mode: isolated
  path_selection: random
  agents:
    - address: "127.0.0.1:7167"
      id: "agent-1"
      target_override: "file:///agent1/data/"
"#;
        let config: sai3_bench::config::Config = serde_yaml::from_str(yaml).unwrap();

        let path = extract_filesystem_path_from_config(&config);
        assert!(
            path.is_some(),
            "Should extract file:// path from distributed.agents[].target_override"
        );
        assert_eq!(path.unwrap(), std::path::PathBuf::from("/agent1/data/"));
    }

    #[test]
    fn test_extract_filesystem_path_distributed_multi_endpoint_bug_fix() {
        // THIS IS THE CRITICAL BUG FIX TEST
        // Config structure from 4host-fast-64mfiles-with-barriers.yaml
        // Previously returned None, causing "Skipping filesystem validation" message
        let yaml = r#"
concurrency: 64
duration: 30s
workload:
  - op: get
    path: "d*_w*.dir/**/*"
    weight: 100
distributed:
  shared_filesystem: false
  tree_creation_mode: isolated
  path_selection: random
  agents:
    - address: "172.21.4.10:7167"
      id: "agent-1"
      concurrency_override: 16
      multi_endpoint:
        endpoints:
          - "file:///mnt/fast1/benchmark/"
          - "file:///mnt/fast2/benchmark/"
          - "file:///mnt/fast3/benchmark/"
          - "file:///mnt/fast4/benchmark/"
        strategy: round_robin
    - address: "172.21.4.11:7167"
      id: "agent-2"
      concurrency_override: 16
      multi_endpoint:
        endpoints:
          - "file:///mnt/fast5/benchmark/"
        strategy: round_robin
"#;
        let config: sai3_bench::config::Config = serde_yaml::from_str(yaml).unwrap();

        let path = extract_filesystem_path_from_config(&config);
        assert!(path.is_some(),
            "CRITICAL BUG: Should extract file:// path from distributed.agents[].multi_endpoint.endpoints");
        assert_eq!(
            path.unwrap(),
            std::path::PathBuf::from("/mnt/fast1/benchmark/"),
            "Should return first filesystem endpoint from first agent"
        );
    }

    #[test]
    fn test_extract_filesystem_path_object_storage_s3() {
        let yaml = r#"
target: "s3://my-bucket/prefix/"
concurrency: 16
duration: 60s
workload: []
"#;
        let config: sai3_bench::config::Config = serde_yaml::from_str(yaml).unwrap();

        let path = extract_filesystem_path_from_config(&config);
        assert!(path.is_none(), "Should return None for s3:// URIs");
    }

    #[test]
    fn test_extract_filesystem_path_object_storage_azure() {
        let yaml = r#"
target: "az://container/path/"
concurrency: 16
duration: 60s
workload: []
"#;
        let config: sai3_bench::config::Config = serde_yaml::from_str(yaml).unwrap();

        let path = extract_filesystem_path_from_config(&config);
        assert!(path.is_none(), "Should return None for az:// URIs");
    }

    #[test]
    fn test_extract_filesystem_path_object_storage_gcs() {
        let yaml = r#"
target: "gs://bucket/prefix/"
concurrency: 16
duration: 60s
workload: []
"#;
        let config: sai3_bench::config::Config = serde_yaml::from_str(yaml).unwrap();

        let path = extract_filesystem_path_from_config(&config);
        assert!(path.is_none(), "Should return None for gs:// URIs");
    }

    #[test]
    fn test_extract_filesystem_path_empty_config() {
        let yaml = r#"
concurrency: 16
duration: 60s
workload: []
"#;
        let config: sai3_bench::config::Config = serde_yaml::from_str(yaml).unwrap();

        let path = extract_filesystem_path_from_config(&config);
        assert!(path.is_none(), "Should return None for empty config");
    }

    #[test]
    fn test_extract_filesystem_path_mixed_endpoints_prefers_first_filesystem() {
        let yaml = r#"
concurrency: 16
duration: 60s
workload: []
distributed:
  shared_filesystem: false
  tree_creation_mode: isolated
  path_selection: random
  agents:
    - address: "127.0.0.1:7167"
      id: "agent-1"
      multi_endpoint:
        endpoints:
          - "s3://bucket1/"
          - "file:///mnt/data/"
          - "file:///mnt/other/"
        strategy: round_robin
"#;
        let config: sai3_bench::config::Config = serde_yaml::from_str(yaml).unwrap();

        let path = extract_filesystem_path_from_config(&config);
        assert!(
            path.is_some(),
            "Should extract first filesystem path from mixed endpoints"
        );
        assert_eq!(path.unwrap(), std::path::PathBuf::from("/mnt/data/"));
    }

    // ── extract_object_storage_endpoints_from_config (v0.8.92) ────────────────

    #[test]
    fn test_extract_endpoints_per_agent_override_used() {
        // When a specific agent_id is provided AND that agent has per-agent
        // multi_endpoint, only those endpoints should be returned.
        let yaml = r#"
duration: 30s
concurrency: 4

multi_endpoint:
  strategy: round_robin
  endpoints:
    - "s3://10.0.0.1:80/bucket-a/"
    - "s3://10.0.0.2:80/bucket-a/"
    - "s3://10.0.0.3:80/bucket-b/"
    - "s3://10.0.0.4:80/bucket-b/"

distributed:
  shared_filesystem: false
  tree_creation_mode: isolated
  path_selection: random
  agents:
    - address: "host1:7167"
      id: "agent-1"
      multi_endpoint:
        strategy: round_robin
        endpoints:
          - "s3://10.0.0.1:80/bucket-a/"
          - "s3://10.0.0.2:80/bucket-a/"
    - address: "host2:7167"
      id: "agent-2"
      multi_endpoint:
        strategy: round_robin
        endpoints:
          - "s3://10.0.0.3:80/bucket-b/"
          - "s3://10.0.0.4:80/bucket-b/"

workload:
  - op: get
    path: "data/*"
    weight: 100
"#;
        let config: sai3_bench::config::Config = serde_yaml::from_str(yaml).unwrap();

        let agent1_eps = extract_object_storage_endpoints_from_config(&config, Some("agent-1"));
        assert_eq!(
            agent1_eps,
            vec![
                "s3://10.0.0.1:80/bucket-a/".to_string(),
                "s3://10.0.0.2:80/bucket-a/".to_string(),
            ],
            "agent-1 should only see its own two endpoints"
        );

        let agent2_eps = extract_object_storage_endpoints_from_config(&config, Some("agent-2"));
        assert_eq!(
            agent2_eps,
            vec![
                "s3://10.0.0.3:80/bucket-b/".to_string(),
                "s3://10.0.0.4:80/bucket-b/".to_string(),
            ],
            "agent-2 should only see its own two endpoints"
        );
    }

    #[test]
    fn test_extract_endpoints_falls_back_to_global_when_no_per_agent() {
        // Agent in the distributed list but has no multi_endpoint → fall through to
        // the global multi_endpoint.
        let yaml = r#"
duration: 30s
concurrency: 4

multi_endpoint:
  strategy: round_robin
  endpoints:
    - "s3://shared/bucket/"

distributed:
  shared_filesystem: true
  tree_creation_mode: concurrent
  path_selection: random
  agents:
    - address: "host1:7167"
      id: "agent-1"
      # No per-agent multi_endpoint

workload:
  - op: get
    path: "data/*"
    weight: 100
"#;
        let config: sai3_bench::config::Config = serde_yaml::from_str(yaml).unwrap();

        let eps = extract_object_storage_endpoints_from_config(&config, Some("agent-1"));
        assert_eq!(
            eps,
            vec!["s3://shared/bucket/".to_string()],
            "Should fall back to global multi_endpoint when agent has none"
        );
    }

    #[test]
    fn test_extract_endpoints_filters_out_file_scheme() {
        // file:// and direct:// URIs must never appear in the object-storage list
        let yaml = r#"
duration: 30s
concurrency: 4

multi_endpoint:
  strategy: round_robin
  endpoints:
    - "file:///mnt/data/"
    - "s3://10.0.0.1/bucket/"

workload:
  - op: get
    path: "data/*"
    weight: 100
"#;
        let config: sai3_bench::config::Config = serde_yaml::from_str(yaml).unwrap();

        let eps = extract_object_storage_endpoints_from_config(&config, None);
        assert_eq!(
            eps,
            vec!["s3://10.0.0.1/bucket/".to_string()],
            "file:// endpoints must be excluded from object-storage list"
        );
    }

    #[test]
    fn test_extract_endpoints_no_agent_id_collects_all() {
        // When agent_id is None (standalone mode) all object-storage endpoints from
        // all agents and the global config are aggregated without duplicates.
        let yaml = r#"
duration: 30s
concurrency: 4

distributed:
  shared_filesystem: false
  tree_creation_mode: isolated
  path_selection: random
  agents:
    - address: "host1:7167"
      id: "agent-1"
      multi_endpoint:
        strategy: round_robin
        endpoints:
          - "s3://10.0.0.1/bucket-a/"
    - address: "host2:7167"
      id: "agent-2"
      multi_endpoint:
        strategy: round_robin
        endpoints:
          - "s3://10.0.0.2/bucket-b/"

workload:
  - op: get
    path: "data/*"
    weight: 100
"#;
        let config: sai3_bench::config::Config = serde_yaml::from_str(yaml).unwrap();

        let eps = extract_object_storage_endpoints_from_config(&config, None);
        assert!(
            eps.contains(&"s3://10.0.0.1/bucket-a/".to_string()),
            "Should include agent-1 endpoint"
        );
        assert!(
            eps.contains(&"s3://10.0.0.2/bucket-b/".to_string()),
            "Should include agent-2 endpoint"
        );
        assert_eq!(eps.len(), 2, "Should have exactly two unique endpoints");
    }

    // ── apply_distributed_env (v0.8.92) ───────────────────────────────────────
    //
    // Note: tests that call std::env::set_var / std::env::remove_var are
    // inherently process-global.  We use unique key names per test so tests
    // running in parallel don't interfere with each other.

    #[test]
    fn test_apply_distributed_env_sets_missing_vars() {
        let key = "SAITEST_CRED_APPLY_NEW_VAR";
        // Ensure it's not set before the test
        unsafe { std::env::remove_var(key) };

        let mut env_map = std::collections::HashMap::new();
        env_map.insert(key.to_string(), "test_value_abc".to_string());

        let config = sai3_bench::config::Config {
            duration: std::time::Duration::from_secs(1),
            concurrency: 1,
            target: None,
            workload: vec![],
            prepare: None,
            range_engine: None,
            page_cache_mode: None,
            distributed: None,
            io_rate: None,
            processes: None,
            processing_mode: sai3_bench::config::ProcessingMode::MultiRuntime,
            live_stats_tracker: None,
            error_handling: sai3_bench::config::ErrorHandlingConfig::default(),
            op_log_path: None,
            warmup_period: None,
            perf_log: None,
            multi_endpoint: None,
            cache_checkpoint_interval_secs: sai3_bench::config::default_cache_checkpoint_interval(),
            enable_metadata_cache: true,
            s3dlio_optimization: None,
            distributed_env: env_map,
            dynamic_put_pool: false,
            op_timeout_secs: None,
        };

        apply_distributed_env(&config);

        assert_eq!(
            std::env::var(key).unwrap(),
            "test_value_abc",
            "Forwarded variable should be set in process environment"
        );

        // Cleanup
        unsafe { std::env::remove_var(key) };
    }

    #[test]
    fn test_apply_distributed_env_does_not_overwrite_existing() {
        let key = "SAITEST_CRED_NO_OVERWRITE_VAR";
        // Pre-set the variable to simulate an agent that already has credentials
        unsafe { std::env::set_var(key, "original_value") };

        let mut env_map = std::collections::HashMap::new();
        env_map.insert(key.to_string(), "forwarded_value".to_string());

        let config = sai3_bench::config::Config {
            duration: std::time::Duration::from_secs(1),
            concurrency: 1,
            target: None,
            workload: vec![],
            prepare: None,
            range_engine: None,
            page_cache_mode: None,
            distributed: None,
            io_rate: None,
            processes: None,
            processing_mode: sai3_bench::config::ProcessingMode::MultiRuntime,
            live_stats_tracker: None,
            error_handling: sai3_bench::config::ErrorHandlingConfig::default(),
            op_log_path: None,
            warmup_period: None,
            perf_log: None,
            multi_endpoint: None,
            cache_checkpoint_interval_secs: sai3_bench::config::default_cache_checkpoint_interval(),
            enable_metadata_cache: true,
            s3dlio_optimization: None,
            distributed_env: env_map,
            dynamic_put_pool: false,
            op_timeout_secs: None,
        };

        apply_distributed_env(&config);

        assert_eq!(
            std::env::var(key).unwrap(),
            "original_value",
            "Local environment variable must not be overwritten by forwarded value"
        );

        // Cleanup
        unsafe { std::env::remove_var(key) };
    }

    #[test]
    fn test_apply_distributed_env_empty_map_is_noop() {
        // Calling with an empty map should not panic or alter environment
        let config = sai3_bench::config::Config {
            duration: std::time::Duration::from_secs(1),
            concurrency: 1,
            target: None,
            workload: vec![],
            prepare: None,
            range_engine: None,
            page_cache_mode: None,
            distributed: None,
            io_rate: None,
            processes: None,
            processing_mode: sai3_bench::config::ProcessingMode::MultiRuntime,
            live_stats_tracker: None,
            error_handling: sai3_bench::config::ErrorHandlingConfig::default(),
            op_log_path: None,
            warmup_period: None,
            perf_log: None,
            multi_endpoint: None,
            cache_checkpoint_interval_secs: sai3_bench::config::default_cache_checkpoint_interval(),
            enable_metadata_cache: true,
            s3dlio_optimization: None,
            distributed_env: std::collections::HashMap::new(),
            dynamic_put_pool: false,
            op_timeout_secs: None,
        };

        // Should complete without panic
        apply_distributed_env(&config);
    }
}
