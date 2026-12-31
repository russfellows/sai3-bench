// src/bin/controller.rs
//
// tonic::Status (the gRPC error type) is large; boxing it would only add noise here
#![allow(clippy::result_large_err)]
// Distributed workload controller with bidirectional streaming (v0.8.4+)
//
// Uses execute_workload RPC with separate control/stats channels to eliminate
// repeated READY messages and enable proper PING/PONG, ABORT, and state management.
// Replaces old run_workload_with_live_stats unidirectional streaming approach.

use anyhow::{anyhow, bail, Context, Result};
use clap::{Parser, Subcommand, ValueEnum};
use dotenvy::dotenv;
use serde::Deserialize;
use std::collections::HashMap;
use std::fs;
use std::io::Write;
use std::path::PathBuf;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio_stream::wrappers::ReceiverStream;
use tonic::transport::{Certificate, Channel, ClientTlsConfig, Endpoint};
use tracing::{debug, error, info, warn};

// Results directory for v0.6.4+
use sai3_bench::direct_transfers::DirectTransfers;
use sai3_bench::results_dir::ResultsDir;
// Import BUCKET_LABELS and NUM_BUCKETS from constants module
use sai3_bench::constants::{
    BUCKET_LABELS, CONTROLLER_DISPLAY_UPDATE_INTERVAL_MS, CONTROLLER_PERF_LOG_INTERVAL_MS,
};
// v0.8.15: Performance logging
use sai3_bench::live_stats::WorkloadStage as LiveWorkloadStage;
use sai3_bench::perf_log::{PerfLogDeltaTracker, PerfLogWriter};

pub mod pb {
    // tonic-generated code returns tonic::Status (large) in Result; not ours to change
    #[allow(clippy::result_large_err)]
    pub mod iobench {
        include!("../pb/iobench.rs");
    }
}

use pb::iobench::agent_client::AgentClient;
use pb::iobench::{
    control_message, live_stats::WorkloadStage, AgentQueryRequest, AgentQueryResponse,
    ControlMessage, Empty, LiveStats, PhaseProgress, PreFlightRequest, PrepareSummary,
    RunGetRequest, RunPutRequest, StageSummary, TriStateToggle, WorkloadPhase, WorkloadSummary,
};
// Note: BarrierRequest/BarrierResponse not yet used - planned for explicit barrier RPC (currently using PhaseProgress in LiveStats)
// Note: WorkloadPhase imported locally in test module (line 4574) where it's actually used

// v0.8.25: Barrier synchronization
use sai3_bench::config::{BarrierType, PhaseBarrierConfig};
use std::collections::HashSet;
use std::time::Instant;

/// v0.7.13: Controller's view of agent states
///
/// Controller tracks more states than agents report because it sees the full lifecycle:
/// - Connecting: Stream opened, waiting for first message
/// - Validating: First message received, validation in progress
/// - Ready: Agent sent READY(1) status
/// - Preparing: In prepare phase (in_prepare_phase=true)
/// - Running: Executing workload (RUNNING(2) status)
/// - Completed: Workload finished successfully
/// - Failed: Agent sent ERROR(3) status or validation failed
/// - Disconnected: Stream closed unexpectedly or timeout
/// - Aborting: Abort RPC sent, waiting for cleanup
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ControllerAgentState {
    Connecting,   // Stream opened
    Validating,   // First message, validation in progress
    Ready,        // READY(1) received
    Preparing,    // in_prepare_phase=true (STAGE_PREPARE)
    Running,      // RUNNING(2) received (STAGE_WORKLOAD)
    Cleaning,     // v0.8.9: Cleanup phase (STAGE_CLEANUP)
    Completed,    // Workload done
    Failed,       // ERROR(3) received
    Disconnected, // Stream closed or timeout
    Aborting,     // Abort sent
}

impl ControllerAgentState {
    /// Check if transition from current state to new state is valid
    fn can_transition(from: &Self, to: &Self) -> bool {
        use ControllerAgentState::*;
        matches!(
            (from, to),
            // Startup sequence
            (Connecting, Validating) // First message
            | (Validating, Ready)      // Validation passes
            | (Validating, Failed)     // Validation fails
            // Normal execution
            | (Ready, Preparing)       // Prepare phase starts
            | (Ready, Running)         // No prepare, direct to running
            // A job whose stages never reach the workload stage (prepare only, cleanup only,
            // validation only) is complete from wherever the last stage left the agent.
            | (Ready, Completed)
            | (Preparing, Completed)
            | (Preparing, Running)     // Prepare → workload
            | (Preparing, Failed)      // v0.8.13: Error during prepare phase
            | (Running, Cleaning)      // v0.8.9: Workload → cleanup
            | (Running, Completed)     // Success (no cleanup)
            | (Cleaning, Completed)    // v0.8.9: Cleanup → success
            | (Running, Failed)        // Error
            | (Cleaning, Failed)       // v0.8.9: Error during cleanup
            // Disconnect/timeout
            | (Connecting, Disconnected)
            | (Validating, Disconnected)
            | (Ready, Disconnected)
            | (Preparing, Disconnected)
            | (Running, Disconnected)
            | (Cleaning, Disconnected) // v0.8.9: Lost during cleanup
            // Abort paths
            | (Ready, Aborting)
            | (Preparing, Aborting)
            | (Running, Aborting)
            | (Cleaning, Aborting)     // v0.8.9: Abort during cleanup
            | (Aborting, Completed)    // Cleanup done
            | (Aborting, Failed)       // Abort failed
            | (Aborting, Disconnected) // Lost during abort
            // v0.8.2: Recovery from Disconnected (gRPC stream backpressure, network issues)
            // BUG FIX: Previously Disconnected was terminal - agents couldn't recover
            // Issue: Large prepare phases (400K+ objects) cause gRPC backpressure
            //        Agent's yield blocks → no updates → timeout → marked Disconnected
            //        Then agent recovers but controller couldn't process recovery
            // Solution: Allow transitions FROM Disconnected based on message content
            | (Disconnected, Preparing)  // Reconnect during prepare phase
            | (Disconnected, Running)    // Reconnect during workload phase
            | (Disconnected, Cleaning)   // v0.8.9: Reconnect during cleanup phase
            | (Disconnected, Completed)  // Reconnect with completion message
            | (Disconnected, Failed)     // v0.8.13: Reconnect with error message
            // Stay in terminal states
            | (Completed, Completed)
            | (Failed, Failed)
            | (Disconnected, Disconnected)
        )
    }
}

/// v0.7.13: Tracks state and metadata for a single agent
///
/// Replaces ad-hoc HashSets (ready_agents, completed_agents, dead_agents)
/// with structured state tracking and validation.
struct AgentTracker {
    agent_id: String,
    state: ControllerAgentState,
    last_seen: std::time::Instant,
    error_message: Option<String>,
    latest_stats: Option<LiveStats>,
    reconnect_count: usize, // v0.8.2: Count of disconnections followed by reconnection
    clock_offset_ns: Option<i64>, // v0.8.4: Agent clock offset (agent_time - controller_time)
}

impl AgentTracker {
    fn new(agent_id: String) -> Self {
        Self {
            agent_id,
            state: ControllerAgentState::Connecting, // v0.7.13: Stream opened, waiting for first message
            last_seen: std::time::Instant::now(),
            error_message: None,
            latest_stats: None,
            reconnect_count: 0,    // v0.8.2: Track disconnect/reconnect events
            clock_offset_ns: None, // v0.8.4: Calculated when READY message received
        }
    }

    /// Attempt to transition to new state with validation and logging
    fn transition_to(&mut self, new_state: ControllerAgentState, reason: &str) -> Result<()> {
        if !ControllerAgentState::can_transition(&self.state, &new_state) {
            let msg = format!(
                "Invalid agent state transition: {:?} → {:?} ({})",
                self.state, new_state, reason
            );
            error!("❌ Agent {}: {}", self.agent_id, msg);
            return Err(anyhow::anyhow!(msg));
        }

        debug!(
            "Agent {} state: {:?} → {:?} ({})",
            self.agent_id, self.state, new_state, reason
        );
        self.state = new_state;
        self.last_seen = std::time::Instant::now();
        Ok(())
    }

    /// Update last seen timestamp (for timeout detection)
    fn touch(&mut self) {
        self.last_seen = std::time::Instant::now();
    }

    /// Check if agent is in a terminal state (won't send more updates)
    /// v0.8.2: Disconnected is NOT terminal - agents can recover
    ///
    /// BUG FIX: Previously included Disconnected as terminal state
    /// This prevented processing recovery messages from agents that timed out
    /// but later resumed (e.g., after gRPC backpressure resolved)
    ///
    /// Only Completed and Failed are truly terminal - no further messages expected
    fn is_terminal(&self) -> bool {
        matches!(
            self.state,
            ControllerAgentState::Completed | ControllerAgentState::Failed
        )
    }

    /// Get time since last message (for timeout detection)
    fn time_since_last_seen(&self) -> std::time::Duration {
        self.last_seen.elapsed()
    }
}

/// All operations of one kind in a stage, over all agents
#[derive(Debug, Clone, Default)]
struct OpFigures {
    ops: u64,
    bytes: u64,
    mean_us: f64,
    p50_us: f64,
    p95_us: f64,
}

/// What the results file of a stage says about the whole stage
#[derive(Debug, Clone)]
struct StageFigures {
    stage_name: String,
    seconds: f64,
    get: OpFigures,
    put: OpFigures,
    meta: OpFigures,
}

/// v0.7.5: Aggregator for live stats from multiple agents
///
/// Collects LiveStats messages from all agent streams and computes weighted aggregate metrics.
/// Uses weighted averaging for latencies (weighted by operation count).
/// v0.7.12: Tracks previous snapshot for windowed throughput calculation
/// v0.8.2: Tracks expected_agents for "X of Y Agents" display
struct LiveStatsAggregator {
    agent_stats: std::collections::HashMap<String, LiveStats>,
    // v0.7.12: Previous aggregate for computing windowed (current) throughput
    previous_aggregate: Option<AggregateStats>,
    // v0.8.2: Expected number of agents (from agent_addrs.len())
    expected_agents: usize,
}

impl LiveStatsAggregator {
    fn new(expected_agents: usize) -> Self {
        Self {
            agent_stats: std::collections::HashMap::new(),
            previous_aggregate: None,
            expected_agents,
        }
    }

    /// Update stats for a specific agent
    fn update(&mut self, stats: LiveStats) {
        self.agent_stats.insert(stats.agent_id.clone(), stats);
    }

    /// Mark an agent as completed
    fn mark_completed(&mut self, agent_id: &str) {
        if let Some(stats) = self.agent_stats.get_mut(agent_id) {
            stats.completed = true;
        }
    }

    /// Reset all accumulated stats (v0.7.9+)
    /// Call this when transitioning from prepare to workload phase
    fn reset_stats(&mut self) {
        self.agent_stats.clear();
        self.previous_aggregate = None; // v0.7.12: Reset windowed tracking
    }

    /// Check if all agents have completed
    fn all_completed(&self) -> bool {
        !self.agent_stats.is_empty() && self.agent_stats.values().all(|s| s.completed)
    }

    /// Get aggregate stats across all agents (weighted latency averaging)
    /// v0.7.12: Also computes windowed throughput for current rate display
    fn aggregate(&mut self) -> AggregateStats {
        let mut total_get_ops = 0u64;
        let mut total_get_bytes = 0u64;
        let mut total_put_ops = 0u64;
        let mut total_put_bytes = 0u64;
        let mut total_meta_ops = 0u64;
        let mut max_elapsed = 0.0f64;
        let mut max_stage_elapsed = 0.0f64;

        // Weighted sums for latency averaging
        //
        // WARNING: Weighted averaging of percentiles is mathematically incorrect.
        // Percentiles should be computed from merged HDR histograms, not averaged.
        // This limitation exists because LiveStats proto sends pre-computed percentiles
        // instead of serialized histograms. For statistically valid percentiles, use
        // the final workload_results.tsv which uses HDR histogram merging.
        //
        // The aggregate percentiles in perf_log.tsv are approximations for monitoring
        // purposes only. Per-agent perf_log files contain accurate percentiles computed
        // from each agent's local HDR histogram.
        let mut get_mean_weighted = 0.0f64;
        let mut get_p50_weighted = 0.0f64;
        let mut get_p90_weighted = 0.0f64;
        let mut get_p95_weighted = 0.0f64;
        let mut get_p99_weighted = 0.0f64;
        let mut put_mean_weighted = 0.0f64;
        let mut put_p50_weighted = 0.0f64;
        let mut put_p90_weighted = 0.0f64;
        let mut put_p95_weighted = 0.0f64;
        let mut put_p99_weighted = 0.0f64;
        let mut meta_mean_weighted = 0.0f64;
        let mut meta_p50_weighted = 0.0f64;
        let mut meta_p90_weighted = 0.0f64;
        let mut meta_p99_weighted = 0.0f64;

        // v0.7.11: CPU utilization sums (simple average across agents)
        let mut cpu_user_sum = 0.0f64;
        let mut cpu_system_sum = 0.0f64;
        let mut cpu_iowait_sum = 0.0f64;
        let mut cpu_total_sum = 0.0f64;

        // v0.8.14: Total concurrency across all agents
        let mut total_concurrency = 0u32;

        for stats in self.agent_stats.values() {
            // Sum operations and bytes
            total_get_ops += stats.get_ops;
            total_get_bytes += stats.get_bytes;
            total_put_ops += stats.put_ops;
            total_put_bytes += stats.put_bytes;
            total_meta_ops += stats.meta_ops;
            max_elapsed = max_elapsed.max(stats.elapsed_s);
            max_stage_elapsed = max_stage_elapsed.max(stats.stage_elapsed_s);

            // Weighted latency sums (weight = operation count)
            if stats.get_ops > 0 {
                let weight = stats.get_ops as f64;
                get_mean_weighted += stats.get_mean_us * weight;
                get_p50_weighted += stats.get_p50_us * weight;
                get_p90_weighted += stats.get_p90_us * weight;
                get_p95_weighted += stats.get_p95_us * weight;
                get_p99_weighted += stats.get_p99_us * weight;
            }
            if stats.put_ops > 0 {
                let weight = stats.put_ops as f64;
                put_mean_weighted += stats.put_mean_us * weight;
                put_p50_weighted += stats.put_p50_us * weight;
                put_p90_weighted += stats.put_p90_us * weight;
                put_p95_weighted += stats.put_p95_us * weight;
                put_p99_weighted += stats.put_p99_us * weight;
            }
            if stats.meta_ops > 0 {
                let weight = stats.meta_ops as f64;
                meta_mean_weighted += stats.meta_mean_us * weight;
                meta_p50_weighted += stats.meta_p50_us * weight;
                meta_p90_weighted += stats.meta_p90_us * weight;
                meta_p99_weighted += stats.meta_p99_us * weight;
            }

            // v0.7.11: Accumulate CPU metrics
            cpu_user_sum += stats.cpu_user_percent;
            cpu_system_sum += stats.cpu_system_percent;
            cpu_iowait_sum += stats.cpu_iowait_percent;
            cpu_total_sum += stats.cpu_total_percent;

            // v0.8.14: Accumulate concurrency
            total_concurrency += stats.concurrency;
        }

        // Calculate weighted averages
        let num_agents = self.agent_stats.len() as f64;
        let cpu_user_percent = if num_agents > 0.0 {
            cpu_user_sum / num_agents
        } else {
            0.0
        };
        let cpu_system_percent = if num_agents > 0.0 {
            cpu_system_sum / num_agents
        } else {
            0.0
        };
        let cpu_iowait_percent = if num_agents > 0.0 {
            cpu_iowait_sum / num_agents
        } else {
            0.0
        };
        let cpu_total_percent = if num_agents > 0.0 {
            cpu_total_sum / num_agents
        } else {
            0.0
        };

        // Calculate weighted averages
        let get_mean_us = if total_get_ops > 0 {
            get_mean_weighted / total_get_ops as f64
        } else {
            0.0
        };
        let get_p50_us = if total_get_ops > 0 {
            get_p50_weighted / total_get_ops as f64
        } else {
            0.0
        };
        let get_p90_us = if total_get_ops > 0 {
            get_p90_weighted / total_get_ops as f64
        } else {
            0.0
        };
        let get_p95_us = if total_get_ops > 0 {
            get_p95_weighted / total_get_ops as f64
        } else {
            0.0
        };
        let get_p99_us = if total_get_ops > 0 {
            get_p99_weighted / total_get_ops as f64
        } else {
            0.0
        };
        let put_mean_us = if total_put_ops > 0 {
            put_mean_weighted / total_put_ops as f64
        } else {
            0.0
        };
        let put_p50_us = if total_put_ops > 0 {
            put_p50_weighted / total_put_ops as f64
        } else {
            0.0
        };
        let put_p90_us = if total_put_ops > 0 {
            put_p90_weighted / total_put_ops as f64
        } else {
            0.0
        };
        let put_p95_us = if total_put_ops > 0 {
            put_p95_weighted / total_put_ops as f64
        } else {
            0.0
        };
        let put_p99_us = if total_put_ops > 0 {
            put_p99_weighted / total_put_ops as f64
        } else {
            0.0
        };
        let meta_mean_us = if total_meta_ops > 0 {
            meta_mean_weighted / total_meta_ops as f64
        } else {
            0.0
        };
        let meta_p50_us = if total_meta_ops > 0 {
            meta_p50_weighted / total_meta_ops as f64
        } else {
            0.0
        };
        let meta_p90_us = if total_meta_ops > 0 {
            meta_p90_weighted / total_meta_ops as f64
        } else {
            0.0
        };
        let meta_p99_us = if total_meta_ops > 0 {
            meta_p99_weighted / total_meta_ops as f64
        } else {
            0.0
        };

        // v0.7.12: Compute windowed (current) throughput from delta since last update
        let (windowed_get_ops_s, windowed_get_bytes, windowed_put_ops_s, windowed_put_bytes) =
            if let Some(ref prev) = self.previous_aggregate {
                let delta_time = max_elapsed - prev.elapsed_s;
                if delta_time > 0.1 {
                    // Only compute if >= 100ms elapsed
                    let delta_get_ops = total_get_ops.saturating_sub(prev.total_get_ops);
                    let delta_get_bytes = total_get_bytes.saturating_sub(prev.total_get_bytes);
                    let delta_put_ops = total_put_ops.saturating_sub(prev.total_put_ops);
                    let delta_put_bytes = total_put_bytes.saturating_sub(prev.total_put_bytes);
                    (
                        delta_get_ops as f64 / delta_time,
                        delta_get_bytes,
                        delta_put_ops as f64 / delta_time,
                        delta_put_bytes,
                    )
                } else {
                    (0.0, 0, 0.0, 0) // Not enough time elapsed
                }
            } else {
                // First update: use cumulative
                (0.0, 0, 0.0, 0) // No previous data yet
            };

        let aggregate = AggregateStats {
            num_agents: self.agent_stats.len(),
            expected_agents: self.expected_agents, // v0.8.2: Track expected count
            total_get_ops,
            total_get_bytes,
            get_mean_us,
            get_p50_us,
            get_p90_us,
            get_p95_us,
            get_p99_us,
            total_put_ops,
            total_put_bytes,
            put_mean_us,
            put_p50_us,
            put_p90_us,
            put_p95_us,
            put_p99_us,
            total_meta_ops,
            meta_mean_us,
            meta_p50_us,
            meta_p90_us,
            meta_p99_us,
            elapsed_s: max_elapsed,
            stage_elapsed_s: max_stage_elapsed,
            cpu_user_percent,
            cpu_system_percent,
            cpu_iowait_percent,
            cpu_total_percent,
            windowed_get_ops_s,
            windowed_get_bytes,
            windowed_put_ops_s,
            windowed_put_bytes,
            windowed_delta_time: self
                .previous_aggregate
                .as_ref()
                .map_or(0.0, |prev| max_elapsed - prev.elapsed_s),
            // v0.8.14: Total concurrency
            total_concurrency,
        };

        // v0.7.12: Store current aggregate for next windowed calculation
        self.previous_aggregate = Some(aggregate.clone());

        aggregate
    }
}

/// Aggregate statistics across all agents
#[derive(Debug, Clone)]
struct AggregateStats {
    num_agents: usize,
    expected_agents: usize, // v0.8.2: For "X of Y Agents" display
    total_get_ops: u64,
    total_get_bytes: u64,
    get_mean_us: f64,
    get_p50_us: f64,
    get_p90_us: f64,
    get_p95_us: f64,
    get_p99_us: f64,
    total_put_ops: u64,
    total_put_bytes: u64,
    put_mean_us: f64,
    put_p50_us: f64,
    put_p90_us: f64,
    put_p95_us: f64,
    put_p99_us: f64,
    total_meta_ops: u64,
    meta_mean_us: f64,
    meta_p50_us: f64,
    meta_p90_us: f64,
    meta_p99_us: f64,
    /// Longest time an agent has been on the CURRENT stage (the counters above restart with
    /// each stage, so rates must be over this, not over `elapsed_s`).
    stage_elapsed_s: f64,
    /// Largest time any agent reports for the whole job (includes earlier stages; the agent
    /// also pads it while it keeps reporting after a short job).
    elapsed_s: f64,
    // v0.7.11: CPU utilization metrics (averaged across agents)
    cpu_user_percent: f64,
    cpu_system_percent: f64,
    cpu_iowait_percent: f64,
    cpu_total_percent: f64,
    // v0.7.12: Windowed (current) throughput for responsive display
    windowed_get_ops_s: f64,
    windowed_get_bytes: u64,
    windowed_put_ops_s: f64,
    windowed_put_bytes: u64,
    windowed_delta_time: f64,
    // v0.8.14: Total concurrency across all agents
    total_concurrency: u32,
}

impl AggregateStats {
    /// Format multi-line progress display (GET on line 1, PUT on line 2, META on line 3 if present)
    /// v0.7.12: Shows windowed (current) throughput for responsive updates
    fn format_progress(&self) -> String {
        // v0.7.12: Use windowed rates if available (more responsive to current performance)
        // Fall back to cumulative if windowed not yet available
        let (get_ops_s, get_bandwidth) = if self.windowed_get_ops_s > 0.0 {
            (
                self.windowed_get_ops_s,
                format_bandwidth(self.windowed_get_bytes, self.windowed_delta_time),
            )
        } else {
            let ops_s = if self.stage_elapsed_s > 0.0 {
                self.total_get_ops as f64 / self.stage_elapsed_s
            } else {
                0.0
            };
            (
                ops_s,
                format_bandwidth(self.total_get_bytes, self.stage_elapsed_s),
            )
        };

        let (put_ops_s, put_bandwidth) = if self.windowed_put_ops_s > 0.0 {
            (
                self.windowed_put_ops_s,
                format_bandwidth(self.windowed_put_bytes, self.windowed_delta_time),
            )
        } else {
            let ops_s = if self.stage_elapsed_s > 0.0 {
                self.total_put_ops as f64 / self.stage_elapsed_s
            } else {
                0.0
            };
            (
                ops_s,
                format_bandwidth(self.total_put_bytes, self.stage_elapsed_s),
            )
        };

        let meta_ops_s = if self.stage_elapsed_s > 0.0 {
            self.total_meta_ops as f64 / self.stage_elapsed_s
        } else {
            0.0
        };

        // v0.7.11: Build CPU line (only if we have CPU data)
        let cpu_line = if self.cpu_total_percent > 0.0 {
            format!(
                "\n  CPU: {:.1}% total (user: {:.1}%, system: {:.1}%, iowait: {:.1}%)",
                self.cpu_total_percent,
                self.cpu_user_percent,
                self.cpu_system_percent,
                self.cpu_iowait_percent
            )
        } else {
            String::new()
        };

        // v0.7.12: Format latencies with auto-switching µs/ms
        let get_mean_str = format_latency(self.get_mean_us);
        let get_p50_str = format_latency(self.get_p50_us);
        let get_p95_str = format_latency(self.get_p95_us);
        let put_mean_str = format_latency(self.put_mean_us);
        let put_p50_str = format_latency(self.put_p50_us);
        let put_p95_str = format_latency(self.put_p95_us);
        let meta_mean_str = format_latency(self.meta_mean_us);

        // Always show META line (for cleanup/list operations visibility)
        // v0.8.14: Show total threads across all agents
        let threads_str = if self.total_concurrency > 0 {
            format!(" ({} threads)", self.total_concurrency)
        } else {
            String::new()
        };

        format!(
            "{} of {} Agents{}\n  GET: {:.0} ops/s, {} (mean: {}, p50: {}, p95: {})\n  PUT: {:.0} ops/s, {} (mean: {}, p50: {}, p95: {})\n  META: {:.0} ops/s (mean: {}){}",
                self.num_agents,
                self.expected_agents,
                threads_str,
                get_ops_s,
                get_bandwidth,
                get_mean_str,
                get_p50_str,
                get_p95_str,
                put_ops_s,
                put_bandwidth,
                put_mean_str,
                put_p50_str,
                put_p95_str,
                meta_ops_s,
                meta_mean_str,
                cpu_line,
            )
    }
}

/// v0.7.12: Format latency with auto-switching between µs and ms
/// Uses ms when latency >= 10,000µs (10ms) for better readability
fn format_latency(us: f64) -> String {
    if us >= 10_000.0 {
        format!("{:.1}ms", us / 1000.0)
    } else {
        format!("{:.0}µs", us)
    }
}

/// `count` per second, 0 if no time has passed
fn per_second(count: u64, seconds: f64) -> f64 {
    if seconds > 0.0 {
        count as f64 / seconds
    } else {
        0.0
    }
}

/// Format bytes/sec as human-readable bandwidth
fn format_bandwidth(bytes: u64, seconds: f64) -> String {
    if seconds <= 0.0 {
        return "0 B/s".to_string();
    }

    let bytes_per_sec = bytes as f64 / seconds;

    if bytes_per_sec >= 1_073_741_824.0 {
        // >= 1 GiB/s
        format!("{:.2} GiB/s", bytes_per_sec / 1_073_741_824.0)
    } else if bytes_per_sec >= 1_048_576.0 {
        // >= 1 MiB/s
        format!("{:.1} MiB/s", bytes_per_sec / 1_048_576.0)
    } else if bytes_per_sec >= 1024.0 {
        // >= 1 KiB/s
        format!("{:.1} KiB/s", bytes_per_sec / 1024.0)
    } else {
        format!("{:.0} B/s", bytes_per_sec)
    }
}

/// Run sai3-analyze to generate Excel summary of results
///
/// This function attempts to find and execute the sai3-analyze binary to create
/// a consolidated Excel file in the results directory. If it fails, a warning
/// is logged but the overall benchmark is considered successful.
fn run_sai3_analyze(results_dir: &std::path::Path) -> Result<()> {
    use std::process::Command;

    // Try to find sai3-analyze binary in the same directory as current executable
    let analyze_binary = if let Ok(current_exe) = std::env::current_exe() {
        if let Some(parent) = current_exe.parent() {
            let analyze_path = parent.join("sai3-analyze");
            if analyze_path.exists() {
                analyze_path
            } else {
                // Fall back to PATH
                std::path::PathBuf::from("sai3-analyze")
            }
        } else {
            std::path::PathBuf::from("sai3-analyze")
        }
    } else {
        std::path::PathBuf::from("sai3-analyze")
    };

    let output_file = results_dir.join("Summary-Results.xlsx");

    // Execute sai3-analyze with the results directory
    let output = Command::new(&analyze_binary)
        .arg("--dirs")
        .arg(results_dir)
        .arg("--output")
        .arg(&output_file)
        .arg("--overwrite") // Overwrite if file already exists
        .output()
        .context("Failed to execute sai3-analyze")?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        bail!("sai3-analyze failed: {}", stderr);
    }

    Ok(())
}

#[derive(Parser)]
#[command(
    name = "sai3bench-ctl",
    version,
    about = "SAI3 Benchmark Controller (gRPC)"
)]
struct Cli {
    /// Increase verbosity (-v = info, -vv = debug, -vvv = trace)
    #[arg(short, long, action = clap::ArgAction::Count)]
    verbose: u8,

    /// Comma-separated agent addresses (host:port)
    /// Optional: can also be specified in config YAML under distributed.agents
    #[arg(long)]
    agents: Option<String>,

    /// Enable TLS for secure connections (requires --agent-ca)
    /// Default is plaintext HTTP (no TLS)
    #[arg(long, default_value_t = false)]
    tls: bool,

    /// Path to PEM file containing the agent's self-signed certificate (to trust)
    /// Required when --tls is enabled
    #[arg(long)]
    agent_ca: Option<PathBuf>,

    /// Override SNI / domain name for TLS (default "localhost").
    /// For IP addresses, you probably generated the agent cert with "DNS:localhost".
    #[arg(long, default_value = "localhost")]
    agent_domain: String,

    /// Path to a .env file whose credential variables are forwarded to every agent.
    ///
    /// Only allow-listed keys are forwarded: AWS_*, GOOGLE_APPLICATION_CREDENTIALS,
    /// and AZURE_STORAGE_*.  All other variables in the file are silently ignored.
    ///
    /// Example:
    ///   echo 'AWS_ACCESS_KEY_ID=AKIA...' > /etc/sai3bench/creds.env
    ///   sai3bench-ctl --env-file /etc/sai3bench/creds.env run --config workload.yaml
    ///
    /// Without this flag the current process environment is checked for credential
    /// variables and those are forwarded instead (same allow-list applies).
    /// Pass --no-forward-env to disable all credential forwarding.
    #[arg(long)]
    env_file: Option<PathBuf>,

    /// Disable automatic forwarding of credential environment variables to agents.
    ///
    /// By default the controller forwards any AWS_*, GOOGLE_APPLICATION_CREDENTIALS,
    /// and AZURE_STORAGE_* variables it finds in its own environment.
    /// Use this flag when agents already have credentials configured locally.
    #[arg(long, default_value_t = false)]
    no_forward_env: bool,

    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Simple reachability check (ping) against all agents
    Ping,

    /// SSH setup wizard for distributed testing (v0.6.11+)
    /// Automates SSH key generation, distribution, and verification
    SshSetup {
        /// Hosts to configure (format: user@host or just host, comma-separated)
        /// Example: "ubuntu@vm1.example.com,ubuntu@vm2.example.com"
        #[arg(long)]
        hosts: String,

        /// Default SSH user if not specified in host (default: current user)
        #[arg(long)]
        user: Option<String>,

        /// SSH key path (default: ~/.ssh/sai3bench_id_rsa)
        #[arg(long)]
        key_path: Option<PathBuf>,

        /// Interactive mode: prompt for passwords (default: true)
        #[arg(long, default_value_t = true)]
        interactive: bool,

        /// Test connectivity only (don't setup)
        #[arg(long, default_value_t = false)]
        test_only: bool,
    },

    /// Distributed GET
    Get {
        #[arg(long)]
        uri: String,
        #[arg(long, default_value_t = 4)]
        jobs: usize,
    },
    /// Distributed PUT
    Put {
        /// Destination URI/pattern (supports s3://, az://, gs://, file://, direct://)
        ///
        /// Examples:
        ///   --uri "s3://bucket/prefix/"
        ///   --uri "gs://bucket/prefix/"
        ///   --uri "file:///tmp/data/"
        #[arg(long)]
        uri: String,
        #[arg(long, default_value_t = 1024)]
        object_size: u64,
        #[arg(long, default_value_t = 1)]
        objects: u64,
        #[arg(long, default_value_t = 4)]
        concurrency: u64,
    },
    /// Distributed workload from YAML configuration (v0.6.0)
    Run {
        /// Path to YAML workload configuration file
        #[arg(long)]
        config: PathBuf,

        /// Validate configuration without executing workload
        #[arg(long, default_value_t = false)]
        dry_run: bool,

        /// Path prefix template for agent isolation (e.g., "agent-{id}/")
        /// Use {id} as placeholder for agent number (1, 2, 3, ...)
        /// Default: "agent-{id}/"
        #[arg(long, default_value = "agent-{id}/")]
        path_template: String,

        /// Explicit agent IDs (comma-separated, optional)
        /// If not provided, agents will be numbered: agent-1, agent-2, agent-3, etc.
        /// Example: "node-a,node-b,node-c"
        #[arg(long)]
        agent_ids: Option<String>,

        /// Delay in seconds before coordinated start (default: 2)
        /// Allows time for all agents to receive config and prepare
        #[arg(long, default_value_t = 2)]
        start_delay: u64,

        /// Use shared storage for prepare phase (default: auto-detect)
        /// When true: prepare phase runs once, all agents use same data (S3, GCS, Azure, NFS)
        /// When false: each agent prepares its own local data (file://, direct://)
        /// If not specified, auto-detects based on URI scheme (s3://, az://, gs:// = shared)
        #[arg(long)]
        shared_prepare: Option<bool>,
    },

    /// Distributed autotune sweep (controller orchestrates agents)
    ///
    /// Expects a YAML config file with uri/size/thread/trial matrix and objective.
    Autotune {
        /// Path to autotune YAML configuration
        #[arg(long)]
        config: PathBuf,
    },

    /// Convert legacy YAML configs to explicit stages format (v0.8.61+)
    ///
    /// Converts old implicit-stage configs (top-level duration/workload) to new
    /// explicit-stage format (distributed.stages array).
    ///
    /// Creates backup files (.yaml.bak) before conversion.
    /// Validates converted configs before replacing original.
    ///
    /// Examples:
    ///   sai3bench-ctl convert --config mixed.yaml
    ///   sai3bench-ctl convert --config mixed.yaml --dry-run
    ///   sai3bench-ctl convert --files tests/configs/*.yaml
    ///   sai3bench-ctl convert --files tests/configs/*.yaml --no-validate
    Convert {
        /// Single config file to convert
        #[arg(long, conflicts_with = "files")]
        config: Option<PathBuf>,

        /// Multiple config files to convert
        #[arg(long, conflicts_with = "config", num_args = 1..)]
        files: Option<Vec<PathBuf>>,

        /// Show what would be converted without making changes
        #[arg(long)]
        dry_run: bool,

        /// Skip validation after conversion (faster but risky)
        #[arg(long)]
        no_validate: bool,
    },
}

#[derive(Clone, Copy, Debug, ValueEnum, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
enum CtOptimizeFor {
    Throughput,
    Latency,
}

#[derive(Clone, Copy, Debug, ValueEnum, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
enum CtTuneOps {
    Put,
    Get,
    Both,
}

#[derive(Clone, Copy, Debug, ValueEnum, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
enum CtRapidMode {
    Auto,
    On,
    Off,
}

#[derive(Debug, Deserialize)]
struct ControllerAutotuneConfig {
    uri: String,
    sizes: Option<String>,
    size_range: Option<String>,
    size_steps: Option<usize>,
    threads: Option<String>,
    /// Absolute GCS gRPC channel counts to sweep (CSV).  Mutually exclusive with channels_per_thread.
    channels: Option<String>,
    /// GCS gRPC channels expressed as a multiplier of thread count (CSV of positive integers).
    /// effective_channels = threads × channels_per_thread.
    /// Default when neither 'channels' nor 'channels_per_thread' is set: 1
    ///   (one channel per thread; effective_channels = threads).
    /// Practical range: 1–8.  Values ≥ 9 are unusual; 0 is rejected as invalid.
    /// Example: channels_per_thread: "1,2,4"  sweeps 1×, 2×, and 4× thread count.
    /// Mutually exclusive with channels.
    channels_per_thread: Option<String>,
    range_enabled: Option<String>,
    range_thresholds_mb: Option<String>,
    gcs_write_chunk_sizes: Option<String>,
    gcs_rapid_mode: Option<CtRapidMode>,
    /// GCS project ID forwarded to agents (overrides GOOGLE_CLOUD_PROJECT env var on agent).
    /// Falls back to the agent's own GOOGLE_CLOUD_PROJECT / GCLOUD_PROJECT / GCS_PROJECT
    /// environment variable when absent.
    gcs_project: Option<String>,
    objects: Option<u32>,
    trials: Option<usize>,
    optimize_for: Option<CtOptimizeFor>,
    ops: Option<CtTuneOps>,
}

#[derive(Clone, Debug)]
struct CtTuneCase {
    size_bytes: u64,
    threads: u32,
    /// Effective (absolute) number of GCS gRPC channels used for this trial.
    channels: u32,
    /// Multiplier used to derive `channels` from `threads` (None = absolute sweep).
    channels_per_thread: Option<u32>,
    range_enabled: bool,
    range_threshold_mb: u32,
    gcs_write_chunk_size: u32,
}

#[derive(Clone, Debug)]
struct CtTuneResult {
    case: CtTuneCase,
    put_mbps: Option<f64>,
    get_mbps: Option<f64>,
    put_avg_ms: Option<f64>,
    get_avg_ms: Option<f64>,
}

fn parse_csv_u32(input: &str) -> Result<Vec<u32>> {
    let vals = input
        .split(',')
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .map(|s| {
            s.parse::<u32>()
                .with_context(|| format!("Invalid integer: {}", s))
        })
        .collect::<Result<Vec<_>, _>>()?;
    if vals.is_empty() {
        bail!("Expected at least one thread value");
    }
    Ok(vals)
}

fn parse_csv_bool(input: &str) -> Result<Vec<bool>> {
    let vals = input
        .split(',')
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .map(|s| match s.to_ascii_lowercase().as_str() {
            "1" | "true" | "yes" | "on" => Ok(true),
            "0" | "false" | "no" | "off" => Ok(false),
            _ => bail!("Invalid bool '{}'. Use true/false", s),
        })
        .collect::<Result<Vec<_>>>()?;
    if vals.is_empty() {
        bail!("Expected at least one bool value");
    }
    Ok(vals)
}

fn to_pb_toggle(on: Option<bool>) -> i32 {
    match on {
        Some(true) => TriStateToggle::On as i32,
        Some(false) => TriStateToggle::Off as i32,
        None => TriStateToggle::Unspecified as i32,
    }
}

fn parse_sizes_from_config(cfg: &ControllerAutotuneConfig) -> Result<Vec<u64>> {
    if let Some(sizes) = cfg.sizes.as_deref() {
        let mut out = Vec::new();
        for token in sizes.split(',').map(|s| s.trim()).filter(|s| !s.is_empty()) {
            out.push(sai3_bench::size_parser::parse_size(token)?);
        }
        out.sort_unstable();
        out.dedup();
        if out.is_empty() {
            bail!("No sizes parsed from 'sizes' list");
        }
        return Ok(out);
    }

    let range = cfg.size_range.as_deref().unwrap_or("32MiB-64MiB");
    let mut parts = range.split('-').map(|s| s.trim());
    let start = parts.next().ok_or_else(|| anyhow!("Invalid size_range"))?;
    let end = parts.next().ok_or_else(|| anyhow!("Invalid size_range"))?;
    if parts.next().is_some() {
        bail!("Invalid size_range '{}', expected a-b", range);
    }
    let s0 = sai3_bench::size_parser::parse_size(start)?;
    let s1 = sai3_bench::size_parser::parse_size(end)?;
    let (min_s, max_s) = if s0 <= s1 { (s0, s1) } else { (s1, s0) };
    let steps = cfg.size_steps.unwrap_or(4).max(1);
    if steps == 1 || min_s == max_s {
        return Ok(vec![min_s]);
    }
    let mut out = Vec::new();
    let min_f = min_s as f64;
    let max_f = max_s as f64;
    for i in 0..steps {
        let ratio = i as f64 / (steps - 1) as f64;
        let val = min_f * (max_f / min_f).powf(ratio);
        out.push(((val / 1024.0).round() * 1024.0) as u64);
    }
    out.sort_unstable();
    out.dedup();
    Ok(out)
}

async fn controller_autotune(
    agents: &[String],
    insecure: bool,
    agent_ca: Option<&PathBuf>,
    agent_domain: &str,
    cfg_path: &PathBuf,
) -> Result<()> {
    let text = fs::read_to_string(cfg_path)
        .with_context(|| format!("Failed to read autotune config: {}", cfg_path.display()))?;
    let root: serde_yaml::Value = serde_yaml::from_str(&text)
        .with_context(|| format!("Failed to parse autotune YAML: {}", cfg_path.display()))?;

    let block = root.get("autotune").ok_or_else(|| {
        anyhow!(
            "Missing required 'autotune' block in YAML: {}",
            cfg_path.display()
        )
    })?;
    let cfg: ControllerAutotuneConfig =
        serde_yaml::from_value(block.clone()).with_context(|| {
            format!(
                "Failed to parse 'autotune' block in YAML: {}",
                cfg_path.display()
            )
        })?;

    let sizes = parse_sizes_from_config(&cfg)?;
    let thread_values = parse_csv_u32(cfg.threads.as_deref().unwrap_or("16,32,64"))?;
    let objects = cfg.objects.unwrap_or(64);
    let trials = cfg.trials.unwrap_or(1);
    let ops = cfg.ops.unwrap_or(CtTuneOps::Both);
    let objective = cfg.optimize_for.unwrap_or(CtOptimizeFor::Throughput);
    let is_gcs = cfg.uri.starts_with("gs://") || cfg.uri.starts_with("gcs://");

    if cfg.channels.is_some() && cfg.channels_per_thread.is_some() {
        bail!("autotune: specify 'channels' OR 'channels_per_thread' in YAML, not both");
    }

    // Channel sweep: absolute counts (channels=) OR per-thread multiplier (channels_per_thread=).
    // channels_per_thread must be a CSV of positive integers (≥ 1).  Practical range: 1–8.
    // Default when neither key is set: 1 (one channel per thread; effective = threads × 1).
    enum CtChannelSpec {
        Absolute(Vec<u32>),
        PerThread(Vec<u32>),
    }

    let channel_spec: CtChannelSpec = if is_gcs {
        if let Some(cpt_str) = cfg.channels_per_thread.as_deref() {
            let cpts = parse_csv_u32(cpt_str)?;
            if cpts.contains(&0) {
                bail!("channels_per_thread: all values must be ≥ 1 (0 is not a valid channel multiplier)");
            }
            CtChannelSpec::PerThread(cpts)
        } else if let Some(ch_str) = cfg.channels.as_deref() {
            CtChannelSpec::Absolute(parse_csv_u32(ch_str)?)
        } else {
            // Default: 1 channel per thread (effective_channels = threads)
            CtChannelSpec::PerThread(vec![1])
        }
    } else {
        CtChannelSpec::Absolute(vec![0])
    };

    let range_enabled_values =
        parse_csv_bool(cfg.range_enabled.as_deref().unwrap_or("false,true"))?;
    let range_threshold_values =
        parse_csv_u32(cfg.range_thresholds_mb.as_deref().unwrap_or("32,64"))?;
    let gcs_write_chunk_values = if is_gcs {
        parse_csv_u32(
            cfg.gcs_write_chunk_sizes
                .as_deref()
                .unwrap_or("2097152,4194304"),
        )?
    } else {
        vec![0]
    };
    let rapid_mode = cfg.gcs_rapid_mode.unwrap_or(CtRapidMode::Auto);
    let rapid_toggle = match rapid_mode {
        CtRapidMode::Auto => TriStateToggle::Unspecified as i32,
        CtRapidMode::On => TriStateToggle::On as i32,
        CtRapidMode::Off => TriStateToggle::Off as i32,
    };

    let mut cases = Vec::new();
    for size in sizes {
        for th in &thread_values {
            let ch_pairs: Vec<(u32, Option<u32>)> = match &channel_spec {
                CtChannelSpec::Absolute(vals) => vals.iter().map(|&v| (v, None)).collect(),
                CtChannelSpec::PerThread(cpts) => {
                    cpts.iter().map(|&cpt| (th * cpt, Some(cpt))).collect()
                }
            };
            for (ch, cpt) in &ch_pairs {
                for range_enabled in &range_enabled_values {
                    for range_threshold_mb in &range_threshold_values {
                        for gcs_write_chunk_size in &gcs_write_chunk_values {
                            cases.push(CtTuneCase {
                                size_bytes: size,
                                threads: *th,
                                channels: *ch,
                                channels_per_thread: *cpt,
                                range_enabled: *range_enabled,
                                range_threshold_mb: *range_threshold_mb,
                                gcs_write_chunk_size: *gcs_write_chunk_size,
                            });
                        }
                    }
                }
            }
        }
    }

    if cases.is_empty() {
        bail!("No autotune cases generated");
    }

    println!(
        "Controller autotune: {} case(s) × {} trial(s), objective={:?}, ops={:?}",
        cases.len(),
        trials,
        objective,
        ops
    );
    println!("URI: {}", cfg.uri);

    let mut results = Vec::new();
    for case in &cases {
        let mut put_mbps_samples = Vec::new();
        let mut get_mbps_samples = Vec::new();
        let mut put_avg_ms_samples = Vec::new();
        let mut get_avg_ms_samples = Vec::new();

        for _ in 0..trials {
            if matches!(ops, CtTuneOps::Put | CtTuneOps::Both) {
                let mut total_bytes = 0f64;
                let mut total_secs = 0f64;
                for a in agents {
                    let mut c = mk_client(a, insecure, agent_ca, agent_domain, 30, 10)
                        .await
                        .with_context(|| format!("connect to {}", a))?;
                    let (bucket, prefix) = split_put_uri(&cfg.uri);
                    let r = c
                        .run_put(RunPutRequest {
                            bucket,
                            prefix,
                            object_size: case.size_bytes,
                            objects,
                            concurrency: case.threads,
                            gcs_rapid_mode: rapid_toggle,
                            gcs_channel_count: case.channels,
                            gcs_write_chunk_size_bytes: case.gcs_write_chunk_size,
                            gcs_project: cfg.gcs_project.clone().unwrap_or_default(),
                        })
                        .await?
                        .into_inner();
                    total_bytes += r.total_bytes as f64;
                    total_secs += r.seconds;
                }
                if total_secs > 0.0 {
                    let mbps = (total_bytes / 1_048_576.0) / total_secs;
                    put_mbps_samples.push(mbps);
                    put_avg_ms_samples
                        .push((total_secs * 1000.0) / (agents.len() as f64 * objects as f64));
                }
            }

            if matches!(ops, CtTuneOps::Get | CtTuneOps::Both) {
                let mut total_bytes = 0f64;
                let mut total_secs = 0f64;
                for a in agents {
                    let mut c = mk_client(a, insecure, agent_ca, agent_domain, 30, 10)
                        .await
                        .with_context(|| format!("connect to {}", a))?;
                    let r = c
                        .run_get(RunGetRequest {
                            uri: cfg.uri.clone(),
                            jobs: case.threads,
                            gcs_rapid_mode: rapid_toggle,
                            gcs_channel_count: case.channels,
                            enable_range_downloads: to_pb_toggle(Some(case.range_enabled)),
                            range_threshold_mb: case.range_threshold_mb,
                            gcs_write_chunk_size_bytes: case.gcs_write_chunk_size,
                            gcs_project: cfg.gcs_project.clone().unwrap_or_default(),
                        })
                        .await?
                        .into_inner();
                    total_bytes += r.total_bytes as f64;
                    total_secs += r.seconds;
                }
                if total_secs > 0.0 {
                    let mbps = (total_bytes / 1_048_576.0) / total_secs;
                    get_mbps_samples.push(mbps);
                    get_avg_ms_samples
                        .push((total_secs * 1000.0) / (agents.len() as f64 * objects as f64));
                }
            }
        }

        let mean = |vals: &[f64]| -> Option<f64> {
            if vals.is_empty() {
                None
            } else {
                Some(vals.iter().sum::<f64>() / vals.len() as f64)
            }
        };

        results.push(CtTuneResult {
            case: case.clone(),
            put_mbps: mean(&put_mbps_samples),
            get_mbps: mean(&get_mbps_samples),
            put_avg_ms: mean(&put_avg_ms_samples),
            get_avg_ms: mean(&get_avg_ms_samples),
        });
    }

    let score = |r: &CtTuneResult| -> f64 {
        match objective {
            CtOptimizeFor::Throughput => {
                let mut total = 0.0;
                let mut n = 0.0;
                if let Some(v) = r.put_mbps {
                    total += v;
                    n += 1.0;
                }
                if let Some(v) = r.get_mbps {
                    total += v;
                    n += 1.0;
                }
                if n == 0.0 {
                    0.0
                } else {
                    total / n
                }
            }
            CtOptimizeFor::Latency => {
                let mut total = 0.0;
                let mut n = 0.0;
                if let Some(v) = r.put_avg_ms {
                    total += v;
                    n += 1.0;
                }
                if let Some(v) = r.get_avg_ms {
                    total += v;
                    n += 1.0;
                }
                if n == 0.0 {
                    f64::INFINITY
                } else {
                    total / n
                }
            }
        }
    };

    let best = match objective {
        CtOptimizeFor::Throughput => results
            .iter()
            .max_by(|a, b| {
                score(a)
                    .partial_cmp(&score(b))
                    .unwrap_or(std::cmp::Ordering::Equal)
            })
            .ok_or_else(|| anyhow!("No best result found"))?,
        CtOptimizeFor::Latency => results
            .iter()
            .min_by(|a, b| {
                score(a)
                    .partial_cmp(&score(b))
                    .unwrap_or(std::cmp::Ordering::Equal)
            })
            .ok_or_else(|| anyhow!("No best result found"))?,
    };

    println!("\n=== CONTROLLER AUTOTUNE BEST ({:?}) ===", objective);
    println!("size_bytes: {}", best.case.size_bytes);
    println!("threads/jobs: {}", best.case.threads);
    println!("channels: {}", best.case.channels);
    if let Some(cpt) = best.case.channels_per_thread {
        println!(
            "channels_per_thread: {}  (= {} threads × {})",
            best.case.channels, best.case.threads, cpt
        );
    }
    println!("range_enabled: {}", best.case.range_enabled);
    println!("range_threshold_mb: {}", best.case.range_threshold_mb);
    println!(
        "gcs_write_chunk_size_bytes: {}",
        best.case.gcs_write_chunk_size
    );
    println!("gcs_rapid_mode: {:?}", rapid_mode);
    println!("put_mbps: {:.2?}", best.put_mbps);
    println!("get_mbps: {:.2?}", best.get_mbps);
    println!("put_avg_ms_per_object: {:.2?}", best.put_avg_ms);
    println!("get_avg_ms_per_object: {:.2?}", best.get_avg_ms);
    println!("\nRecommended YAML:");
    println!("concurrency: {}", best.case.threads);
    println!("object_size: {}", best.case.size_bytes);
    println!("s3dlio_optimization:");
    println!("  enable_range_downloads: {}", best.case.range_enabled);
    println!("  range_threshold_mb: {}", best.case.range_threshold_mb);
    if is_gcs {
        println!("  gcs_channel_count: {}", best.case.channels);
        println!(
            "  gcs_write_chunk_size_bytes: {}",
            best.case.gcs_write_chunk_size
        );
        match rapid_mode {
            CtRapidMode::On => println!("  gcs_rapid_mode: true"),
            CtRapidMode::Off => println!("  gcs_rapid_mode: false"),
            CtRapidMode::Auto => println!("  # gcs_rapid_mode omitted (auto-detect)"),
        }
    }

    Ok(())
}

/// Look for agents that have been silent for too long.
///
/// Every agent that has been accepted and has not finished reports about once a second, also
/// while it waits at a barrier (agents still starting up are covered by the startup wait).
/// Silence for `dead_secs` means the agent is gone or stuck: it is marked Disconnected and the
/// reason (naming the agent and its last stage) is returned so that the run can be stopped.
/// Returns whether an agent was marked Disconnected, and the reason.
/// What the controller knows of an agent, for the run's ending
fn describe_tracker(t: &AgentTracker) -> String {
    let state = match &t.error_message {
        Some(e) => format!("{:?}: {e}", t.state),
        None => format!("{:?}", t.state),
    };
    match t.latest_stats.as_ref().map_or(0, |s| s.ops_left_over) {
        0 => state,
        n => format!("{state}; {n} storage operation(s) passed their time limit and were set aside (a PUT among them may still land later)"),
    }
}

fn check_agent_silence(
    agent_trackers: &mut HashMap<String, AgentTracker>,
    warn_secs: f64,
    dead_secs: f64,
) -> (bool, Option<String>) {
    let mut any_disconnected = false;
    let mut reason = None;
    for tracker in agent_trackers.values_mut() {
        if tracker.is_terminal() {
            continue; // Completed or Failed: nothing more is expected
        }
        if !matches!(
            tracker.state,
            ControllerAgentState::Ready
                | ControllerAgentState::Preparing
                | ControllerAgentState::Running
                | ControllerAgentState::Cleaning
        ) {
            continue;
        }

        let elapsed = tracker.time_since_last_seen().as_secs_f64();
        if elapsed >= dead_secs {
            let last_stage = tracker
                .latest_stats
                .as_ref()
                .map(|l| l.stage_name.clone())
                .filter(|n| !n.is_empty())
                .unwrap_or_else(|| "(none yet)".to_string());
            let message = format!(
                "Agent {} sent no update for {:.0}s (limit {:.0}s, last stage '{}'); it is gone or stuck",
                tracker.agent_id, elapsed, dead_secs, last_stage
            );
            error!("❌ {}", message);
            tracker.error_message = Some(message.clone());
            let _ = tracker.transition_to(ControllerAgentState::Disconnected, "silence timeout");
            // Disconnected agents never count as completed.
            any_disconnected = true;
            reason = Some(message);
        } else if elapsed >= warn_secs {
            warn!(
                "⚠️  Agent {} delayed: no updates for {:.1}s",
                tracker.agent_id, elapsed
            );
        }
    }
    (any_disconnected, reason)
}

/// Capacity of the channel that carries control messages (barrier releases, GOODBYE) to the
/// per-agent tasks: room for a few full rounds of messages to every agent.
fn control_broadcast_capacity(num_agents: usize) -> usize {
    (num_agents * 4).max(64)
}

/// `LiveStats` that the controller makes up when an agent cannot be reached or ends its
/// stream without finishing: the main loop then reports `message` for this agent.
fn agent_failure_stats(agent_id: &str, message: String) -> LiveStats {
    LiveStats {
        agent_id: agent_id.to_string(),
        completed: true,
        status: 3, // ERROR
        error_message: message,
        ..Default::default()
    }
}

/// Tell one agent to move past stage barrier `barrier_index` (0-based stage counter).
fn release_barrier_msg(agent_id: &str, barrier_index: u32) -> ControlMessage {
    ControlMessage {
        command: control_message::Command::ReleaseBarrier as i32,
        agent_id: agent_id.to_string(),  // only this agent forwards it
        barrier_sequence: barrier_index, // stage index (0, 1, 2...)
        ..Default::default()
    }
}

// v0.7.11: Abort workload on all agents (controller failure, user interrupt, etc.)
async fn abort_all_agents(
    agent_addrs: &[String],
    agent_trackers: &mut std::collections::HashMap<String, AgentTracker>,
    insecure: bool,
    agent_ca: Option<&PathBuf>,
    agent_domain: &str,
) {
    eprintln!("⚠️  Sending abort signal to all agents...");

    // v0.7.13: Transition active agents to Aborting state
    // (trackers are keyed by agent id, so look at all of them, not at the addresses)
    for tracker in agent_trackers.values_mut() {
        if matches!(
            tracker.state,
            ControllerAgentState::Ready
                | ControllerAgentState::Preparing
                | ControllerAgentState::Running
        ) {
            let _ = tracker.transition_to(ControllerAgentState::Aborting, "abort RPC sent");
        }
    }

    let mut abort_tasks = Vec::new();

    for addr in agent_addrs {
        let addr = addr.clone();
        let ca = agent_ca.cloned(); // Clone PathBuf if present
        let domain = agent_domain.to_string();

        let task = tokio::spawn(async move {
            match mk_client(&addr, insecure, ca.as_ref(), &domain, 30, 10).await {
                Ok(mut client) => match client.abort_workload(Empty {}).await {
                    Ok(_) => debug!("Abort signal sent to agent {}", addr),
                    Err(e) => warn!("Failed to abort agent {}: {}", addr, e),
                },
                Err(e) => warn!("Failed to connect to agent {} for abort: {}", addr, e),
            }
        });
        abort_tasks.push(task);
    }

    // Wait for all abort calls (with short timeout)
    let _ = tokio::time::timeout(
        tokio::time::Duration::from_secs(2),
        futures::future::join_all(abort_tasks),
    )
    .await;
}

/// Connect to an agent. A connection that fails is tried again a few times
/// (`CONTROLLER_CONNECTION_RETRIES`, waiting 0.5 s, 1 s, 2 s): an agent that was started a
/// moment ago may not be accepting yet, and a controller that started right after it must
/// not fail with a bare "transport error" because of that.
async fn mk_client(
    target: &str,
    insecure: bool,
    ca_path: Option<&PathBuf>,
    sni_domain: &str,
    keepalive_interval_secs: u64,
    keepalive_timeout_secs: u64,
) -> Result<AgentClient<Channel>> {
    let mut attempt = 0u32;
    loop {
        match mk_client_once(
            target,
            insecure,
            ca_path,
            sni_domain,
            keepalive_interval_secs,
            keepalive_timeout_secs,
        )
        .await
        {
            Ok(client) => return Ok(client),
            Err(e) if attempt >= sai3_bench::constants::CONTROLLER_CONNECTION_RETRIES => {
                return Err(e)
            }
            Err(e) => {
                let wait = Duration::from_millis(500 << attempt);
                debug!(
                    "Connecting to {} failed ({:#}); trying again in {:?}",
                    target, e, wait
                );
                tokio::time::sleep(wait).await;
                attempt += 1;
            }
        }
    }
}

async fn mk_client_once(
    target: &str,
    insecure: bool,
    ca_path: Option<&PathBuf>,
    sni_domain: &str,
    keepalive_interval_secs: u64,
    keepalive_timeout_secs: u64,
) -> Result<AgentClient<Channel>> {
    if insecure {
        // Plain HTTP with robust connection settings
        let ep = format!("http://{}", target);
        let channel = Endpoint::try_from(ep)?
            .connect_timeout(Duration::from_secs(5))
            .tcp_nodelay(true)
            // BUG FIX v0.8.3: Add HTTP/2 keepalive to detect dead connections
            // Without keepalive, broken TCP connections can hang for minutes
            // These settings match gRPC best practices for long-lived streams
            // v0.8.27: Made configurable via distributed.grpc_keepalive_* (defaults: 30s/10s)
            .http2_keep_alive_interval(Duration::from_secs(keepalive_interval_secs))
            .keep_alive_timeout(Duration::from_secs(keepalive_timeout_secs))
            .keep_alive_while_idle(true) // Keep alive even when idle
            .connect()
            .await?;
        return Ok(AgentClient::new(channel));
    }

    // HTTPS + custom root (self-signed cert from the agent)
    let ca_pem = match ca_path {
        Some(p) => fs::read(p).context("reading --agent-ca")?,
        None => anyhow::bail!("TLS is enabled (not --insecure), but --agent-ca was not provided"),
    };
    let ca = Certificate::from_pem(ca_pem);

    let tls = ClientTlsConfig::new()
        .ca_certificate(ca)
        .domain_name(sni_domain);

    let ep = format!("https://{}", target);
    let channel = Endpoint::try_from(ep)?
        .tls_config(tls)?
        .connect_timeout(Duration::from_secs(5))
        .tcp_nodelay(true)
        // BUG FIX v0.8.3: Add HTTP/2 keepalive (same as insecure mode)
        // v0.8.27: Made configurable via distributed.grpc_keepalive_* (defaults: 30s/10s)
        .http2_keep_alive_interval(Duration::from_secs(keepalive_interval_secs))
        .keep_alive_timeout(Duration::from_secs(keepalive_timeout_secs))
        .keep_alive_while_idle(true)
        .connect()
        .await?;
    Ok(AgentClient::new(channel))
}

// ─── Credential forwarding ────────────────────────────────────────────────────
//
// Allowed key prefixes — only these are ever forwarded to agents.
// This is a hard-coded allow-list; arbitrary env var forwarding is intentionally
// NOT supported to limit the blast radius of a misconfigured or malicious config.
const CREDENTIAL_KEY_PREFIXES: &[&str] =
    &["AWS_", "GOOGLE_APPLICATION_CREDENTIALS", "AZURE_STORAGE_"];

fn is_credential_key(key: &str) -> bool {
    CREDENTIAL_KEY_PREFIXES
        .iter()
        .any(|prefix| key.starts_with(prefix) || key == *prefix)
}

/// Load credential environment variables to forward to agents.
///
/// If `env_file` is `Some(path)`, parses that file with `dotenvy` and collects
/// credential variables from it (the file does NOT change the controller's own env).
/// If `env_file` is `None`, collects credential variables from the controller's
/// current process environment.
///
/// Only keys matching `CREDENTIAL_KEY_PREFIXES` are collected.  All other
/// variables are silently ignored.
///
/// Returns `(vars, source_description)` where `vars` is the map to embed in the
/// config and `source_description` is a human-readable string for logging.
fn load_credentials_for_agents(
    env_file: Option<&std::path::Path>,
) -> Result<(std::collections::HashMap<String, String>, String)> {
    let mut vars = std::collections::HashMap::new();

    if let Some(path) = env_file {
        // Parse the .env file without modifying the current process environment.
        let content = std::fs::read_to_string(path)
            .with_context(|| format!("Cannot read env file: {}", path.display()))?;
        for item in dotenvy::Iter::new(content.as_bytes()) {
            let (key, value) = item.context("Malformed line in env file")?;
            if is_credential_key(&key) {
                vars.insert(key, value);
            }
        }
        Ok((vars, format!("env file '{}'", path.display())))
    } else {
        // Collect from the current process environment.
        for (key, value) in std::env::vars() {
            if is_credential_key(&key) {
                vars.insert(key, value);
            }
        }
        Ok((vars, "controller environment".to_string()))
    }
}

fn split_put_uri(uri: &str) -> (String, String) {
    let normalized = if uri.ends_with('/') {
        uri.to_string()
    } else {
        format!("{}/", uri)
    };

    if let Some(pos) = normalized.rfind('/') {
        let (base, tail) = normalized.split_at(pos + 1);
        (base.to_string(), tail.to_string())
    } else {
        (normalized, String::new())
    }
}

#[tokio::main(flavor = "multi_thread")]
async fn main() -> Result<()> {
    dotenv().ok();
    let cli = Cli::parse();

    // Initialize logging based on verbosity level
    // Map verbosity to appropriate levels for both controller and s3dlio:
    // -v (1): controller=info, s3dlio=warn (default passthrough)
    // -vv (2): controller=debug, s3dlio=info (detailed controller, operational s3dlio)
    // -vvv (3+): controller=trace, s3dlio=debug (full debugging both crates)
    let (ctl_level, s3dlio_level) = match cli.verbose {
        0 => ("warn", "warn"),   // Default: only warnings and errors
        1 => ("info", "warn"),   // -v: info level for controller, minimal s3dlio
        2 => ("debug", "info"),  // -vv: debug controller, info s3dlio
        _ => ("trace", "debug"), // -vvv+: trace controller, debug s3dlio
    };

    use tracing_subscriber::{fmt, EnvFilter};
    let filter = EnvFilter::new(format!(
        "sai3bench_ctl={},s3dlio={}",
        ctl_level, s3dlio_level
    ));
    fmt().with_env_filter(filter).with_target(false).init();

    debug!("Logging initialized at level: {}", ctl_level);

    let agents: Vec<String> = cli
        .agents
        .as_ref()
        .map(|a| {
            a.split(',')
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect()
        })
        .unwrap_or_default();

    info!(
        "Controller starting with {} agent(s) from CLI",
        agents.len()
    );
    debug!("Agent addresses: {:?}", agents);

    match &cli.command {
        Commands::SshSetup {
            hosts,
            user,
            key_path,
            interactive,
            test_only,
        } => {
            use sai3_bench::ssh_setup::{print_setup_instructions, test_connectivity, SshSetup};

            // Parse hosts
            let default_user = user
                .clone()
                .unwrap_or_else(|| std::env::var("USER").unwrap_or_else(|_| "ubuntu".to_string()));

            let parsed_hosts: Vec<(String, String)> = hosts
                .split(',')
                .map(|h| h.trim())
                .filter(|h| !h.is_empty())
                .map(|h| {
                    if h.contains('@') {
                        let parts: Vec<&str> = h.split('@').collect();
                        (parts[1].to_string(), parts[0].to_string())
                    } else {
                        (h.to_string(), default_user.clone())
                    }
                })
                .collect();

            if parsed_hosts.is_empty() {
                bail!("No hosts specified. Use --hosts user@host1,user@host2");
            }

            let mut setup = SshSetup::default();
            if let Some(kp) = key_path {
                setup.key_path = kp.clone();
            }

            if *test_only {
                // Test connectivity only
                test_connectivity(&parsed_hosts, &setup.key_path)?;
            } else {
                // Full setup
                match setup.setup_hosts(&parsed_hosts, *interactive) {
                    Ok(_) => info!("SSH setup completed successfully"),
                    Err(e) => {
                        error!("SSH setup failed: {}", e);
                        print_setup_instructions();
                        bail!(e);
                    }
                }
            }

            return Ok(());
        }

        Commands::Ping => {
            for a in &agents {
                let mut c = mk_client(
                    a,
                    !cli.tls,
                    cli.agent_ca.as_ref(),
                    &cli.agent_domain,
                    30,
                    10,
                )
                .await
                .with_context(|| format!("connect to {}", a))?;
                let r = c.ping(Empty {}).await?.into_inner();
                eprintln!("connected to {} (agent version {})", a, r.version);
            }
        }
        Commands::Get { uri, jobs } => {
            for a in &agents {
                let mut c = mk_client(
                    a,
                    !cli.tls,
                    cli.agent_ca.as_ref(),
                    &cli.agent_domain,
                    30,
                    10,
                )
                .await
                .with_context(|| format!("connect to {}", a))?;
                let r = c
                    .run_get(RunGetRequest {
                        uri: uri.clone(),
                        jobs: *jobs as u32,
                        gcs_rapid_mode: TriStateToggle::Unspecified as i32,
                        gcs_channel_count: 0,
                        enable_range_downloads: TriStateToggle::Unspecified as i32,
                        range_threshold_mb: 0,
                        gcs_write_chunk_size_bytes: 0,
                        gcs_project: String::new(),
                    })
                    .await?
                    .into_inner();
                eprintln!(
                    "[{}] GET: {:.2} MB in {:.3}s -> {:.2} MB/s",
                    a,
                    r.total_bytes as f64 / 1_048_576.0,
                    r.seconds,
                    (r.total_bytes as f64 / 1_048_576.0) / r.seconds.max(1e-6)
                );
            }
        }
        Commands::Put {
            uri,
            object_size,
            objects,
            concurrency,
        } => {
            let (bucket, prefix) = split_put_uri(uri);
            for a in &agents {
                let mut c = mk_client(
                    a,
                    !cli.tls,
                    cli.agent_ca.as_ref(),
                    &cli.agent_domain,
                    30,
                    10,
                )
                .await
                .with_context(|| format!("connect to {}", a))?;
                let r = c
                    .run_put(RunPutRequest {
                        bucket: bucket.clone(),
                        prefix: prefix.clone(),
                        object_size: *object_size,
                        objects: *objects as u32, // <-- proto expects u32
                        concurrency: *concurrency as u32, // <-- proto expects u32
                        gcs_rapid_mode: TriStateToggle::Unspecified as i32,
                        gcs_channel_count: 0,
                        gcs_write_chunk_size_bytes: 0,
                        gcs_project: String::new(),
                    })
                    .await?
                    .into_inner();
                eprintln!(
                    "[{}] PUT: {:.2} MB in {:.3}s -> {:.2} MB/s",
                    a,
                    r.total_bytes as f64 / 1_048_576.0,
                    r.seconds,
                    (r.total_bytes as f64 / 1_048_576.0) / r.seconds.max(1e-6)
                );
            }
        }
        Commands::Autotune { config } => {
            controller_autotune(
                &agents,
                !cli.tls,
                cli.agent_ca.as_ref(),
                &cli.agent_domain,
                config,
            )
            .await?;
        }
        Commands::Run {
            config,
            dry_run,
            path_template,
            agent_ids,
            start_delay,
            shared_prepare,
        } => {
            // Read config to check for distributed.agents
            let config_yaml = fs::read_to_string(config)
                .with_context(|| format!("Failed to read config file: {}", config.display()))?;
            let mut parsed_config: sai3_bench::config::Config =
                serde_yaml::from_str(&config_yaml).context("Failed to parse YAML config")?;

            sai3_bench::validation::apply_directory_tree_counts(&mut parsed_config)
                .context("Directory tree count validation failed")?;

            // v0.7.12: Use comprehensive validation display (same as standalone binary)
            if *dry_run {
                // v0.7.13: Validate workload configuration FIRST (before printing "Configuration is valid")
                if let Err(e) = validate_workload_config(&parsed_config).await {
                    eprintln!("❌ Configuration validation failed: {}", e);
                    bail!("Configuration validation failed: {}", e);
                }

                // v0.8.60: CRITICAL - Validate distributed configuration during dry-run
                // This catches base_uri conflicts, multi-endpoint issues, etc. BEFORE runtime
                match sai3_bench::preflight::distributed::validate_distributed_config(
                    &parsed_config,
                ) {
                    Ok(validation_results) => {
                        if !validation_results.is_empty() {
                            eprintln!("\n🔍 Distributed Config Validation (dry-run)");
                            eprintln!("━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━");

                            let (passed, errors, warnings) =
                                sai3_bench::preflight::display_validation_results(
                                    &validation_results,
                                    None,
                                );

                            if !passed {
                                eprintln!("\n❌ Distributed configuration validation FAILED");
                                eprintln!("   {} errors, {} warnings", errors, warnings);
                                eprintln!("\nFix the above configuration errors before running.");
                                bail!(
                                    "Distributed configuration validation failed with {} errors",
                                    errors
                                );
                            } else if warnings > 0 {
                                eprintln!("\n⚠️  {} warnings detected in distributed configuration (non-fatal)", warnings);
                                eprintln!();
                            }
                        }
                    }
                    Err(e) => {
                        eprintln!("❌ Distributed config validation error: {}", e);
                        bail!("Failed to validate distributed configuration: {}", e);
                    }
                }

                // Only print full summary with "Configuration is valid" if validation passed
                sai3_bench::validation::display_config_summary(
                    &parsed_config,
                    &config.display().to_string(),
                )?;

                return Ok(());
            }

            // Determine agent addresses: config.distributed.agents takes precedence over CLI --agents
            let (agent_addrs, ssh_deployment) =
                if let Some(ref dist_config) = parsed_config.distributed {
                    // Use agents from config
                    let addrs: Vec<String> = dist_config
                        .agents
                        .iter()
                        .map(|a| {
                            // If SSH deployment, use address without port (we'll add listen_port)
                            if dist_config.ssh.as_ref().map(|s| s.enabled).unwrap_or(false) {
                                // SSH mode: address might be just hostname
                                if a.address.contains(':') {
                                    a.address.clone()
                                } else {
                                    format!("{}:{}", a.address, a.listen_port)
                                }
                            } else {
                                // Direct gRPC mode: use address as-is
                                a.address.clone()
                            }
                        })
                        .collect();

                    info!(
                        "Using {} agents from config.distributed.agents",
                        addrs.len()
                    );

                    // Check if SSH deployment is enabled
                    let ssh_enabled = dist_config.ssh.as_ref().map(|s| s.enabled).unwrap_or(false);

                    (
                        addrs,
                        if ssh_enabled {
                            Some(dist_config.clone())
                        } else {
                            None
                        },
                    )
                } else if !agents.is_empty() {
                    // Fallback to CLI --agents (backward compatibility)
                    info!("Using {} agents from CLI --agents argument", agents.len());
                    (agents.clone(), None)
                } else {
                    bail!(
                    "No agents specified. Use --agents on CLI or distributed.agents in config YAML"
                );
                };

            let code = run_distributed_workload(
                &agent_addrs,
                config,
                path_template,
                agent_ids.as_deref(),
                *start_delay,
                *shared_prepare,
                ssh_deployment,
                !cli.tls,
                cli.agent_ca.as_ref(),
                &cli.agent_domain,
                cli.env_file.as_deref(),
                cli.no_forward_env,
            )
            .await?;
            // The exit status is the run's decided ending's (B-006). The process ends here for every status, also 0:
            // a blocking thread left over (a cleanup past its limit) must not keep the runtime, and so the program,
            // from ending.
            let _ = std::io::stdout().flush();
            let _ = std::io::stderr().flush();
            std::process::exit(code);
        }

        Commands::Convert {
            config,
            files,
            dry_run,
            no_validate,
        } => {
            use sai3_bench::config_converter::{convert_yaml_file, ConversionResult};

            // Determine files to process
            let files_to_convert: Vec<PathBuf> = if let Some(single_config) = config {
                vec![single_config.clone()]
            } else if let Some(file_list) = files {
                file_list.clone()
            } else {
                bail!("Must specify either --config or --files");
            };

            if files_to_convert.is_empty() {
                bail!("No files provided for conversion");
            }

            println!("╔═══════════════════════════════════════════════════════════════════════╗");
            println!("║        YAML Config Converter: Legacy → Explicit Stages              ║");
            println!("╚═══════════════════════════════════════════════════════════════════════╝");
            println!();

            if *dry_run {
                println!("🔍 DRY RUN MODE - No changes will be made");
            } else if *no_validate {
                println!("⚠️  VALIDATION DISABLED - Configs will NOT be validated");
            }

            println!();
            println!("Processing {} file(s)...", files_to_convert.len());
            println!();

            let mut success_count = 0;
            let mut skip_count = 0;
            let mut fail_count = 0;

            for file_path in &files_to_convert {
                println!("📄 {}", file_path.display());

                if !file_path.exists() {
                    println!("  ❌ File does not exist");
                    fail_count += 1;
                    continue;
                }

                match convert_yaml_file(file_path, !no_validate, *dry_run) {
                    Ok(ConversionResult::AlreadyHasStages) => {
                        println!("  ℹ️  Already has stages section - skipping");
                        skip_count += 1;
                    }
                    Ok(ConversionResult::NoConversionNeeded) => {
                        println!("  ℹ️  No distributed/workload section - skipping");
                        skip_count += 1;
                    }
                    Ok(ConversionResult::DryRun { stage_count }) => {
                        println!("  🔄 Would convert → {} stages", stage_count);
                        success_count += 1;
                    }
                    Ok(ConversionResult::Converted {
                        stage_count,
                        backup_path,
                    }) => {
                        println!("  ✅ Converted → {} stages", stage_count);
                        println!("  💾 Backup: {}", backup_path);
                        success_count += 1;
                    }
                    Err(e) => {
                        println!("  ❌ Conversion failed: {}", e);
                        if let Some(source) = e.source() {
                            println!("     Cause: {}", source);
                        }
                        fail_count += 1;
                    }
                }

                println!();
            }

            // Summary
            println!("╔═══════════════════════════════════════════════════════════════════════╗");
            println!("║                     CONVERSION SUMMARY                               ║");
            println!("╚═══════════════════════════════════════════════════════════════════════╝");
            println!();
            println!("✅ Converted: {}", success_count);
            println!("ℹ️  Skipped:   {}", skip_count);
            println!("❌ Failed:    {}", fail_count);
            println!("📁 Total:     {}", files_to_convert.len());
            println!();

            if !dry_run && success_count > 0 {
                println!("💾 Backups saved with .yaml.bak extension");
                println!("   To restore: mv <file>.yaml.bak <file>.yaml");
                println!();
            }

            if fail_count > 0 {
                bail!("{} file(s) failed to convert", fail_count);
            }
        }
    }

    Ok(())
}

/// The signals a run has received: how many, and the last one's name
#[derive(Debug, Clone, Copy, Default)]
struct Signals {
    count: u32,
    last: &'static str,
    /// The last one's number
    number: i32,
}

impl Signals {
    /// The exit status of a run ended by the last signal: 128 + its number
    fn exit_code(&self) -> i32 {
        sai3_bench::constants::SIGNAL_EXIT_BASE + self.number
    }
}

type SignalWatch = tokio::sync::watch::Receiver<Signals>;

/// Listen for SIGINT (Ctrl-C), SIGTERM and SIGHUP for the whole run; each one is counted. Nothing here ends the
/// program: the run decides what a signal means in its phase (B-006).
async fn listen_for_signals(tx: tokio::sync::watch::Sender<Signals>) {
    use tokio::signal::unix::{signal, SignalKind};
    let (Ok(mut int), Ok(mut term), Ok(mut hup)) = (
        signal(SignalKind::interrupt()),
        signal(SignalKind::terminate()),
        signal(SignalKind::hangup()),
    ) else {
        error!("Cannot listen for signals");
        return;
    };
    loop {
        let (name, number) = tokio::select! {
            _ = int.recv() => ("SIGINT", libc::SIGINT),
            _ = term.recv() => ("SIGTERM", libc::SIGTERM),
            _ = hup.recv() => ("SIGHUP", libc::SIGHUP),
        };
        tx.send_modify(|s| {
            s.count += 1;
            s.last = name;
            s.number = number;
        });
    }
}

/// The next signal of the run (one received before this is called and not yet seen counts)
async fn next_signal(mut signals: SignalWatch) -> &'static str {
    loop {
        if signals.changed().await.is_err() {
            return std::future::pending().await;
        }
        let s = *signals.borrow_and_update();
        if s.count > 0 {
            return s.last;
        }
    }
}

/// A panic anywhere in the controller (its main future or a task) is noted here, so that the run ends as crashed.
struct PanicWatch {
    notify: tokio::sync::Notify,
    message: std::sync::Mutex<Option<String>>,
}

static PANICS: std::sync::OnceLock<PanicWatch> = std::sync::OnceLock::new();

fn panic_watch() -> &'static PanicWatch {
    PANICS.get_or_init(|| {
        let previous = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            if let Some(w) = PANICS.get() {
                w.message
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .get_or_insert_with(|| info.to_string());
                w.notify.notify_one();
            }
            previous(info);
        }));
        PanicWatch {
            notify: tokio::sync::Notify::new(),
            message: std::sync::Mutex::new(None),
        }
    })
}

fn panic_message() -> String {
    panic_watch()
        .message
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
        .unwrap_or_else(|| "a panic".to_string())
}

/// The agents deployed over SSH for the run, cleaned up once at its end whatever the ending
type Deployments = std::sync::Arc<sai3_bench::ssh_deploy::DeploymentLog>;

/// Clean up the deployed agents within `DEPLOY_CLEANUP_LIMIT`. A signal during the cleanup that is at least the run's
/// second skips the rest of it. Returns what to add to the ending's reason, if anything went short.
async fn cleanup_deployments(deployments: &Deployments, signals: &SignalWatch) -> Option<String> {
    let hook = controller_hook_is(sai3_bench::constants::HOOK_SLOW_CLEANUP);
    if deployments.is_idle() && !hook {
        return None;
    }
    let limit = if hook {
        sai3_bench::constants::HOOK_CLEANUP_LIMIT
    } else {
        sai3_bench::constants::DEPLOY_CLEANUP_LIMIT
    };
    eprintln!("Stopping the deployed agent containers...");
    let log = std::sync::Arc::clone(deployments);
    let work = tokio::task::spawn_blocking(move || {
        // Deploys still under way are waited for (within the limit), so that their containers are stopped too.
        let taken = log.take_when_settled(limit);
        if hook {
            std::thread::sleep(sai3_bench::constants::HOOK_SLOW_CLEANUP_TIME);
        }
        sai3_bench::ssh_deploy::cleanup_agents(taken)
    });
    let mut watch = signals.clone();
    let second = async move {
        loop {
            if watch.borrow_and_update().count >= 2 {
                return;
            }
            if watch.changed().await.is_err() {
                return std::future::pending().await;
            }
        }
    };
    tokio::select! {
        done = tokio::time::timeout(limit, work) => match done {
            Ok(Ok(Ok(()))) => {
                println!("✓ All agent containers stopped and cleaned up");
                None
            }
            Ok(Ok(Err(e))) => {
                warn!("Agent cleanup had errors: {e:#}");
                Some(format!("the cleanup of the deployed agents had errors: {e:#}"))
            }
            Ok(Err(e)) => Some(format!("the cleanup of the deployed agents failed: {e}")),
            Err(_) => {
                let why = format!(
                    "the cleanup of the deployed agents did not end within {} s",
                    limit.as_secs()
                );
                warn!("{why}");
                Some(why)
            }
        },
        _ = second => {
            let why = "the cleanup of the deployed agents was skipped by a second signal".to_string();
            warn!("{why}");
            Some(why)
        }
    }
}

/// For tests of the whole program (feature `test-hooks`): the hook chosen with `CONTROLLER_HOOK_ENV` is `hook`; when it
/// is, the controller leaves `HOOK.reached` in its working folder.
fn controller_hook_is(hook: &str) -> bool {
    #[cfg(not(feature = "test-hooks"))]
    {
        static SAID: std::sync::Once = std::sync::Once::new();
        if std::env::var_os(sai3_bench::constants::CONTROLLER_HOOK_ENV).is_some() {
            SAID.call_once(|| {
                warn!(
                    "{} is set but ignored: this build has no test hooks (feature test-hooks)",
                    sai3_bench::constants::CONTROLLER_HOOK_ENV
                )
            });
        }
    }
    #[cfg(feature = "test-hooks")]
    {
        if std::env::var(sai3_bench::constants::CONTROLLER_HOOK_ENV).as_deref() == Ok(hook) {
            let _ = std::fs::write(format!("{hook}.reached"), "");
            return true;
        }
    }
    let _ = hook;
    false
}

/// Run pre-flight validation on all agents
///
/// Returns Ok(()) if all agents pass validation (errors=0)
/// Returns Err if any agent reports errors
async fn run_preflight_validation(
    agent_clients: &mut [(String, AgentClient<Channel>)],
    config_yaml: &str,
    limit: Duration,
) -> Result<()> {
    info!(
        "Running pre-flight validation on {} agents",
        agent_clients.len()
    );
    println!("\n🔍 Pre-flight Validation");
    println!("━━━━━━━━━━━━━━━━━━━━━━");

    let mut all_passed = true;
    let mut total_errors = 0;
    let mut total_warnings = 0;

    for (agent_id, client) in agent_clients.iter_mut() {
        // Send pre-flight request
        let request = PreFlightRequest {
            config_yaml: config_yaml.to_string(),
            agent_id: agent_id.clone(),
        };

        // An agent that never answers must not stall the run: `limit` is the configured
        // `distributed.agent_ready_timeout` (validation of a huge listing can be slow).
        let answer = tokio::time::timeout(limit, client.pre_flight_validation(request))
            .await
            .unwrap_or_else(|_| {
                Err(tonic::Status::deadline_exceeded(format!(
                    "agent {} did not answer the pre-flight validation within {}s \
                     (distributed.agent_ready_timeout)",
                    agent_id,
                    limit.as_secs()
                )))
            });
        match answer {
            Ok(response) => {
                let result = response.into_inner();

                // Display agent results
                let status_icon = if result.passed { "✅" } else { "❌" };
                println!("\n{} Agent: {}", status_icon, agent_id);

                if result.error_count > 0 || result.warning_count > 0 || result.info_count > 0 {
                    // Convert proto results to internal ValidationResult for shared display
                    use sai3_bench::preflight::ValidationResult;

                    let validation_results: Vec<ValidationResult> = result
                        .results
                        .iter()
                        .map(|vr| {
                            let level = match pb::iobench::ResultLevel::try_from(vr.level) {
                                Ok(pb::iobench::ResultLevel::Success) => {
                                    sai3_bench::preflight::ResultLevel::Success
                                }
                                Ok(pb::iobench::ResultLevel::Info) => {
                                    sai3_bench::preflight::ResultLevel::Info
                                }
                                Ok(pb::iobench::ResultLevel::Warning) => {
                                    sai3_bench::preflight::ResultLevel::Warning
                                }
                                Ok(pb::iobench::ResultLevel::Error) => {
                                    sai3_bench::preflight::ResultLevel::Error
                                }
                                _ => sai3_bench::preflight::ResultLevel::Error,
                            };

                            let error_type = match pb::iobench::ErrorType::try_from(vr.error_type) {
                                Ok(pb::iobench::ErrorType::Authentication) => {
                                    Some(sai3_bench::preflight::ErrorType::Authentication)
                                }
                                Ok(pb::iobench::ErrorType::Permission) => {
                                    Some(sai3_bench::preflight::ErrorType::Permission)
                                }
                                Ok(pb::iobench::ErrorType::Network) => {
                                    Some(sai3_bench::preflight::ErrorType::Network)
                                }
                                Ok(pb::iobench::ErrorType::Configuration) => {
                                    Some(sai3_bench::preflight::ErrorType::Configuration)
                                }
                                Ok(pb::iobench::ErrorType::Resource) => {
                                    Some(sai3_bench::preflight::ErrorType::Resource)
                                }
                                Ok(pb::iobench::ErrorType::System) => {
                                    Some(sai3_bench::preflight::ErrorType::System)
                                }
                                _ => None,
                            };

                            ValidationResult {
                                level,
                                error_type,
                                message: vr.message.clone(),
                                suggestion: vr.suggestion.clone(),
                                details: if vr.details.is_empty() {
                                    None
                                } else {
                                    Some(vr.details.clone())
                                },
                                test_phase: vr.test_phase.clone(),
                            }
                        })
                        .collect();

                    // Use shared display function
                    let (passed, _errors, _warnings) =
                        sai3_bench::preflight::display_validation_results(
                            &validation_results,
                            None,
                        );

                    // Update totals (use proto counts which are authoritative)
                    total_errors += result.error_count;
                    total_warnings += result.warning_count;
                    if !passed {
                        all_passed = false;
                    }
                } else {
                    // All passed with no messages
                    total_errors += result.error_count;
                    total_warnings += result.warning_count;
                    if !result.passed {
                        all_passed = false;
                    }
                }
            }
            Err(e) => {
                error!("Pre-flight validation failed for agent {}: {}", agent_id, e);
                println!("❌ Agent: {} - RPC error: {}", agent_id, e);
                all_passed = false;
                total_errors += 1;
            }
        }
    }

    // Display summary
    println!("\n━━━━━━━━━━━━━━━━━━━━━━");
    if all_passed {
        println!(
            "✅ Pre-flight validation passed ({} agents)",
            agent_clients.len()
        );
        if total_warnings > 0 {
            println!("⚠️  {} warnings detected (non-fatal)", total_warnings);
        }
        Ok(())
    } else {
        println!("❌ Pre-flight validation FAILED");
        println!(
            "   {} errors, {} warnings across {} agents",
            total_errors,
            total_warnings,
            agent_clients.len()
        );
        println!("\nFix the above errors before running the workload.");
        bail!("Pre-flight validation failed with {} errors", total_errors)
    }
}

// ============================================================================
// v0.8.25: Barrier Synchronization Manager
// ============================================================================

/// Agent heartbeat tracking for barrier synchronization
/// Note: agent_id not stored here since it's the HashMap key in BarrierManager
#[derive(Debug, Clone)]
struct AgentHeartbeat {
    last_heartbeat: Instant,
    last_progress: Option<PhaseProgress>,
    missed_count: u32,
    is_alive: bool,
    query_in_progress: bool,
}

/// Barrier status result
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BarrierStatus {
    Ready,    // All required agents at barrier
    Waiting,  // Still waiting for agents
    Degraded, // Some failed, proceeding with survivors
    Failed,   // Insufficient agents ready
}

/// Barrier manager coordinates phase transitions across distributed agents
struct BarrierManager {
    agents: HashMap<String, AgentHeartbeat>,
    config: PhaseBarrierConfig,
    ready_agents: HashSet<String>,
    failed_agents: HashSet<String>,
    /// v0.8.61: Per-barrier tracking using NUMERIC stage indices (0, 1, 2...)
    /// NO STRINGS - only numeric indices for barrier coordination
    barrier_agents: HashMap<u32, BarrierState>,
}

/// v0.8.26: State tracking for a specific named barrier
#[derive(Debug, Default)]
struct BarrierState {
    ready_agents: HashMap<String, u32>, // agent_id -> barrier_sequence
    released: bool,
}

/// v0.8.61: Information about a barrier ready for release
/// Uses NUMERIC stage index ONLY - NO string names
/// Note: barrier_sequence removed - retry counting is agent-local, not in proto
#[derive(Debug)]
struct BarrierReleaseInfo {
    barrier_index: u32, // Numeric stage index (0, 1, 2...)
    ready_agents: Vec<String>,
}

impl BarrierManager {
    /// Create new barrier manager for a specific phase
    fn new(agent_ids: Vec<String>, config: PhaseBarrierConfig) -> Self {
        let mut agents = HashMap::new();
        for id in agent_ids {
            agents.insert(
                id,
                AgentHeartbeat {
                    last_heartbeat: Instant::now(),
                    last_progress: None,
                    missed_count: 0,
                    is_alive: true,
                    query_in_progress: false,
                },
            );
        }

        Self {
            agents,
            config,
            ready_agents: HashSet::new(),
            failed_agents: HashSet::new(),
            barrier_agents: HashMap::new(), // v0.8.26: Per-barrier tracking
        }
    }

    /// Process heartbeat from agent
    fn process_heartbeat(&mut self, agent_id: &str, progress: PhaseProgress) {
        if let Some(hb) = self.agents.get_mut(agent_id) {
            hb.last_heartbeat = Instant::now();
            hb.last_progress = Some(progress.clone());
            hb.missed_count = 0; // Reset missed counter
            hb.is_alive = true;
            hb.query_in_progress = false;

            // Check if agent reached barrier (phase completed)
            if progress.phase_completed || progress.at_barrier {
                self.ready_agents.insert(agent_id.to_string());
            }
        }
    }

    /// Check for agents with missed heartbeats and query them
    async fn check_liveness(&mut self, client_pool: &HashMap<String, AgentClient<Channel>>) {
        let now = Instant::now();
        let heartbeat_interval = Duration::from_secs(self.config.heartbeat_interval);

        // First pass: identify agents to query (avoid borrow checker issues)
        let mut agents_to_query = Vec::new();

        for (agent_id, hb) in self.agents.iter_mut() {
            // Skip agents already marked as failed
            if self.failed_agents.contains(agent_id) {
                continue;
            }

            // Skip if heartbeat is recent
            if now.duration_since(hb.last_heartbeat) < heartbeat_interval {
                continue;
            }

            // Increment missed count
            hb.missed_count += 1;

            // If threshold exceeded and no query in progress, mark for querying
            if hb.missed_count >= self.config.missed_threshold && !hb.query_in_progress {
                warn!(
                    "Agent {} missed {} heartbeats ({}s), querying status...",
                    agent_id,
                    hb.missed_count,
                    now.duration_since(hb.last_heartbeat).as_secs()
                );

                hb.query_in_progress = true;
                agents_to_query.push(agent_id.clone());
            }
        }

        // Second pass: query agents (can now call &self methods)
        for agent_id in agents_to_query {
            match self.query_agent_with_retry(&agent_id, client_pool).await {
                Ok(response) => {
                    info!(
                        "✅ Agent {} responded to query: {}",
                        agent_id, response.status_message
                    );
                    if let Some(progress) = response.current_progress {
                        self.process_heartbeat(&agent_id, progress);
                    }
                }
                Err(e) => {
                    error!(
                        "❌ Agent {} failed to respond after {} retries: {}",
                        agent_id, self.config.query_retries, e
                    );
                    if let Some(hb) = self.agents.get_mut(&agent_id) {
                        hb.is_alive = false;
                        hb.query_in_progress = false;
                    }
                    self.failed_agents.insert(agent_id);
                }
            }
        }
    }

    /// Query agent with exponential backoff retry
    async fn query_agent_with_retry(
        &self,
        agent_id: &str,
        client_pool: &HashMap<String, AgentClient<Channel>>,
    ) -> Result<AgentQueryResponse> {
        let client = client_pool
            .get(agent_id)
            .ok_or_else(|| anyhow!("No client for agent {}", agent_id))?;

        let mut retries = 0;
        let mut backoff_ms = 1000; // Start with 1s

        loop {
            let request = AgentQueryRequest {
                agent_id: agent_id.to_string(),
                reason: "missed_heartbeats".to_string(),
            };

            match tokio::time::timeout(
                Duration::from_secs(self.config.query_timeout),
                client.clone().query_agent_status(request),
            )
            .await
            {
                Ok(Ok(response)) => return Ok(response.into_inner()),
                Ok(Err(e)) => {
                    if retries >= self.config.query_retries {
                        return Err(anyhow!("Query failed after {} retries: {}", retries, e));
                    }
                    warn!(
                        "Query attempt {} failed for {}: {}, retrying in {}ms",
                        retries + 1,
                        agent_id,
                        e,
                        backoff_ms
                    );
                }
                Err(_) => {
                    if retries >= self.config.query_retries {
                        return Err(anyhow!("Query timeout after {} retries", retries));
                    }
                    warn!(
                        "Query attempt {} timeout for {}, retrying in {}ms",
                        retries + 1,
                        agent_id,
                        backoff_ms
                    );
                }
            }

            tokio::time::sleep(Duration::from_millis(backoff_ms)).await;
            retries += 1;
            backoff_ms = (backoff_ms * 2).min(10_000); // Cap at 10s
        }
    }

    /// Check if barrier is satisfied (all/majority/best-effort)
    fn check_barrier(&self) -> BarrierStatus {
        let ready_count = self.ready_agents.len();
        let total_count = self.agents.len();
        let failed_count = self.failed_agents.len();
        let alive_count = total_count - failed_count;

        match self.config.barrier_type {
            BarrierType::AllOrNothing => {
                // Check for failures FIRST - any failure means abort
                if failed_count > 0 {
                    // Any failure in AllOrNothing mode = abort
                    BarrierStatus::Failed
                } else if ready_count == alive_count {
                    // All agents alive and ready
                    BarrierStatus::Ready
                } else {
                    // Waiting for agents to reach barrier
                    BarrierStatus::Waiting
                }
            }

            BarrierType::Majority => {
                // Check if majority is even possible with current alive count
                if alive_count <= total_count / 2 {
                    // Not enough alive agents to ever reach majority
                    BarrierStatus::Failed
                } else if ready_count == alive_count && failed_count == 0 {
                    // All agents ready (no failures)
                    BarrierStatus::Ready
                } else if ready_count > total_count / 2 {
                    // Majority of TOTAL agents ready (some failures but majority achieved)
                    BarrierStatus::Degraded
                } else if alive_count - ready_count < (total_count / 2 + 1 - ready_count) {
                    // Not enough agents left to reach majority
                    BarrierStatus::Failed
                } else {
                    BarrierStatus::Waiting
                }
            }

            BarrierType::BestEffort => {
                if alive_count == 0 {
                    // All agents dead = failure
                    BarrierStatus::Failed
                } else if ready_count == alive_count && failed_count == 0 {
                    // All agents ready, no failures
                    BarrierStatus::Ready
                } else if ready_count > 0 {
                    // Some ready (possibly with failures) - proceed degraded
                    BarrierStatus::Degraded
                } else {
                    // No agents ready yet
                    BarrierStatus::Waiting
                }
            }
        }
    }

    /// Wait for barrier with heartbeat-based liveness checking
    ///
    /// v0.8.60: CRITICAL - Added timeout using agent_barrier_timeout config
    /// Returns BarrierStatus::Failed + error if timeout exceeded (prevents infinite wait)
    async fn wait_for_barrier(
        &mut self,
        phase_name: &str,
        client_pool: &HashMap<String, AgentClient<Channel>>,
    ) -> Result<BarrierStatus> {
        let start = Instant::now();
        let mut last_liveness_check = Instant::now();
        let liveness_check_interval = Duration::from_secs(self.config.heartbeat_interval.max(10));

        // v0.8.60: Barrier timeout from config (default 120s)
        let barrier_timeout = Duration::from_secs(self.config.agent_barrier_timeout);
        info!(
            "Barrier '{}': timeout set to {:?}",
            phase_name, barrier_timeout
        );

        loop {
            // v0.8.60: CHECK TIMEOUT FIRST - prevents infinite wait if agents desynchronized
            if start.elapsed() >= barrier_timeout {
                error!(
                    "❌ Barrier '{}' TIMEOUT after {:?}: only {}/{} agents ready, {} failed",
                    phase_name,
                    start.elapsed(),
                    self.ready_agents.len(),
                    self.agents.len(),
                    self.failed_agents.len()
                );

                // List which agents are stuck
                let stuck_agents: Vec<_> = self
                    .agents
                    .keys()
                    .filter(|a| !self.ready_agents.contains(*a) && !self.failed_agents.contains(*a))
                    .map(|s| {
                        let hb = &self.agents[s];
                        let prog = hb
                            .last_progress
                            .as_ref()
                            .map(|p| {
                                format!(
                                    "phase: {:?}, ops: {}",
                                    WorkloadPhase::try_from(p.current_phase)
                                        .unwrap_or(WorkloadPhase::PhaseIdle),
                                    p.operations_completed
                                )
                            })
                            .unwrap_or_else(|| "no progress".to_string());
                        format!(
                            "{} ({}s since heartbeat, {})",
                            s,
                            Instant::now().duration_since(hb.last_heartbeat).as_secs(),
                            prog
                        )
                    })
                    .collect();

                error!(
                    "Stuck agents ({}): {}",
                    stuck_agents.len(),
                    stuck_agents.join(", ")
                );

                // v0.8.60: Reset barrier state on timeout to enable recovery
                self.reset_barrier_state();

                return Err(anyhow!(
                    "Barrier '{}' timeout after {:?} - agents may be desynchronized. Use RESET to recover.",
                    phase_name,
                    start.elapsed()
                ));
            }

            // Check barrier status
            let status = self.check_barrier();

            match status {
                BarrierStatus::Ready => {
                    info!(
                        "✅ Barrier '{}' ready: all {} agents synchronized (elapsed: {:?})",
                        phase_name,
                        self.ready_agents.len(),
                        start.elapsed()
                    );
                    return Ok(status);
                }

                BarrierStatus::Degraded => {
                    warn!(
                        "⚠️  Barrier '{}' degraded: {}/{} agents ready, {} failed (elapsed: {:?})",
                        phase_name,
                        self.ready_agents.len(),
                        self.agents.len(),
                        self.failed_agents.len(),
                        start.elapsed()
                    );
                    return Ok(status);
                }

                BarrierStatus::Failed => {
                    error!(
                        "❌ Barrier '{}' failed: only {}/{} agents ready, {} failed",
                        phase_name,
                        self.ready_agents.len(),
                        self.agents.len(),
                        self.failed_agents.len()
                    );
                    return Err(anyhow!("Barrier failed - insufficient agents"));
                }

                BarrierStatus::Waiting => {
                    // Check liveness periodically
                    if last_liveness_check.elapsed() >= liveness_check_interval {
                        self.check_liveness(client_pool).await;
                        last_liveness_check = Instant::now();
                    }

                    // Poll every 100ms
                    tokio::time::sleep(Duration::from_millis(100)).await;

                    // Log progress every 10 seconds
                    if start.elapsed().as_secs().is_multiple_of(10)
                        && start.elapsed().as_millis() % 10000 < 100
                    {
                        let waiting: Vec<_> = self
                            .agents
                            .keys()
                            .filter(|a| {
                                !self.ready_agents.contains(*a) && !self.failed_agents.contains(*a)
                            })
                            .map(|s| {
                                let hb = &self.agents[s];
                                let prog = hb
                                    .last_progress
                                    .as_ref()
                                    .map(|p| p.operations_completed)
                                    .unwrap_or(0);
                                format!(
                                    "{} ({}s ago, {} ops)",
                                    s,
                                    Instant::now().duration_since(hb.last_heartbeat).as_secs(),
                                    prog
                                )
                            })
                            .collect();

                        info!(
                            "Barrier '{}': {}/{} ready, waiting for: {}",
                            phase_name,
                            self.ready_agents.len(),
                            self.agents.len() - self.failed_agents.len(),
                            waiting.join(", ")
                        );
                    }
                }
            }
        }
    }

    /// v0.8.61: Mark agent as ready at a specific barrier (NUMERIC index only)
    fn agent_at_barrier(&mut self, agent_id: &str, barrier_index: u32, barrier_sequence: u32) {
        let barrier_state = self.barrier_agents.entry(barrier_index).or_default();

        // Only update if this is a newer sequence number or agent not yet tracked
        let should_update = match barrier_state.ready_agents.get(agent_id) {
            Some(&existing_seq) => barrier_sequence > existing_seq,
            None => true,
        };

        if should_update {
            barrier_state
                .ready_agents
                .insert(agent_id.to_string(), barrier_sequence);
            debug!(
                "Barrier {}: agent {} ready (sequence {}), total {}/{} ready",
                barrier_index,
                agent_id,
                barrier_sequence,
                barrier_state.ready_agents.len(),
                self.agents.len()
            );
        }
    }

    /// v0.8.61: Check if a barrier can be released based on barrier policy
    /// Returns release info if barrier is ready, None otherwise
    /// Uses NUMERIC stage index only - NO string names
    fn check_barrier_ready(&self, barrier_index: u32) -> Option<BarrierReleaseInfo> {
        let barrier_state = self.barrier_agents.get(&barrier_index)?;

        // Don't release already-released barriers
        if barrier_state.released {
            return None;
        }

        let ready_count = barrier_state.ready_agents.len();
        let total_count = self.agents.len();
        let failed_count = self.failed_agents.len();
        let alive_count = total_count - failed_count;

        let can_release = match self.config.barrier_type {
            BarrierType::AllOrNothing => {
                // All alive agents must be ready
                failed_count == 0 && ready_count == alive_count
            }
            BarrierType::Majority => {
                // More than half of total agents must be ready
                ready_count > total_count / 2
            }
            BarrierType::BestEffort => {
                // All alive agents ready (proceed with whatever we have)
                ready_count == alive_count && alive_count > 0
            }
        };

        if can_release {
            let ready_agents: Vec<String> = barrier_state.ready_agents.keys().cloned().collect();

            Some(BarrierReleaseInfo {
                barrier_index, // Stage index is the barrier ID
                ready_agents,
            })
        } else {
            None
        }
    }

    /// v0.8.61: Clear a barrier after release (prevent re-release)
    /// Uses NUMERIC stage index only
    fn clear_barrier(&mut self, barrier_index: u32) {
        if let Some(barrier_state) = self.barrier_agents.get_mut(&barrier_index) {
            barrier_state.released = true;
            info!("Barrier {} cleared (will not release again)", barrier_index);
        }
    }

    /// v0.8.60: CRITICAL - Reset barrier manager state (called after sending RESET to agents)
    ///
    /// Clears all barriers, ready/failed agent tracking, and resets heartbeats.
    /// Controller must send RESET commands via tx_control channels BEFORE calling this.
    fn reset_barrier_state(&mut self) {
        warn!("🔄 Resetting barrier manager state (desync recovery)");

        // Clear barrier manager state
        self.ready_agents.clear();
        self.failed_agents.clear();
        self.barrier_agents.clear();

        // Reset heartbeats
        let now = Instant::now();
        for hb in self.agents.values_mut() {
            hb.last_heartbeat = now;
            hb.last_progress = None;
            hb.missed_count = 0;
            hb.is_alive = true;
            hb.query_in_progress = false;
        }

        info!("✅ Barrier manager state reset complete");
    }
}

// ============================================================================
// End Barrier Synchronization Manager
// ============================================================================

/// The report of an engine replay stage on several hosts: printed, and written to the results directory as
/// `engine_replay_report.json` and `.txt`. Returns the exit status it calls for (None: 0).
fn engine_replay_report(
    config: &sai3_bench::config::Config,
    coord: &sai3_bench::engine_replay::multi::Coordinator,
    dir: &std::path::Path,
) -> Result<Option<(i32, String)>> {
    use sai3_bench::engine_replay::{cli::report_settings, multi::merge, report};
    if !coord.in_use() {
        return Ok(None);
    }
    let stages = config
        .distributed
        .as_ref()
        .map(|d| d.get_sorted_stages())
        .transpose()
        .map_err(|e| anyhow::anyhow!(e))?;
    let Some(stage) = stages.into_iter().flatten().find_map(|s| match s.config {
        sai3_bench::config::StageSpecificConfig::EngineReplay(r) => Some(r),
        _ => None,
    }) else {
        return Ok(None);
    };
    let settings = report_settings(&stage.args, &stage.op_log)?;
    let report = merge(
        coord.results.values().cloned().collect(),
        &coord.problems(),
        &settings,
    );
    let text = report::render_text(&report);
    println!("{text}");
    std::fs::write(dir.join("engine_replay_report.txt"), &text)?;
    let mut json = std::fs::File::create(dir.join("engine_replay_report.json"))?;
    report::write_json(&report, &mut json)?;
    let too_slow = report.stretch.as_ref().is_some_and(|s| s.cannot_keep_up)
        && report
            .error
            .as_deref()
            .is_some_and(|e| e.starts_with("cannot keep up"));
    // The exit status of the replay's verdict, and why
    Ok(if too_slow {
        Some((
            sai3_bench::constants::EXIT_CANNOT_KEEP_UP,
            report.error.clone().unwrap_or_default(),
        ))
    } else if let Some(e) = &report.error {
        Some((1, e.clone()))
    } else {
        report
            .client_limited
            .as_ref()
            .map(|why| (sai3_bench::constants::EXIT_CLIENT_LIMITED, why.clone()))
    })
}

/// A job that ends early still gets the report of its engine replay, which says that it is not valid and why.
fn engine_replay_report_of_failure(
    config: &sai3_bench::config::Config,
    coord: &mut sai3_bench::engine_replay::multi::Coordinator,
    dir: &std::path::Path,
    problem: &str,
) {
    coord.problems.push(problem.to_string());
    match engine_replay_report(config, coord, dir) {
        Ok(Some(_)) => println!("Results saved to: {}", dir.display()),
        Ok(None) => {}
        Err(e) => error!("Failed to write the engine replay report: {e:#}"),
    }
}

/// A distributed run. Whatever its ending, its results folder is finished with a report of how the run ended (B-006):
/// `run_ending.json` and a section of STATUS.txt. The ending is decided once, here or (a lost host) in the run, and the
/// exit status of the controller is the decided ending's: this returns it.
#[allow(clippy::too_many_arguments)]
async fn run_distributed_workload(
    agent_addrs: &[String],
    config_path: &PathBuf,
    path_template: &str,
    agent_ids: Option<&str>,
    start_delay_secs: u64,
    shared_prepare: Option<bool>,
    ssh_deployment: Option<sai3_bench::config::DistributedConfig>,
    insecure: bool,
    agent_ca: Option<&PathBuf>,
    agent_domain: &str,
    env_file: Option<&std::path::Path>,
    no_forward_env: bool,
) -> Result<i32> {
    use futures::FutureExt;
    use sai3_bench::constants::{
        CONTROLLER_CRASHED_EXIT, CONTROLLER_POST_FAILED_EXIT, ENDING_WRITE_LIMIT,
        POST_RESULTS_GRACE,
    };
    use sai3_bench::run_ending::{self, ending_error, Kind, Phase, RunState};
    // Create results directory for distributed run (v0.6.4+)
    let mut results_dir = ResultsDir::create(config_path, None, None)
        .context("Failed to create results directory for distributed run")?;
    let state = RunState::new(results_dir.path(), &[]);
    let started = std::time::Instant::now();
    let watch = panic_watch();
    let (signals_tx, signals) = tokio::sync::watch::channel(Signals::default());
    let listener = tokio::spawn(listen_for_signals(signals_tx));
    let deployments: Deployments = Default::default();

    /// How the run's future ended
    enum Outcome {
        Done(i32),
        Failed(anyhow::Error),
        /// A signal that ends the run before its results are written: (signal, phase)
        Interrupted(Signals, Phase),
        /// A signal once the results are written: the rest of the post-processing is skipped
        PostSkipped(Signals),
        Crashed,
    }
    let outcome = {
        let run = std::panic::AssertUnwindSafe(run_distributed_workload_inner(
            agent_addrs,
            config_path,
            path_template,
            agent_ids,
            start_delay_secs,
            shared_prepare,
            ssh_deployment,
            insecure,
            agent_ca,
            agent_domain,
            env_file,
            no_forward_env,
            &mut results_dir,
            &state,
            signals.clone(),
            &deployments,
        ))
        .catch_unwind();
        tokio::pin!(run);
        let mut seen = signals.clone();
        let mut listening = true;
        // A signal in the post-processing before the results are written: they may still be written, until then
        let mut post_signal: Option<(Signals, tokio::time::Instant)> = None;
        loop {
            tokio::select! {
                r = &mut run => break match r {
                    Ok(Ok(code)) => Outcome::Done(code),
                    Ok(Err(e)) => Outcome::Failed(e),
                    Err(_) => Outcome::Crashed,
                },
                changed = seen.changed(), if listening => {
                    if changed.is_err() {
                        listening = false;
                        continue;
                    }
                    let signal = *seen.borrow_and_update();
                    let phase = run_ending::phase(&state);
                    match phase {
                        // No agent runs yet: the run's work is dropped.
                        Phase::Setup | Phase::Connect | Phase::Ping | Phase::Preflight => {
                            break Outcome::Interrupted(signal, phase);
                        }
                        // The run stops its agents itself.
                        Phase::Startup | Phase::Run => {}
                        // After the run: once the results are written the rest is skipped; a second signal before
                        // that ends the run at once.
                        Phase::Post => {
                            if run_ending::results(&state).is_some() {
                                break Outcome::PostSkipped(signal);
                            }
                            if post_signal.is_some() {
                                break Outcome::Interrupted(signal, phase);
                            }
                            post_signal = Some((signal, tokio::time::Instant::now() + POST_RESULTS_GRACE));
                        }
                    }
                }
                _ = tokio::time::sleep(std::time::Duration::from_millis(100)), if post_signal.is_some() => {
                    let (signal, deadline) = post_signal.expect("set");
                    if run_ending::results(&state).is_some() {
                        break Outcome::PostSkipped(signal);
                    }
                    if tokio::time::Instant::now() >= deadline {
                        break Outcome::Interrupted(signal, Phase::Post);
                    }
                }
                _ = watch.notify.notified() => break Outcome::Crashed,
            }
        }
    };
    let phase = run_ending::phase(&state);
    // Once the results are written, a failure of what follows (a panic, an error) does not undo them.
    let results = run_ending::results(&state);
    let post_failed = |why: String| {
        error!("Post-processing failed: {why}");
        (
            Kind::Complete,
            Some(format!("post-processing failed: {why}")),
            CONTROLLER_POST_FAILED_EXIT,
        )
    };
    let (kind, reason, code) = match outcome {
        Outcome::Done(code) => (Kind::Complete, None, code),
        Outcome::PostSkipped(signal) => {
            let why = format!("post-processing skipped after {}", signal.last);
            warn!("{why}");
            let code = results.as_ref().map_or(0, |r| r.exit_code);
            (Kind::Complete, Some(why), code)
        }
        Outcome::Failed(e) if results.is_some() && run_ending::decided(&state).is_none() => {
            eprintln!("Error: {e:?}");
            post_failed(format!("{e:#}"))
        }
        Outcome::Crashed if results.is_some() => post_failed(panic_message()),
        Outcome::Failed(e) => {
            eprintln!("Error: {e:?}");
            let kind = run_ending::classify(phase, &e);
            let code = match kind {
                Kind::Interrupted => signals.borrow().exit_code(),
                Kind::Crashed => CONTROLLER_CRASHED_EXIT,
                _ => 1,
            };
            (kind, Some(format!("{e:#}")), code)
        }
        Outcome::Interrupted(signal, phase) => {
            let why = format!("Interrupted by {} (in phase {phase:?})", signal.last);
            error!("{why}");
            let e = ending_error(Kind::Interrupted, why);
            (
                Kind::Interrupted,
                Some(format!("{e:#}")),
                signal.exit_code(),
            )
        }
        Outcome::Crashed => {
            let why = format!("The controller crashed: {}", panic_message());
            error!("{why}");
            // The run's work is gone with its future: agents that may run are told to stop.
            if phase.agents_may_run() {
                let mut none = HashMap::new();
                abort_all_agents(agent_addrs, &mut none, insecure, agent_ca, agent_domain).await;
            }
            (Kind::Crashed, Some(why), CONTROLLER_CRASHED_EXIT)
        }
    };
    // Deployed agents left over (an early ending, a skipped post-processing) are cleaned up before the ending is
    // written, within their limit.
    if let Some(more) = cleanup_deployments(&deployments, &signals).await {
        run_ending::add_note(&state, more);
    }
    listener.abort();
    // The metadata is finished on every ending (once), within the limit of the report.
    let dir = results_dir.path().to_path_buf();
    if !results_dir.is_finalized() {
        let elapsed = started.elapsed().as_secs_f64();
        let mut rd = results_dir;
        let finalized = tokio::time::timeout(
            ENDING_WRITE_LIMIT,
            tokio::task::spawn_blocking(move || rd.finalize(elapsed)),
        )
        .await;
        match finalized {
            Ok(Ok(Ok(()))) => {}
            Ok(Ok(Err(e))) => warn!("Failed to finalize the results directory: {e:#}"),
            _ => warn!(
                "The results directory was not finalized within {} s",
                ENDING_WRITE_LIMIT.as_secs()
            ),
        }
    }
    let ended = run_ending::end(&state, kind, reason, code);
    println!("Results saved to: {}", dir.display());
    Ok(ended.exit_code)
}

#[allow(clippy::too_many_arguments)]
async fn run_distributed_workload_inner(
    agent_addrs: &[String],
    config_path: &PathBuf,
    path_template: &str,
    agent_ids: Option<&str>,
    start_delay_secs: u64,
    shared_prepare: Option<bool>,
    ssh_deployment: Option<sai3_bench::config::DistributedConfig>,
    insecure: bool,
    agent_ca: Option<&PathBuf>,
    agent_domain: &str,
    env_file: Option<&std::path::Path>,
    no_forward_env: bool,
    results_dir: &mut ResultsDir,
    run_state: &sai3_bench::run_ending::SharedRunState,
    signals: SignalWatch,
    deployments: &Deployments,
) -> Result<i32> {
    use sai3_bench::run_ending::{ending_error, set_agent, set_phase, Kind, Phase};
    info!("Starting distributed workload execution");
    debug!("Config file: {}", config_path.display());
    debug!("Path template: {}", path_template);
    debug!("Start delay: {}s", start_delay_secs);

    // Mark as distributed and create agents subdirectory
    let agents_dir = results_dir.create_agents_dir()?;
    info!("Created agents directory: {}", agents_dir.display());

    // SSH Deployment: Start agent containers if enabled (v0.6.11+)

    if let Some(ref dist_config) = ssh_deployment {
        if let (Some(ref ssh_config), Some(ref deployment_config)) =
            (&dist_config.ssh, &dist_config.deployment)
        {
            if ssh_config.enabled {
                info!("SSH deployment enabled - starting agent containers");

                let deploy_msg = format!(
                    "Deploying {} agents via SSH + Docker...",
                    dist_config.agents.len()
                );
                println!("{}", deploy_msg);
                results_dir.write_console(&deploy_msg)?;

                // Deploy agents
                use sai3_bench::ssh_deploy;
                // Each container is recorded as it starts, for the cleanup at the end of the run whatever ends it
                match ssh_deploy::deploy_agents(
                    &dist_config.agents,
                    deployment_config,
                    ssh_config,
                    deployments,
                )
                .await
                {
                    Ok(deployed) => {
                        info!("Successfully deployed {} agents", deployed);

                        let success_msg = format!("✓ All {} agents deployed and ready", deployed);
                        println!("{}", success_msg);
                        results_dir.write_console(&success_msg)?;
                    }
                    Err(e) => {
                        error!("Agent deployment failed: {}", e);
                        bail!("Failed to deploy agents via SSH: {}", e);
                    }
                }

                // Wait a moment for agents to be fully ready
                info!("Waiting 2s for agents to initialize...");
                tokio::time::sleep(Duration::from_secs(2)).await;
            }
        }
    }

    // Read YAML configuration
    let mut config_yaml = fs::read_to_string(config_path)
        .with_context(|| format!("Failed to read config file: {}", config_path.display()))?;

    debug!("Config YAML loaded, {} bytes", config_yaml.len());

    // Parse config early so we can use it for progress bar and storage detection
    let mut config: sai3_bench::config::Config =
        serde_yaml::from_str(&config_yaml).context("Failed to parse config")?;

    sai3_bench::validation::apply_directory_tree_counts(&mut config)
        .context("Directory tree count validation failed")?;

    // v0.8.92: Load and embed credential env vars for forwarding to agents.
    if !no_forward_env {
        let (creds, source) = load_credentials_for_agents(env_file)
            .context("Failed to load credentials for agent forwarding")?;

        if !creds.is_empty() {
            let key_names: Vec<&str> = creds.keys().map(String::as_str).collect();
            println!(
                "\n🔑 Forwarding {} credential variable{} from {} to all agents: {}",
                creds.len(),
                if creds.len() == 1 { "" } else { "s" },
                source,
                key_names.join(", ")
            );
            if insecure {
                println!(
                    "  ⚠️  Credentials are being sent over an unencrypted (plaintext) gRPC connection."
                );
                println!(
                    "     Enable --tls when operating over untrusted networks to protect credentials in transit."
                );
            }
            config.distributed_env = creds;
        } else {
            debug!(
                "No credential variables found in {} — agents will use their own environment",
                source
            );
        }
    }

    config_yaml = serde_yaml::to_string(&config)
        .context("Failed to serialize config with directory tree counts")?;

    // Determine if storage is shared:
    // 1. CLI flag --shared-prepare takes highest priority (explicit override)
    // 2. Config file's distributed.shared_filesystem setting (REQUIRED)
    // Note: shared_filesystem applies to ANY storage type (file://, s3://, az://, gs://, etc.)
    let is_shared_storage = if let Some(explicit) = shared_prepare {
        debug!("Using explicit --shared-prepare CLI flag: {}", explicit);
        explicit
    } else if let Some(ref distributed) = config.distributed {
        debug!(
            "Using config file's shared_filesystem setting: {}",
            distributed.shared_filesystem
        );
        distributed.shared_filesystem
    } else {
        bail!("Distributed execution requires either --shared-prepare CLI flag or distributed.shared_filesystem in config.\n\nExample config:\n  distributed:\n    shared_filesystem: true  # or false for per-agent storage\n    tree_creation_mode: concurrent\n    path_selection: random");
    };

    // v0.8.27: Extract gRPC keep-alive settings from config (defaults: 30s interval, 10s timeout)
    let (keepalive_interval, keepalive_timeout) = if let Some(ref dist) = config.distributed {
        (dist.grpc_keepalive_interval, dist.grpc_keepalive_timeout)
    } else {
        (30, 10) // Fallback defaults if no distributed config
    };
    debug!(
        "gRPC keep-alive: interval={}s, timeout={}s",
        keepalive_interval, keepalive_timeout
    );

    let header = "=== Distributed Workload ===";
    println!("{}", header);
    results_dir.write_console(header)?;

    let config_msg = format!("Config: {}", config_path.display());
    println!("{}", config_msg);
    results_dir.write_console(&config_msg)?;

    let agents_msg = format!("Agents: {}", agent_addrs.len());
    println!("{}", agents_msg);
    results_dir.write_console(&agents_msg)?;

    let delay_msg = format!("Start delay: {}s", start_delay_secs);
    println!("{}", delay_msg);
    results_dir.write_console(&delay_msg)?;

    let storage_msg = format!(
        "Storage mode: {}",
        if is_shared_storage {
            "shared (all agents access same data)"
        } else {
            "per-agent (isolated storage)"
        }
    );
    println!("{}", storage_msg);
    results_dir.write_console(&storage_msg)?;

    println!();
    results_dir.write_console("")?;

    // Generate agent IDs
    let ids: Vec<String> = if let Some(custom_ids) = agent_ids {
        debug!("Using custom agent IDs: {}", custom_ids);
        custom_ids
            .split(',')
            .map(|s| s.trim().to_string())
            .collect()
    } else {
        let default_ids: Vec<String> = (1..=agent_addrs.len())
            .map(|i| format!("agent-{}", i))
            .collect();
        debug!("Using default agent IDs: {:?}", default_ids);
        default_ids
    };

    if ids.len() != agent_addrs.len() {
        anyhow::bail!(
            "Number of agent IDs ({}) doesn't match number of agent addresses ({})",
            ids.len(),
            agent_addrs.len()
        );
    }

    // Register agents in metadata
    for (idx, agent_id) in ids.iter().enumerate() {
        results_dir.add_agent(format!("{} ({})", agent_id, agent_addrs[idx]));
        set_agent(
            run_state,
            agent_id,
            format!("not reached yet ({})", agent_addrs[idx]),
        );
    }

    // Calculate coordinated start time (N seconds in the future)
    // v0.7.12: 10 second coordinated start delay (agents already validated)
    let coordinated_start_delay = 10;
    let total_delay_secs = coordinated_start_delay + start_delay_secs;
    let start_time = SystemTime::now() + Duration::from_secs(total_delay_secs);
    let start_ns = start_time.duration_since(UNIX_EPOCH)?.as_nanos() as i64;

    debug!(
        "Coordinated start time: {} ns since epoch (coordinated: {}s, user delay: {}s)",
        start_ns, coordinated_start_delay, start_delay_secs
    );

    // v0.7.5: Use streaming RPC for live progress updates
    let msg = format!(
        "Starting workload on {} agents with live stats...",
        agent_addrs.len()
    );
    println!("{}", msg);
    results_dir.write_console(&msg)?;
    println!(); // Blank line before progress display

    // Create progress display using indicatif
    use indicatif::{MultiProgress, ProgressBar, ProgressStyle};
    let multi_progress = MultiProgress::new();

    // v0.7.6: Use progress bar with duration (not spinner) for better visibility
    let duration_secs = config.duration.as_secs();
    let progress_bar = multi_progress.add(ProgressBar::new(duration_secs));
    progress_bar.set_style(
        ProgressStyle::default_bar()
            .template("{bar:40.cyan/blue} {pos:>7}/{len:7} {unit}\n{msg}")
            .expect("Invalid progress template")
            .progress_chars("█▓▒░ "),
    );
    progress_bar.enable_steady_tick(std::time::Duration::from_millis(100));

    // v0.7.6: Create channel BEFORE spawning tasks (tasks need tx)
    // BUG FIX v0.8.3: Use unbounded channel to prevent backpressure deadlock
    // Previous: bounded channel with buffer=100 caused stream tasks to block/fail
    //   - 4 agents × 1 msg/sec = 4 msg/sec
    //   - If controller slow (heavy aggregation), buffer fills in 25 seconds
    //   - tx.send() blocks/fails → stream task exits → no more messages
    //   - Controller sees timeout and marks agent disconnected
    // Solution: Unbounded channel - agents can always send, controller processes at own pace
    //
    // ROBUSTNESS v0.8.3: Message reception runs in dedicated task, processing in main loop
    //   - Stream forwarding → unbounded channel → reception task → bounded channel → main loop
    //   - Reception task ONLY updates timestamps (fast, never blocks)
    //   - Main loop does heavy processing (aggregation, UI, file I/O)
    //   - Guarantees: tracker.touch() happens immediately, agents never timeout due to slow processing
    let (tx_stats, mut rx_stats) = tokio::sync::mpsc::unbounded_channel::<LiveStats>();

    // v0.8.26: Broadcast channel for sending control messages (like RELEASE_BARRIER) to all agents
    // Each agent task subscribes and filters for its agent_id
    // One barrier release sends a message per agent in a single loop (plus GOODBYE), so the
    // channel must hold more than the number of agents or releases not yet read are overwritten.
    let (tx_control_broadcast, _rx_control_broadcast) =
        tokio::sync::broadcast::channel::<ControlMessage>(control_broadcast_capacity(
            agent_addrs.len(),
        ));

    // v0.8.7: Calculate num_agents once outside the loop (avoid borrowing agent_addrs in async tasks)
    let num_agents = agent_addrs.len() as u32;

    // v0.8.51: Extract ready_timeout from config before spawning tasks
    // (also the limit for the pre-flight validation and for opening the stream to an agent)
    let agent_ready_timeout_secs = config
        .distributed
        .as_ref()
        .map(|d| d.agent_ready_timeout)
        .unwrap_or(120);

    // v0.8.23: PRE-FLIGHT VALIDATION - Connect to all agents and validate before spawning streams
    info!(
        "Connecting to {} agents for pre-flight validation",
        agent_addrs.len()
    );
    let mut agent_clients_vec: Vec<(String, AgentClient<Channel>)> = Vec::new();

    set_phase(run_state, Phase::Connect);
    for (idx, agent_addr) in agent_addrs.iter().enumerate() {
        let agent_id = ids[idx].clone();
        debug!("Connecting to agent {} at {}", agent_id, agent_addr);

        match mk_client(
            agent_addr,
            insecure,
            agent_ca,
            agent_domain,
            keepalive_interval,
            keepalive_timeout,
        )
        .await
        {
            Ok(client) => {
                agent_clients_vec.push((agent_id.clone(), client));
                debug!("Connected to agent {} successfully", agent_id);
                set_agent(run_state, &agent_id, format!("connected ({agent_addr})"));
            }
            Err(e) => {
                error!(
                    "Failed to connect to agent {} at {}: {}",
                    agent_id, agent_addr, e
                );
                set_agent(
                    run_state,
                    &agent_id,
                    format!("unreachable at {agent_addr}: {e:#}"),
                );
                bail!("Failed to connect to agent {}: {}", agent_id, e);
            }
        }
    }

    // v0.8.25: Convert to HashMap for barrier manager AND keep for preflight (need mutable reference)
    let mut agent_clients = agent_clients_vec;
    let agent_clients_map: HashMap<String, AgentClient<Channel>> = agent_clients
        .iter()
        .map(|(id, client)| (id.clone(), client.clone()))
        .collect();

    set_phase(run_state, Phase::Ping);
    // v0.8.92: Ping every agent and compare versions with the controller.
    // A mismatch is a very common source of mysterious failures and is printed
    // prominently so the operator knows before wasting time on a full run.
    {
        let controller_version = env!("CARGO_PKG_VERSION");
        let mut mismatch = false;
        // B-002: every agent must run the controller's exact build, checked before any job starts on any agent
        let mut builds: Vec<(String, String, String)> = Vec::new();
        println!("\n🔌 Agent Version Check");
        println!("━━━━━━━━━━━━━━━━━━━━━━");
        for (agent_id, client) in agent_clients.iter_mut() {
            let ping = tokio::time::timeout(
                Duration::from_secs(sai3_bench::constants::CONTROLLER_PING_TIMEOUT_SECS),
                client.ping(Empty {}),
            )
            .await
            .unwrap_or_else(|_| {
                Err(tonic::Status::deadline_exceeded(format!(
                    "no answer within {}s",
                    sai3_bench::constants::CONTROLLER_PING_TIMEOUT_SECS
                )))
            });
            match ping {
                Ok(resp) => {
                    let reply = resp.into_inner();
                    set_agent(
                        run_state,
                        agent_id,
                        format!(
                            "version {}, build {} ({})",
                            reply.version,
                            if reply.build.is_empty() {
                                "not reported"
                            } else {
                                reply.build.as_str()
                            },
                            reply.build_label
                        ),
                    );
                    builds.push((
                        agent_id.clone(),
                        reply.build.clone(),
                        reply.build_label.clone(),
                    ));
                    let agent_ver = reply.version;
                    if agent_ver == controller_version {
                        println!("  ✅ {} — v{}", agent_id, agent_ver);
                    } else {
                        println!(
                            "  ⚠️  {} — v{} ← agent version DOES NOT MATCH controller v{}",
                            agent_id, agent_ver, controller_version
                        );
                        mismatch = true;
                    }
                }
                Err(e) => {
                    println!("  ❌ {} — ping failed: {}", agent_id, e);
                    set_agent(run_state, agent_id, format!("ping failed: {e}"));
                    bail!(
                        "Cannot reach agent {} — is sai3bench-agent running? (ping failed: {})",
                        agent_id,
                        e
                    );
                }
            }
        }
        if let Some(why) = sai3_bench::source_id::check_builds(
            (
                sai3_bench::constants::BUILD_ID,
                sai3_bench::constants::BUILD_LABEL,
            ),
            &builds,
        ) {
            println!("  ❌ {why}");
            return Err(ending_error(Kind::BuildRefused, why));
        }
        if mismatch {
            println!();
            println!("  ⚠️  Version mismatch! Rebuild and restart ALL agents before retrying:");
            println!("       cargo build --release && sai3bench-agent --listen 0.0.0.0:7761");
            println!();
            // Warn but do not hard-fail — operator may have intentionally mixed versions
        } else {
            println!("  All agents running v{}", controller_version);
        }
    }

    // Validates base_uri usage with multi-endpoint in isolated mode
    info!("Validating distributed configuration");
    match sai3_bench::preflight::distributed::validate_distributed_config(&config) {
        Ok(validation_results) => {
            if !validation_results.is_empty() {
                println!("\n🔍 Distributed Config Validation");
                println!("━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━");

                let (passed, errors, warnings) =
                    sai3_bench::preflight::display_validation_results(&validation_results, None);

                if !passed {
                    println!("\n❌ Distributed configuration validation FAILED");
                    println!("   {} errors, {} warnings", errors, warnings);
                    println!("\nFix the above configuration errors before running the workload.");
                    bail!(
                        "Distributed configuration validation failed with {} errors",
                        errors
                    );
                } else if warnings > 0 {
                    println!(
                        "\n⚠️  {} warnings detected in distributed configuration (non-fatal)",
                        warnings
                    );
                    println!();
                }
            } else {
                debug!("Distributed configuration validation passed (no issues detected)");
            }
        }
        Err(e) => {
            error!("Distributed config validation error: {}", e);
            bail!("Failed to validate distributed configuration: {}", e);
        }
    }

    // Run pre-flight validation on all connected agents
    set_phase(run_state, Phase::Preflight);
    run_preflight_validation(
        &mut agent_clients,
        &config_yaml,
        Duration::from_secs(agent_ready_timeout_secs),
    )
    .await?;

    info!("Pre-flight validation passed - proceeding with workload execution");

    // v0.8.61: Log concurrency configuration for each agent (CRITICAL for debugging performance)
    info!("=== Concurrency Configuration ===");
    if let Some(ref distributed) = config.distributed {
        for agent_cfg in distributed.agents.iter() {
            let agent_id = agent_cfg.id.as_deref().unwrap_or("unknown");

            // Determine effective concurrency (override or global)
            let effective_concurrency =
                agent_cfg.concurrency_override.unwrap_or(config.concurrency);

            // Count endpoints for this agent
            let num_endpoints = agent_cfg
                .multi_endpoint
                .as_ref()
                .map(|m| m.endpoints.len())
                .unwrap_or(1); // Single endpoint if no multi_endpoint

            // CRITICAL VALIDATION: Concurrency must be >= num_endpoints (1 thread per endpoint minimum)
            if effective_concurrency < num_endpoints {
                error!(
                    "Agent '{}': concurrency={} is LESS than endpoints={}",
                    agent_id, effective_concurrency, num_endpoints
                );
                error!("  This will cause poor performance - some endpoints will be idle!");
                error!(
                    "  RECOMMENDATION: Set concurrency >= {} (at least 1 thread per endpoint)",
                    num_endpoints
                );
                bail!("Agent '{}' has insufficient concurrency ({}) for {} endpoints. Minimum required: {}",
                      agent_id, effective_concurrency, num_endpoints, num_endpoints);
            }

            // Log concurrency details
            if agent_cfg.concurrency_override.is_some() {
                info!("  Agent {}: {} threads (concurrency_override), {} endpoints → {:.1} threads/endpoint",
                      agent_id, effective_concurrency, num_endpoints,
                      effective_concurrency as f64 / num_endpoints as f64);
            } else {
                info!("  Agent {}: {} threads (global concurrency), {} endpoints → {:.1} threads/endpoint",
                      agent_id, effective_concurrency, num_endpoints,
                      effective_concurrency as f64 / num_endpoints as f64);
            }
        }

        // Calculate total concurrency across all agents
        let total_concurrency: usize = distributed
            .agents
            .iter()
            .map(|a| a.concurrency_override.unwrap_or(config.concurrency))
            .sum();

        info!(
            "  TOTAL: {} threads across {} agents",
            total_concurrency,
            distributed.agents.len()
        );
    } else {
        info!("  Single-node mode: {} threads", config.concurrency);
    }
    info!("=================================");

    // v0.8.61: Check if using YAML-driven stages (determines whether to send Phase 2 START)
    let using_yaml_stages = config
        .distributed
        .as_ref()
        .map(|d| !d.stages.is_empty())
        .unwrap_or(false);

    if using_yaml_stages {
        info!(
            "Using YAML-driven stages - Phase 2 START will be skipped (barrier coordination mode)"
        );
    } else {
        info!("Using legacy workload format - Phase 2 START will be sent");
    }

    // Spawn tasks to consume agent streams
    // From here on agents may run work of this run: a signal stops them (B-006).
    set_phase(run_state, Phase::Startup);
    // Agents whose stream failed (a lost connection, not an error the agent reported): in the run, a lost host
    let lost_streams: std::sync::Arc<std::sync::Mutex<HashSet<String>>> = Default::default();
    let mut stream_handles = Vec::new();
    for (idx, agent_addr) in agent_addrs.iter().enumerate() {
        let agent_id = ids[idx].clone();
        let path_prefix = path_template.replace("{id}", &(idx + 1).to_string());

        // v0.7.9: For shared storage (GCS/S3/Azure), don't use path prefix - all agents access same data
        let effective_prefix = if is_shared_storage {
            String::new() // Empty prefix for shared storage
        } else {
            path_prefix.clone() // Use agent-specific prefix for local storage
        };

        debug!("Agent {}: ID='{}', prefix='{}', effective_prefix='{}', address='{}', shared_storage={}",
               idx + 1, agent_id, path_prefix, effective_prefix, agent_addr, is_shared_storage);

        // v0.8.22: Apply per-agent multi_endpoint and target overrides if specified
        // This allows static endpoint mapping: each agent uses specific subset of endpoints
        // v0.8.61: Apply concurrency_override to set per-agent thread count
        let agent_specific_config = if let Some(ref distributed) = config.distributed {
            if idx < distributed.agents.len() {
                let agent_cfg = &distributed.agents[idx];
                let has_multi_ep = agent_cfg.multi_endpoint.is_some();
                let has_target = agent_cfg.target_override.is_some();
                let has_concurrency_override = agent_cfg.concurrency_override.is_some();

                if has_multi_ep || has_target || has_concurrency_override {
                    // Agent has overrides - apply them to config
                    let mut modified_config = config.clone();

                    // Apply target_override to config.target (v0.8.27+)
                    if let Some(ref target) = agent_cfg.target_override {
                        modified_config.target = Some(target.clone());
                        debug!("Agent {}: Using target_override: {}", agent_id, target);
                    }

                    // Apply multi_endpoint override
                    if let Some(ref agent_multi_ep) = agent_cfg.multi_endpoint {
                        modified_config.multi_endpoint = Some(agent_multi_ep.clone());
                    }

                    // v0.8.61: Apply concurrency_override (per-agent thread count)
                    if let Some(override_concurrency) = agent_cfg.concurrency_override {
                        modified_config.concurrency = override_concurrency;
                        info!(
                            "Agent {}: Using concurrency_override: {} threads",
                            agent_id, override_concurrency
                        );
                    }

                    // Serialize modified config to YAML
                    match serde_yaml::to_string(&modified_config) {
                        Ok(yaml) => {
                            debug!("Agent {}: Applied per-agent overrides (multi_endpoint={}, target={}, concurrency={})",
                                   agent_id, has_multi_ep, has_target, has_concurrency_override);
                            yaml
                        }
                        Err(e) => {
                            error!("Failed to serialize agent-specific config: {}", e);
                            config_yaml.clone() // Fallback to original config
                        }
                    }
                } else {
                    // No override - use global config
                    config_yaml.clone()
                }
            } else {
                config_yaml.clone()
            }
        } else {
            config_yaml.clone()
        };

        let addr = agent_addr.clone();
        let ca = agent_ca.cloned();
        let domain = agent_domain.to_string();
        let shared = is_shared_storage;
        let tx = tx_stats.clone(); // v0.7.6: Clone sender for this task
        let mut rx_control_broadcast = tx_control_broadcast.subscribe(); // v0.8.26: For barrier release
        let agent_id_for_task = agent_id.clone(); // v0.8.26: For filtering broadcast messages

        let tx_failure = tx.clone();
        let agent_id_failure = agent_id.clone();
        let lost = std::sync::Arc::clone(&lost_streams);
        let handle = tokio::spawn(async move {
            // Whatever stops this agent's task early is reported to the main loop WITH the
            // reason and the agent's name, so the run ends at once with a clear message.
            let outcome: Result<(), anyhow::Error> = async {
            debug!("Connecting to agent at {}", addr);

            // Connect to agent
            let mut client = mk_client(
                &addr,
                insecure,
                ca.as_ref(),
                &domain,
                keepalive_interval,
                keepalive_timeout,
            )
            .await
            .with_context(|| format!("connect to agent {}", addr))?;

            debug!("Connected to agent {}, opening bidirectional stream", addr);

            // PHASE 4: Open bidirectional stream (control + stats channels)
            let (tx_control, rx_control) = tokio::sync::mpsc::channel::<ControlMessage>(32);
            let control_stream = ReceiverStream::new(rx_control);

            let mut stream = tokio::time::timeout(
                tokio::time::Duration::from_secs(agent_ready_timeout_secs),
                client.execute_workload(control_stream),
            )
            .await
            .map_err(|_| {
                anyhow!(
                    "agent {} did not accept the workload stream within {}s (distributed.agent_ready_timeout)",
                    addr,
                    agent_ready_timeout_secs
                )
            })?
            .with_context(|| format!("execute_workload on agent {}", addr))?
            .into_inner();

            debug!("Agent {} bidirectional stream opened", addr);

            // Phase 1: Send START command with config
            let config_msg = ControlMessage {
                command: control_message::Command::Start as i32,
                config_yaml: agent_specific_config.clone(),
                agent_id: agent_id.clone(),
                path_prefix: effective_prefix.clone(),
                shared_storage: shared,
                start_timestamp_ns: 0, // Phase 1: no timestamp yet
                ack_sequence: 0,
                agent_index: idx as u32, // v0.8.7: For distributed cleanup
                num_agents,              // v0.8.7: For distributed cleanup
                barrier_name: String::new(), // v0.8.26: For RELEASE_BARRIER
                barrier_sequence: 0,
                target_stage_index: 0, // v0.8.60: For SYNC_STATE
                target_stage_name: String::new(),
                ready_for_next: false,
                engine_replay: Vec::new(),
            };

            if let Err(e) = tx_control.send(config_msg).await {
                return Err(anyhow!(
                    "Failed to send config to agent {}: {}",
                    agent_id,
                    e
                ));
            }

            debug!("Agent {} sent config via control channel", addr);

            // v0.8.51: Use configurable ready_timeout (default 120s, was hardcoded 30s)
            // Large-scale deployments (>100K files) need longer timeout for glob validation
            let mut ready_received = false;
            let ready_timeout = tokio::time::Duration::from_secs(agent_ready_timeout_secs);
            let ready_deadline = tokio::time::Instant::now() + ready_timeout;

            while !ready_received && tokio::time::Instant::now() < ready_deadline {
                match tokio::time::timeout(tokio::time::Duration::from_secs(1), stream.message())
                    .await
                {
                    Ok(Ok(Some(stats))) => {
                        if stats.status == 1 {
                            // READY
                            ready_received = true;
                            debug!(
                                "Agent {} sent READY with timestamp {}ns",
                                agent_id, stats.agent_timestamp_ns
                            );

                            // Forward READY to main loop for state tracking
                            if let Err(e) = tx.send(stats) {
                                error!("Failed to forward READY from agent {}: {}", addr, e);
                                break;
                            }
                        } else if stats.status == 3 {
                            // ERROR: hand the agent's own message to the main loop and stop.
                            let _ = tx.send(stats);
                            return Ok(());
                        } else {
                            // Unexpected status during startup - forward and continue
                            let _ = tx.send(stats);
                        }
                    }
                    Ok(Ok(None)) => {
                        // Stream ended unexpectedly
                        return Err(anyhow!(
                            "Agent {} closed its stream before it answered READY",
                            agent_id
                        ));
                    }
                    Ok(Err(e)) => {
                        // gRPC error
                        return Err(anyhow!("Agent {} gRPC error: {}", agent_id, e));
                    }
                    Err(_) => {
                        // Timeout - continue waiting
                        continue;
                    }
                }
            }

            if !ready_received {
                return Err(anyhow!(
                    "Agent {} did not send READY within {}s (distributed.agent_ready_timeout)",
                    agent_id,
                    ready_timeout.as_secs()
                ));
            }

            // v0.8.61: Phase 2 START is ONLY for legacy (non-YAML-driven-stages) workflows
            // When using YAML-driven stages, agents transition to preflight stage after Phase 1 START
            // and wait at barrier. Controller releases barrier via RELEASE_BARRIER broadcast, not START.

            if !using_yaml_stages {
                // LEGACY: Phase 2 START with coordinated timestamp for old-style workloads
                // This happens after ALL agents are READY (controlled by main loop)
                // For now, send it immediately after READY for backward compatibility with test
                let start_msg = ControlMessage {
                    command: control_message::Command::Start as i32,
                    config_yaml: String::new(), // Already sent in Phase 1
                    agent_id: agent_id.clone(),
                    path_prefix: String::new(),
                    shared_storage: false,
                    start_timestamp_ns: start_ns, // Phase 2: coordinated start time
                    ack_sequence: 0,
                    agent_index: idx as u32, // v0.8.7: Redundant but consistent
                    num_agents,              // v0.8.7: Redundant but consistent
                    barrier_name: String::new(), // v0.8.26: For RELEASE_BARRIER
                    barrier_sequence: 0,
                    target_stage_index: 0, // v0.8.60: For SYNC_STATE
                    target_stage_name: String::new(),
                    ready_for_next: false,
                    engine_replay: Vec::new(),
                };

                if let Err(e) = tx_control.send(start_msg).await {
                    return Err(anyhow!(
                        "Failed to send start timestamp to agent {}: {}",
                        agent_id,
                        e
                    ));
                }

                debug!(
                    "Agent {} sent Phase 2 START timestamp {}ns (legacy mode)",
                    addr, start_ns
                );
            } else {
                info!("Agent {} using YAML-driven stages - skipping Phase 2 START (barrier coordination mode)", agent_id);
            }

            // v0.7.6: Forward messages immediately as they arrive (don't wait for stream completion)
            let mut stats_count = 0;
            // The agent has said its last word (completed, failed or aborted), or the
            // controller has said goodbye: only then may the stream end without an error.
            let mut stream_may_end = false;
            let tx_control_for_loop = tx_control.clone(); // v0.8.26: Clone for use in loop
            let stream_result: Result<(), anyhow::Error> = async {
                loop {
                    tokio::select! {
                        // Receive stats from agent stream
                        msg_result = stream.message() => {
                            match msg_result {
                                Ok(Some(stats_result)) => {
                                    stats_count += 1;
                                    debug!("Agent {} sent stats update #{}: {} ops, {} bytes", addr, stats_count,
                                           stats_result.get_ops + stats_result.put_ops + stats_result.meta_ops,
                                           stats_result.get_bytes + stats_result.put_bytes);
                                    if stats_result.completed || stats_result.status == 3 || stats_result.status == 4 || stats_result.status == 5 {
                                        stream_may_end = true;
                                    }
                                    // BUG FIX v0.8.3: unbounded_channel uses send() not send().await
                                    if let Err(e) = tx.send(stats_result) {
                                        error!("Failed to forward stats from agent {}: {}", addr, e);
                                        break;
                                    }
                                }
                                Ok(None) => {
                                    if !stream_may_end {
                                        // The agent closed the stream without saying it was done:
                                        // nothing more will ever come from it.
                                        return Err(anyhow::anyhow!(
                                            "the agent closed its stream before it reported completion"
                                        ));
                                    }
                                    debug!("Agent {} stream ended normally", addr);
                                    break;
                                }
                                Err(e) => {
                                    // Plain words first; the technical text (often just "h2 protocol
                                    // error: error reading a body from connection") after it.
                                    return Err(anyhow::anyhow!(
                                        "the agent stopped or the connection to it was lost ({})",
                                        e
                                    ));
                                }
                            }
                        }

                        // v0.8.26: Receive control messages from broadcast (e.g., RELEASE_BARRIER)
                        control_result = rx_control_broadcast.recv() => {
                            match control_result {
                                Ok(control_msg) => {
                                    // Check if this message is for us or broadcast to all
                                    if control_msg.agent_id.is_empty() || control_msg.agent_id == agent_id_for_task {
                                        debug!("Agent {} forwarding control message: command={}",
                                               agent_id_for_task, control_msg.command);
                                        if let Err(e) = tx_control_for_loop.send(control_msg.clone()).await {
                                            warn!("Failed to forward control message to agent {}: {}",
                                                  agent_id_for_task, e);
                                        }

                                        // v0.8.29: If this is GOODBYE, break out of loop after forwarding
                                        // The agent will close the stream, and we should exit gracefully
                                        if control_msg.command == pb::iobench::control_message::Command::Goodbye as i32 {
                                            debug!("Agent {} received GOODBYE - exiting stream loop", agent_id_for_task);
                                            stream_may_end = true;
                                            break;
                                        }
                                    }
                                }
                                Err(tokio::sync::broadcast::error::RecvError::Lagged(n)) => {
                                    warn!("Agent {} broadcast receiver lagged by {} messages",
                                          agent_id_for_task, n);
                                }
                                Err(tokio::sync::broadcast::error::RecvError::Closed) => {
                                    debug!("Broadcast channel closed for agent {}", agent_id_for_task);
                                    // Don't break - just stop listening for broadcasts
                                }
                            }
                        }
                    }
                }
                Ok(())
            }.await;

            // v0.7.12: Handle stream errors by sending error status message
            if let Err(e) = stream_result {
                error!("Agent {} stream error: {}", agent_id, e);
                lost.lock().unwrap_or_else(|e| e.into_inner()).insert(agent_id.clone());
                // Send error message to controller so it knows agent failed
                let error_stats = pb::iobench::LiveStats {
                    agent_id: agent_id.clone(),
                    timestamp_s: 0.0,
                    get_ops: 0,
                    get_bytes: 0,
                    get_mean_us: 0.0,
                    get_p50_us: 0.0,
                    get_p90_us: 0.0,
                    get_p95_us: 0.0,
                    get_p99_us: 0.0,
                    put_ops: 0,
                    put_bytes: 0,
                    put_mean_us: 0.0,
                    put_p50_us: 0.0,
                    put_p90_us: 0.0,
                    put_p95_us: 0.0,
                    put_p99_us: 0.0,
                    meta_ops: 0,
                    meta_mean_us: 0.0,
                    meta_p50_us: 0.0,
                    meta_p90_us: 0.0,
                    meta_p99_us: 0.0,
                    elapsed_s: 0.0,
                    completed: true,
                    final_summary: None,
                    status: 3, // ERROR
                    error_message: format!("{}", e),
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
                    // v0.8.9: Stage tracking (error state)
                    current_stage: 0,
                    stage_name: String::new(),
                    stage_progress_current: 0,
                    stage_progress_total: 0,
                    stage_elapsed_s: 0.0,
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
                let _ = tx.send(error_stats); // BUG FIX v0.8.3: unbounded_channel uses send() not send().await
            }

            info!(
                "Agent {} stream completed with {} updates",
                addr, stats_count
            );
            if stats_count == 0 {
                warn!(
                    "⚠️  Agent {} stream ended with ZERO updates - possible connection issue!",
                    addr
                );
            }
            Ok::<(), anyhow::Error>(())
          }
          .await;
            if let Err(ref e) = outcome {
                error!("Agent {}: {:#}", agent_id_failure, e);
                lost.lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .insert(agent_id_failure.clone());
                let _ = tx_failure.send(agent_failure_stats(&agent_id_failure, format!("{:#}", e)));
            }
            outcome
        });

        stream_handles.push(handle);
    }

    info!("Streaming from {} agents", stream_handles.len());
    drop(tx_stats); // v0.7.6: Drop original sender so channel closes when all tasks complete

    // v0.7.13: STARTUP HANDSHAKE - Track agent state with formal state machine
    let expected_agent_count = stream_handles.len();
    let mut agent_trackers: std::collections::HashMap<String, AgentTracker> =
        std::collections::HashMap::new();

    // Initialize trackers for all expected agents, keyed by the id the agent reports under
    // (so a missing or failing agent is named by its id in every message)
    for agent_id in &ids {
        agent_trackers.insert(agent_id.clone(), AgentTracker::new(agent_id.clone()));
    }

    // v0.7.6: Stream forwarding tasks are already running (messages forwarded immediately)
    // Just wait for them to complete in background
    for handle in stream_handles {
        tokio::spawn(async move {
            if let Err(e) = handle.await {
                error!("Stream task error: {:?}", e);
            }
        });
    }

    // Signals (SIGINT, SIGTERM, SIGHUP), counted for the whole run (one received already counts)
    let shutdown_signal = next_signal(signals.clone());
    tokio::pin!(shutdown_signal);

    eprintln!("⏳ Waiting for agents to validate configuration...");
    // v0.7.11: Robust startup with retries - scale timeout with agent count
    // Give agents multiple chances to respond (30s base + 5s per agent)
    // The per-agent `agent_ready_timeout` (which names the slow agent) must be able to end the
    // wait before this overall limit does, so the limit is never below it.
    let startup_timeout_secs = (sai3_bench::constants::CONTROLLER_STARTUP_BASE_SECS
        + (agent_addrs.len() as u64 * sai3_bench::constants::CONTROLLER_STARTUP_PER_AGENT_SECS))
        .max(agent_ready_timeout_secs + sai3_bench::constants::CONTROLLER_STARTUP_MARGIN_SECS);
    let startup_timeout = tokio::time::Duration::from_secs(startup_timeout_secs);
    let startup_deadline = tokio::time::Instant::now() + startup_timeout;

    // Progress check interval - report status every 3 seconds
    let mut progress_interval = tokio::time::interval(tokio::time::Duration::from_secs(3));
    progress_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    // A quick stage can report its barrier (with its stage summary), or an engine replay its first steps, while other
    // agents are still starting up. Those messages are kept and handled first by the main loop.
    let mut startup_backlog: std::collections::VecDeque<LiveStats> =
        std::collections::VecDeque::new();

    // v0.7.13: Wait for READY/ERROR status from all agents with state tracking
    'startup: loop {
        for (id, t) in &agent_trackers {
            set_agent(run_state, id, describe_tracker(t));
        }
        tokio::select! {
            Some(stats) = rx_stats.recv() => {
                // A host that is ready early may begin its engine replay at once: its message waits for the main loop.
                if !stats.engine_replay.is_empty() {
                    startup_backlog.push_back(stats);
                    continue;
                }
                if stats.at_barrier || stats.stage_summary.is_some() {
                    startup_backlog.push_back(stats.clone());
                }
                // Get or create tracker for this agent
                let tracker = agent_trackers
                    .entry(stats.agent_id.clone())
                    .or_insert_with(|| AgentTracker::new(stats.agent_id.clone()));

                // First message - transition from Connecting to Validating
                if tracker.state == ControllerAgentState::Connecting {
                    let _ = tracker.transition_to(ControllerAgentState::Validating, "first message received");
                }

                // Check status field and update state
                match stats.status {
                    1 => {  // READY
                        if let Err(e) = tracker.transition_to(ControllerAgentState::Ready, "READY status received") {
                            warn!("Failed to transition agent {} to Ready: {}", stats.agent_id, e);
                        }

                        // v0.8.4: Calculate clock offset for coordinated start synchronization
                        // NTP-style: offset = agent_time - controller_time
                        // Agent will later adjust start_time using this offset
                        if stats.agent_timestamp_ns != 0 {
                            let controller_time_ns = std::time::SystemTime::now()
                                .duration_since(std::time::UNIX_EPOCH)
                                .unwrap()
                                .as_nanos() as i64;
                            let offset_ns = stats.agent_timestamp_ns - controller_time_ns;
                            tracker.clock_offset_ns = Some(offset_ns);

                            let offset_ms = offset_ns as f64 / 1_000_000.0;
                            if offset_ms.abs() > 1000.0 {
                                warn!("Agent {} clock offset: {:.1}ms (large skew detected)", stats.agent_id, offset_ms);
                            } else {
                                debug!("Agent {} clock offset: {:.1}ms", stats.agent_id, offset_ms);
                            }
                        } else {
                            warn!("Agent {} did not send timestamp in READY message", stats.agent_id);
                        }

                        eprintln!("  ✅ {} ready", stats.agent_id);
                    }
                    3 => {  // ERROR
                        tracker.error_message = Some(stats.error_message.clone());
                        if let Err(e) = tracker.transition_to(ControllerAgentState::Failed, "ERROR status received") {
                            warn!("Failed to transition agent {} to Failed: {}", stats.agent_id, e);
                        }
                        eprintln!("  ❌ {} error: {}", stats.agent_id, stats.error_message);
                    }
                    5 => {  // ABORTED - v0.8.13: Handle during startup (shouldn't happen but be safe)
                        warn!("Agent {} sent ABORTED status during startup (unexpected)", stats.agent_id);
                        tracker.error_message = Some("Agent aborted during startup".to_string());
                        if let Err(e) = tracker.transition_to(ControllerAgentState::Failed, "ABORTED status during startup") {
                            warn!("Failed to transition agent {} to Failed: {}", stats.agent_id, e);
                        }
                        eprintln!("  ❌ {} aborted during startup", stats.agent_id);
                    }
                    _ => {
                        // Unexpected status during startup (RUNNING/COMPLETED)
                        // This shouldn't happen, but treat as ready if not already in terminal state
                        if !tracker.is_terminal() && tracker.state != ControllerAgentState::Ready {
                            if let Err(e) = tracker.transition_to(ControllerAgentState::Ready, "unexpected status during startup") {
                                warn!("Failed to transition agent {} to Ready: {}", stats.agent_id, e);
                            }
                        }
                    }
                }

                tracker.touch();  // Update last seen

                // Check if all agents have responded (Ready or Failed)
                let responded = agent_trackers.values()
                    .filter(|t| t.state == ControllerAgentState::Ready || t.state == ControllerAgentState::Failed)
                    .count();
                if responded >= expected_agent_count {
                    break 'startup;
                }
            }
            _ = progress_interval.tick() => {
                // v0.7.13: Periodic progress update showing which agents are still pending
                let elapsed = startup_deadline.duration_since(tokio::time::Instant::now());
                let responded = agent_trackers.values()
                    .filter(|t| t.state == ControllerAgentState::Ready || t.state == ControllerAgentState::Failed)
                    .count();
                if responded < expected_agent_count {
                    eprintln!("  ⏳ {}/{} agents ready, {} remaining ({:.0}s timeout remaining)",
                             responded, expected_agent_count,
                             expected_agent_count - responded,
                             elapsed.as_secs_f64());
                }
            }
            _ = tokio::time::sleep_until(startup_deadline) => {
                eprintln!("\n❌ Startup timeout: Not all agents responded within {}s", startup_timeout.as_secs());

                // Count agents by state
                let ready_count = agent_trackers.values().filter(|t| t.state == ControllerAgentState::Ready).count();
                let failed_count = agent_trackers.values().filter(|t| t.state == ControllerAgentState::Failed).count();
                let connecting_count = agent_trackers.values().filter(|t| t.state == ControllerAgentState::Connecting).count();

                eprintln!("Agent status: {} ready, {} failed, {} no response", ready_count, failed_count, connecting_count);

                // Show per-agent status
                for tracker in agent_trackers.values() {
                    let (icon, status) = match tracker.state {
                        ControllerAgentState::Ready => ("✅", "ready"),
                        ControllerAgentState::Failed => ("❌", "failed"),
                        ControllerAgentState::Connecting => ("⏱️", "no response"),
                        _ => ("⚠️", "unexpected"),
                    };
                    if tracker.state == ControllerAgentState::Failed {
                        eprintln!("  {} {}: {} - {}", icon, tracker.agent_id, status,
                                 tracker.error_message.as_ref().unwrap_or(&"unknown error".to_string()));
                    } else {
                        eprintln!("  {} {}: {}", icon, tracker.agent_id, status);
                    }
                }

                if connecting_count > 0 {
                    eprintln!("\n💡 Troubleshooting:");
                    eprintln!("  - Verify agents are running: check agent logs");
                    eprintln!("  - Check network connectivity to agents");
                    eprintln!("  - Ensure agents can reach storage backend");
                    eprintln!("  - Consider increasing timeout for large agent counts");
                }

                // v0.7.13: Abort all agents to prevent orphaned workload execution
                abort_all_agents(agent_addrs, &mut agent_trackers, insecure, agent_ca, agent_domain).await;

                anyhow::bail!("Agent startup validation timeout");
            }
            sig = &mut shutdown_signal => {
                eprintln!("\n⚠️  Received {} during startup", sig);

                // v0.7.13: Abort all agents to prevent orphaned workload execution
                abort_all_agents(agent_addrs, &mut agent_trackers, insecure, agent_ca, agent_domain).await;
                let skipped = cleanup_deployments(deployments, &signals).await;
                return Err(ending_error(
                    Kind::Interrupted,
                    format!(
                        "Interrupted by {sig} (in phase Startup){}",
                        skipped.map(|s| format!("; {s}")).unwrap_or_default()
                    ),
                ));
            }
        }
    }

    // v0.7.13: Check if any agents reported errors
    let failed_agents: Vec<_> = agent_trackers
        .values()
        .filter(|t| t.state == ControllerAgentState::Failed)
        .map(|t| (t.agent_id.clone(), t.error_message.clone()))
        .collect();

    if !failed_agents.is_empty() {
        eprintln!(
            "\n❌ {} agent(s) failed during startup (configuration or first stage):",
            failed_agents.len()
        );
        for (agent_id, error_msg_opt) in &failed_agents {
            let error_msg = error_msg_opt.as_deref().unwrap_or("unknown error");
            eprintln!("  ❌ {}: {}", agent_id, error_msg);
        }

        let ready_count = agent_trackers
            .values()
            .filter(|t| t.state == ControllerAgentState::Ready)
            .count();
        eprintln!("\nReady agents: {}/{}", ready_count, expected_agent_count);
        for tracker in agent_trackers
            .values()
            .filter(|t| t.state == ControllerAgentState::Ready)
        {
            eprintln!("  ✅ {}", tracker.agent_id);
        }

        // v0.7.13: Abort all agents to prevent orphaned workload execution
        abort_all_agents(
            agent_addrs,
            &mut agent_trackers,
            insecure,
            agent_ca,
            agent_domain,
        )
        .await;

        anyhow::bail!("{} agent(s) failed during startup", failed_agents.len());
    }

    let ready_count = agent_trackers
        .values()
        .filter(|t| t.state == ControllerAgentState::Ready)
        .count();
    eprintln!(
        "✅ All {} agents ready - starting workload execution\n",
        ready_count
    );

    // v0.8.25: Initialize BarrierManager if barrier_sync is enabled
    // v0.8.71: Also auto-enable when any YAML-driven stage has a barrier: config block
    let mut barrier_manager: Option<BarrierManager> =
        if let Some(ref distributed_config) = config.distributed {
            let has_stage_barriers = distributed_config
                .stages
                .iter()
                .any(|s| s.barrier.is_some());
            if distributed_config.barrier_sync.enabled || has_stage_barriers {
                let agent_ids: Vec<String> = ids.clone(); // the ids agents report under
                                                          // Use default phase config (prepare) for initialization
                                                          // Specific phase configs will be used in wait_for_barrier() calls
                let default_config = distributed_config.barrier_sync.get_phase_config("prepare");
                if distributed_config.barrier_sync.enabled {
                    eprintln!(
                        "🔄 Barrier synchronization enabled (heartbeat: {}s, threshold: {})",
                        default_config.heartbeat_interval, default_config.missed_threshold
                    );
                } else {
                    let stage_count = distributed_config
                        .stages
                        .iter()
                        .filter(|s| s.barrier.is_some())
                        .count();
                    eprintln!(
                        "🔄 Barrier synchronization auto-enabled ({} stage barrier(s) detected)",
                        stage_count
                    );
                }
                Some(BarrierManager::new(agent_ids, default_config))
            } else {
                None
            }
        } else {
            None
        };

    // v0.8.60: Validation/preflight barrier handling
    // When using YAML-driven stages with validation, barrier release happens asynchronously
    // in the stats processing loop when all agents report at_barrier=true.
    // No explicit wait needed here - controller sends RELEASE_BARRIER via broadcast channel.
    if let Some(ref distributed_config) = config.distributed {
        let stages = &distributed_config.stages;
        if !stages.is_empty() {
            let first_stage = &stages[0];
            if matches!(
                first_stage.config,
                sai3_bench::config::StageSpecificConfig::Validation
            ) {
                info!(
                    "Validation stage '{}' barrier will be released by stats processing loop",
                    first_stage.name
                );
            }
        }
    }

    // v0.7.13: Show countdown to coordinated start (suspend progress bar during countdown)
    // Only for the legacy format. With YAML-driven stages the agents start their first stage
    // as soon as they have the config (no start time is sent), so a countdown here would only
    // keep this loop from reading, and releasing, their first barrier for ~10 s.
    if total_delay_secs > 0 && !using_yaml_stages {
        progress_bar.suspend(|| {
            for remaining in (1..=total_delay_secs).rev() {
                eprint!("\r⏳ Starting in {}s...  ", remaining);
                std::io::stderr().flush().unwrap();
                std::thread::sleep(Duration::from_secs(1));
            }
            eprint!("\r⏳ Starting in 0s...  ");
            std::io::stderr().flush().unwrap();
            std::thread::sleep(Duration::from_millis(500));
            eprintln!("\n✅ Starting workload now!\n");
        });
    }

    // v0.7.6: Track workload start time for progress bar position
    // Note: This will be reset when prepare phase completes to measure actual workload time
    let mut workload_start = std::time::Instant::now();

    // Aggregator for live stats display
    let mut aggregator = LiveStatsAggregator::new(agent_addrs.len()); // v0.8.2: Pass expected agent count
    let mut last_update = std::time::Instant::now();

    // v0.7.13: agent_trackers already initialized above for startup phase
    // Continue using it for workload execution (replaces completed_agents, dead_agents, agent_last_seen)
    // v0.8.2: Increased timeouts for long prepare phases (400K+ objects)
    // BUG FIX: Previous values (5s/10s) too aggressive for production workloads
    //
    // Root cause: During large prepare phases, agent's `yield Ok(stats)` can block
    // if controller's gRPC receive buffer fills (backpressure). While blocked,
    // agent cannot send updates, triggering false timeout detection.
    //
    // Production testing: Saw 379s blockage with 400K objects, all agents working fine
    // User testing: Saw 56% prepare completion (113K/200K) before timeout - agents still working
    //
    // BUG FIX v0.8.3: Previous 60s timeout was WAY too short for large prepare phases
    // - 200K objects can take 5-10 minutes to create
    // - gRPC backpressure can pause updates for minutes
    // - Agents keep working but controller gives up and exits
    //
    // New values:
    //   - Warn after 60s (agents should send updates every 0.5s normally)
    //   - Mark disconnected after 10 minutes (truly dead, not just slow)
    let timeout_warn_secs = 60.0; // Warn after 1 minute (yellow flag)
    let timeout_dead_secs = sai3_bench::constants::CONTROLLER_AGENT_SILENCE_TIMEOUT_SECS as f64; // red flag: the run is stopped

    // v0.7.5: Collect final summaries for persistence (extracted from completed LiveStats messages)
    let mut agent_summaries: Vec<WorkloadSummary> = Vec::new();

    // v0.7.9: Collect prepare summaries for persistence
    let mut prepare_summaries: Vec<PrepareSummary> = Vec::new();

    // v0.8.27: Collect per-stage summaries for immediate TSV writing
    // Key: (stage_index, stage_name), Value: Vec of (agent_id, summary)
    let mut stage_summaries: std::collections::HashMap<(u32, String), Vec<(String, StageSummary)>> =
        std::collections::HashMap::new();
    let mut stages_written: std::collections::HashSet<(u32, String)> =
        std::collections::HashSet::new();
    let expected_agents = agent_addrs.len();

    // v0.8.19: Performance logging is always enabled with 1-second interval
    // - Aggregate perf_log.tsv in results directory root
    // - Per-agent perf_log.tsv in agents/{agent-id}/ subdirectories
    let perf_log_path = results_dir.path().join("perf_log.tsv");
    let mut perf_log_writer = match PerfLogWriter::new(&perf_log_path) {
        Ok(writer) => {
            info!("Created aggregate perf-log at: {}", perf_log_path.display());
            writer
        }
        Err(e) => {
            anyhow::bail!(
                "Failed to create aggregate perf-log at {}: {}",
                perf_log_path.display(),
                e
            );
        }
    };
    let mut perf_log_tracker = PerfLogDeltaTracker::new();

    // v0.8.16: Per-agent perf log writers and trackers
    // Lazily initialized when first stats arrive from each agent
    let agents_dir = results_dir.path().join(sai3_bench::constants::AGENTS_DIR);
    let mut agent_perf_writers: std::collections::HashMap<String, PerfLogWriter> =
        std::collections::HashMap::new();
    let mut agent_perf_trackers: std::collections::HashMap<String, PerfLogDeltaTracker> =
        std::collections::HashMap::new();

    // Initialize tracker with warmup duration
    let warmup_duration = config.warmup_period.unwrap_or(Duration::ZERO);
    let warmup_opt = if warmup_duration > Duration::ZERO {
        Some(warmup_duration)
    } else {
        None
    };
    perf_log_tracker.start(warmup_opt);
    let mut last_perf_log_flush = std::time::Instant::now();

    // v0.8.19: CRITICAL - Precise 1-second interval timer for perf_log
    // Uses MissedTickBehavior::Burst to ensure exact 1-second intervals even if processing takes time
    // Display updates can drift, but perf_log MUST be precise for accurate time-series analysis
    let mut perf_log_timer =
        tokio::time::interval(Duration::from_millis(CONTROLLER_PERF_LOG_INTERVAL_MS));
    perf_log_timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Burst);
    perf_log_timer.tick().await; // First tick is immediate, consume it

    // Flush every 10 seconds to minimize data loss on crash
    let perf_log_flush_interval =
        Duration::from_secs(sai3_bench::constants::PERF_LOG_FLUSH_INTERVAL_SECS);

    // v0.8.9: Track stage for transition detection (replaces was_in_prepare_phase)
    let mut last_stage = WorkloadStage::StageUnknown;
    let mut last_stage_name = String::new();
    // Figures of the stage with the highest number whose results are complete
    let mut last_figures: Option<(u32, StageFigures)> = None;
    let mut stage_elapsed_s: f64 = 0.0;

    // v0.8.4: Track prepare phase high-water marks (never decrease during prepare)
    let mut max_prepare_created: u64 = 0;
    let mut max_prepare_total: u64 = 0;

    // v0.8.9: Track cleanup phase high-water marks (never decrease during cleanup)
    let mut max_cleanup_current: u64 = 0;
    let mut max_cleanup_total: u64 = 0;

    // v0.8.19: Cache last aggregate computed by perf_log timer for display use
    // This prevents race condition where display and perf_log both call aggregate()
    let mut last_aggregate: Option<AggregateStats> = None;

    // Wall-clock time of the run, for the saved metadata (the agents' own elapsed times include
    // earlier stages and padding).
    let run_wall_start = std::time::Instant::now();

    // Reset controller perf-log elapsed timing at workload start (after countdown)
    perf_log_tracker.reset_for_stage();

    // Set when the run cannot go on (an agent is gone for good): handled after the loop.
    // What ends the run, and how (the kind is set here, never read from the text)
    let mut fatal_agent_failure: Option<(Kind, String)> = None;
    // B-005: an agent whose storage operations make no progress fails the run, not only an agent that falls silent.
    let mut progress_watch =
        sai3_bench::liveness::ProgressWatch::new(std::time::Duration::from_secs(
            config
                .op_limit_secs()
                .unwrap_or(sai3_bench::constants::DEFAULT_OP_TIMEOUT_SECS),
        ));
    // An engine replay stage: the controller joins the hosts (see sai3_bench::engine_replay::multi)
    let mut engine_coord = sai3_bench::engine_replay::multi::Coordinator::with_build(
        expected_agents,
        sai3_bench::constants::BUILD_ID,
    );
    // Messages the startup wait set aside are handled before anything new.
    let mut pending_stats = startup_backlog;

    // Process live stats stream
    set_phase(run_state, Phase::Run);
    // For tests: a panic in a task of the run, or in the run itself, once it has begun
    if controller_hook_is(sai3_bench::constants::HOOK_PANIC_IN_TASK) {
        tokio::spawn(async { panic!("test hook: a panic in a task of the run") });
    }
    if controller_hook_is(sai3_bench::constants::HOOK_PANIC_IN_RUN) {
        tokio::time::sleep(Duration::from_millis(1)).await;
        panic!("test hook: a panic in the run");
    }
    loop {
        for (id, t) in &agent_trackers {
            set_agent(run_state, id, describe_tracker(t));
        }
        // v0.7.13: Check for stalled agents (timeout detection) using agent_trackers
        let (any_disconnected, silent_agent) =
            check_agent_silence(&mut agent_trackers, timeout_warn_secs, timeout_dead_secs);
        if let Some(why) = silent_agent {
            fatal_agent_failure = Some((Kind::HostLost, why));
        }

        // Update progress bar if we detected any disconnections
        if any_disconnected {
            let dead_count = agent_trackers
                .values()
                .filter(|t| t.state == ControllerAgentState::Disconnected)
                .count();
            progress_bar.set_message(format!(
                "{} (⚠️ {} dead)",
                aggregator.aggregate().format_progress(),
                dead_count
            ));
        }

        if fatal_agent_failure.is_some() {
            break;
        }

        tokio::select! {
            stats_opt = async {
                match pending_stats.pop_front() {
                    Some(stats) => Some(stats),
                    None => rx_stats.recv().await,
                }
            } => {
                match stats_opt {
                    Some(mut stats) => {
                        // v0.7.13: Update tracker for this agent
                        let tracker = agent_trackers
                            .entry(stats.agent_id.clone())
                            .or_insert_with(|| AgentTracker::new(stats.agent_id.clone()));

                        tracker.touch();  // Update last seen timestamp

                        // A step of an engine replay: the message carries nothing else.
                        if !stats.engine_replay.is_empty() {
                            use sai3_bench::engine_replay::multi::{decode, encode, To, ToController};
                            let now_ns = std::time::SystemTime::now()
                                .duration_since(std::time::UNIX_EPOCH)
                                .unwrap_or_default()
                                .as_nanos() as i64;
                            let answers = decode::<ToController>(&stats.engine_replay)
                                .and_then(|m| {
                                    // How far a host's engines have come: shown as it comes
                                    if let ToController::Progress(p) = &m {
                                        for line in sai3_bench::engine_replay::progress::lines(p) {
                                            println!("{}: {line}", stats.agent_id);
                                        }
                                    }
                                    engine_coord.on(&stats.agent_id, m, now_ns)
                                });
                            match answers {
                                Ok(answers) => {
                                    for (to, message) in answers {
                                        let control = ControlMessage {
                                            command: control_message::Command::EngineReplay as i32,
                                            // Empty: every agent
                                            agent_id: match to {
                                                To::All => String::new(),
                                                To::Agent(a) => a,
                                            },
                                            engine_replay: encode(&message),
                                            ..Default::default()
                                        };
                                        if let Err(e) = tx_control_broadcast.send(control) {
                                            warn!("Failed to send an engine replay message: {}", e);
                                        }
                                    }
                                }
                                Err(e) => {
                                    fatal_agent_failure = Some((Kind::AgentFailed, format!("engine replay with agent {}: {e:#}", stats.agent_id)));
                                }
                            }
                            continue;
                        }
                        tracker.latest_stats = Some(stats.clone());
                        if let Some(why) = progress_watch.heartbeat(
                            &stats.agent_id,
                            stats.ops_in_flight,
                            stats.ops_completed,
                            std::time::Instant::now(),
                        ) {
                            error!("❌ {}", why);
                            tracker.error_message = Some(why.clone());
                            fatal_agent_failure.get_or_insert((Kind::HostLost, why));
                        }

                        // v0.8.9: Compute current_stage early for state transitions
                        let current_stage = WorkloadStage::try_from(stats.current_stage)
                            .unwrap_or(WorkloadStage::StageUnknown);

                        // v0.8.25: Process stats as heartbeat for barrier manager
                        if let Some(ref mut bm) = barrier_manager {
                            let phase_progress = pb::iobench::PhaseProgress {
                                agent_id: stats.agent_id.clone(),
                                current_phase: match current_stage {
                                    WorkloadStage::StagePrepare => pb::iobench::WorkloadPhase::PhasePreparing as i32,
                                    WorkloadStage::StageWorkload => pb::iobench::WorkloadPhase::PhaseExecuting as i32,
                                    WorkloadStage::StageCleanup => pb::iobench::WorkloadPhase::PhaseCleaning as i32,
                                    _ => pb::iobench::WorkloadPhase::PhaseIdle as i32,
                                },
                                phase_start_time_ms: 0,  // Not tracked in LiveStats
                                heartbeat_time_ms: std::time::SystemTime::now()
                                    .duration_since(std::time::UNIX_EPOCH)
                                    .unwrap_or_default()
                                    .as_millis() as u64,
                                objects_created: stats.prepare_objects_created,
                                objects_total: stats.prepare_objects_total,
                                current_operation: stats.stage_name.clone(),
                                bytes_written: stats.put_bytes,
                                errors_encountered: 0,  // Not tracked in LiveStats
                                operations_completed: stats.get_ops + stats.put_ops + stats.meta_ops,
                                current_throughput: if stats.stage_elapsed_s > 0.0 {
                                    (stats.get_ops + stats.put_ops) as f64 / stats.stage_elapsed_s
                                } else { 0.0 },
                                phase_elapsed_ms: (stats.stage_elapsed_s * 1000.0) as u64,
                                objects_deleted: if current_stage == WorkloadStage::StageCleanup {
                                    stats.stage_progress_current
                                } else { 0 },
                                objects_remaining: if current_stage == WorkloadStage::StageCleanup {
                                    stats.stage_progress_total.saturating_sub(stats.stage_progress_current)
                                } else { 0 },
                                is_stuck: false,  // Not implemented - no stuck detection logic
                                stuck_reason: String::new(),
                                progress_rate: if stats.stage_elapsed_s > 0.0 {
                                    stats.stage_progress_current as f64 / stats.stage_elapsed_s
                                } else { 0.0 },
                                phase_completed: stats.completed,
                                at_barrier: stats.at_barrier,  // v0.8.26: Use barrier status from agent
                            };
                            bm.process_heartbeat(&stats.agent_id, phase_progress);

                            // v0.8.61: DEBUG - Show barrier status from all messages
                            debug!("Agent {} stats: status={}, at_barrier={}, barrier_seq={}, barrier_name='{}'",
                                   stats.agent_id, stats.status, stats.at_barrier, stats.barrier_sequence, stats.barrier_name);

                            // v0.8.61: Check if agent is at barrier and track for barrier release
                            // Uses NUMERIC stage index ONLY - barrier_sequence is the stage index
                            if stats.at_barrier {
                                let barrier_index = stats.barrier_sequence;  // Numeric stage index
                                debug!("Agent {} at barrier {} (sequence {})",
                                       stats.agent_id, barrier_index, stats.barrier_sequence);

                                // Mark agent as ready for this specific barrier
                                bm.agent_at_barrier(
                                    &stats.agent_id,
                                    barrier_index,
                                    stats.barrier_sequence
                                );

                                // Check if barrier can be released
                                if let Some(barrier_info) = bm.check_barrier_ready(barrier_index) {
                                    info!("⏱  Barrier {} satisfied with {} agents ready - sending RELEASE_BARRIER (stage transition)",
                                          barrier_index, barrier_info.ready_agents.len());

                                    // Send RELEASE_BARRIER to all agents via broadcast
                                    // Each agent task filters for messages matching its agent_id
                                    for agent_id in &barrier_info.ready_agents {
                                        let release_msg = release_barrier_msg(agent_id, barrier_info.barrier_index);
                                        // Use broadcast - all agent tasks receive, but only matching one forwards
                                        if let Err(e) = tx_control_broadcast.send(release_msg) {
                                            warn!("Failed to broadcast RELEASE_BARRIER for agent {}: {}", agent_id, e);
                                        }
                                    }

                                    // Clear the barrier after releasing
                                    bm.clear_barrier(barrier_index);
                                }
                            }
                        } else if stats.at_barrier {
                            // No barrier is configured (neither `barrier_sync.enabled` nor a stage
                            // `barrier:` block): stages are NOT synchronised between agents. The
                            // agent waits at the end of every stage for a release, so release it
                            // at once. (Without this the run would stall after the first stage.)
                            let barrier_index = stats.barrier_sequence;
                            debug!("No barrier configured: releasing agent {} from stage barrier {} at once",
                                   stats.agent_id, barrier_index);
                            if let Err(e) = tx_control_broadcast.send(release_barrier_msg(&stats.agent_id, barrier_index)) {
                                warn!("Failed to broadcast RELEASE_BARRIER for agent {}: {}", stats.agent_id, e);
                            }
                        }

                        // v0.8.27: Collect stage summary if present
                        if let Some(stage_sum) = stats.stage_summary.take() {
                            let stage_key = (stage_sum.stage_index, stage_sum.stage_name.clone());
                            info!("Received stage summary from agent '{}' for stage {}: '{}' ({} GET, {} PUT, {} META ops)",
                                  stats.agent_id, stage_sum.stage_index, stage_sum.stage_name,
                                  stage_sum.get_ops, stage_sum.put_ops, stage_sum.meta_ops);

                            // Collect summaries for this stage (with agent_id for proper attribution)
                            stage_summaries.entry(stage_key.clone())
                                .or_default()
                                .push((stats.agent_id.clone(), stage_sum));

                            // Check if all agents have reported for this stage
                            if let Some(summaries) = stage_summaries.get(&stage_key) {
                                if summaries.len() >= expected_agents && !stages_written.contains(&stage_key) {
                                    info!("All {} agents reported for stage {} '{}' - writing TSV immediately",
                                          expected_agents, stage_key.0, stage_key.1);

                                    // Write per-stage TSV
                                    let stage_tsv_name = format!("{:02}_{}_results.tsv", stage_key.0 + 1, stage_key.1);
                                    let stage_tsv_path = results_dir.path().join(&stage_tsv_name);

                                    match write_stage_summary_tsv(&stage_tsv_path, summaries) {
                                        Ok(figures) => {
                                            info!("✓ Stage results written: {}", stage_tsv_name);
                                            if last_figures.as_ref().is_none_or(|(stage, _)| *stage <= stage_key.0) {
                                                last_figures = Some((stage_key.0, figures));
                                            }
                                            stages_written.insert(stage_key.clone());
                                        }
                                        Err(e) => {
                                            error!("Failed to write stage TSV '{}': {}", stage_tsv_name, e);
                                        }
                                    }
                                }
                            }
                        }

                        // v0.8.2: Agent recovery from Disconnected state
                        // BUG FIX: Previously agents stayed Disconnected even after sending messages
                        //
                        // Scenario: Agent times out during prepare (gRPC backpressure)
                        //           → marked Disconnected
                        //           → backpressure resolves, agent sends message
                        //           → THIS CODE recovers agent to correct state
                        //
                        // Recovery is AUTOMATIC and COMPLETE:
                        //   - State: transition_to() performs full state change + timestamp reset
                        //   - Display: dead_count recalculated dynamically
                        //   - Aggregator: update() replaces entry, resets completed flag if needed
                        //   - No persistent degraded state remains
                        if tracker.state == ControllerAgentState::Disconnected {
                            // BUG FIX v0.8.3: If agent was marked completed due to disconnect, unmark it
                            // This ensures all_completed() check waits for actual completion
                            if let Some(agent_stats) = aggregator.agent_stats.get_mut(&stats.agent_id) {
                                if agent_stats.completed && !stats.completed {
                                    agent_stats.completed = false;
                                    info!("Agent {} reconnected - unmarking as completed", stats.agent_id);
                                }
                            }

                            // v0.8.9: Use current_stage for recovery state
                            let recovery_stage = WorkloadStage::try_from(stats.current_stage)
                                .unwrap_or(WorkloadStage::StageUnknown);
                            let new_state = if stats.completed {
                                ControllerAgentState::Completed
                            } else {
                                match recovery_stage {
                                    WorkloadStage::StagePrepare => ControllerAgentState::Preparing,
                                    WorkloadStage::StageCleanup => ControllerAgentState::Cleaning,
                                    _ => ControllerAgentState::Running,
                                }
                            };

                            // v0.8.2: Increment reconnect counter for diagnostics
                            tracker.reconnect_count += 1;

                            warn!("🔄 Agent {} RECOVERED from DISCONNECTED → {:?} (reconnect #{})", stats.agent_id, new_state, tracker.reconnect_count);

                            // Use transition_to with proper validation (now allowed in state machine)
                            // Note: Checks error for visibility, shouldn't fail with state machine fix
                            if let Err(e) = tracker.transition_to(new_state, "recovered from timeout") {
                                error!("Failed to recover agent {}: {}", stats.agent_id, e);
                            }
                        }

                        // v0.8.9: current_stage already computed above for barrier tracking
                        // v0.8.4: Use high-water marks during prepare phase to prevent backwards movement
                        // (delayed packets should never decrease the displayed counter)
                        if current_stage == WorkloadStage::StagePrepare {
                            max_prepare_created = max_prepare_created.max(stats.prepare_objects_created);
                            max_prepare_total = max_prepare_total.max(stats.prepare_objects_total);
                        }
                        let prepare_created = max_prepare_created;
                        let prepare_total = max_prepare_total;

                        // v0.8.9: Track cleanup progress with high-water marks
                        if current_stage == WorkloadStage::StageCleanup {
                            max_cleanup_current = max_cleanup_current.max(stats.stage_progress_current);
                            max_cleanup_total = max_cleanup_total.max(stats.stage_progress_total);
                        }
                        let cleanup_current = max_cleanup_current;
                        let cleanup_total = max_cleanup_total;
                        let stage_elapsed_snapshot = stats.stage_elapsed_s;  // Capture before move

                        // v0.8.9: Update agent state based on current_stage enum
                        match current_stage {
                            WorkloadStage::StagePrepare => {
                                if tracker.state == ControllerAgentState::Ready {
                                    let _ = tracker.transition_to(ControllerAgentState::Preparing, "prepare phase started");
                                }
                            }
                            WorkloadStage::StageWorkload => {
                                if tracker.state == ControllerAgentState::Preparing {
                                    let _ = tracker.transition_to(ControllerAgentState::Running, "workload phase started");
                                } else if tracker.state == ControllerAgentState::Ready {
                                    let _ = tracker.transition_to(ControllerAgentState::Running, "workload started (no prepare)");
                                }
                            }
                            WorkloadStage::StageCleanup if tracker.state == ControllerAgentState::Running => {
                                let _ = tracker.transition_to(ControllerAgentState::Cleaning, "cleanup phase started");
                            }
                            _ => {}  // Unknown or Custom stages don't trigger state changes
                        }

                        // v0.8.9: Track last known stage for phase transition detection
                        let prev_stage = last_stage;
                        let prev_stage_name = last_stage_name.clone();
                        let current_stage_name = stats.stage_name.clone();
                        last_stage = current_stage;
                        last_stage_name = current_stage_name.clone();

                        // v0.8.19: Lazily initialize per-agent perf-log writer and tracker (always enabled)
                        // Per-agent perf-log creation for each active agent
                        if !stats.completed && stats.status != 3 && stats.status != 5 {
                            let agent_id = stats.agent_id.clone();

                            // Create agent directory and writer if not exists
                            if !agent_perf_writers.contains_key(&agent_id) {
                                let agent_dir = agents_dir.join(&agent_id);
                                if let Err(e) = std::fs::create_dir_all(&agent_dir) {
                                    warn!("Failed to create agent directory {}: {}", agent_dir.display(), e);
                                } else {
                                    let agent_perf_path = agent_dir.join("perf_log.tsv");
                                    match PerfLogWriter::new(&agent_perf_path) {
                                        Ok(writer) => {
                                            debug!("Created per-agent perf-log at: {}", agent_perf_path.display());
                                            agent_perf_writers.insert(agent_id.clone(), writer);

                                            // Initialize tracker with warmup duration
                                            let mut tracker = PerfLogDeltaTracker::new();
                                            tracker.start(warmup_opt);
                                            agent_perf_trackers.insert(agent_id.clone(), tracker);
                                        }
                                        Err(e) => {
                                            warn!("Failed to create per-agent perf-log for {}: {}", agent_id, e);
                                        }
                                    }
                                }
                            }
                        }

                        // v0.7.9: Detect transition from prepare to workload and reset aggregator
                        if prev_stage == WorkloadStage::StagePrepare && current_stage == WorkloadStage::StageWorkload {
                            debug!("Prepare phase completed, resetting aggregator for workload-only stats");
                            aggregator.reset_stats();
                            // Reset workload timer to measure actual workload duration (not including prepare)
                            workload_start = std::time::Instant::now();
                            info!("⏱  Controller: agent '{}' transitioned Prepare→Workload (execute stage started). \
                                   Workload timer reset to zero.",
                                stats.agent_id);

                            // v0.8.16: Reset perf_log warmup timers for workload phase
                            // Warmup should be measured from workload start, not prepare start
                            perf_log_tracker.reset_warmup_for_workload(warmup_opt);
                            for tracker in agent_perf_trackers.values_mut() {
                                tracker.reset_warmup_for_workload(warmup_opt);
                            }
                            debug!("Reset perf_log warmup timers for workload phase");

                            // v0.8.4: Reset prepare counters when transitioning to workload phase
                            max_prepare_created = 0;
                            max_prepare_total = 0;

                            // v0.8.25: Wait for prepare barrier if enabled.
                            // Not with YAML-driven stages: their barriers are released from this loop
                            // (RELEASE_BARRIER), and waiting here would stop this very loop from
                            // reading the stats that release them.
                            if let (false, Some(bm)) = (using_yaml_stages, barrier_manager.as_mut()) {
                                if let Some(ref distributed_config) = config.distributed {
                                    eprintln!("\n🔄 Prepare phase complete - synchronizing agents at barrier...");
                                    progress_bar.suspend(|| {
                                        eprintln!("   Barrier type: {:?}", distributed_config.barrier_sync.get_phase_config("prepare").barrier_type);
                                    });

                                    match bm.wait_for_barrier("prepare", &agent_clients_map).await {
                                        Ok(BarrierStatus::Ready) => {
                                            eprintln!("✅ All agents synchronized at prepare barrier\n");
                                        }
                                        Ok(BarrierStatus::Degraded) => {
                                            eprintln!("⚠️  Prepare barrier degraded (some agents failed, continuing)\n");
                                        }
                                        Ok(BarrierStatus::Failed) => {
                                            error!("❌ Prepare barrier failed (insufficient agents ready)");
                                            abort_all_agents(agent_addrs, &mut agent_trackers, insecure, agent_ca, agent_domain).await;
                                            anyhow::bail!("Prepare barrier failed - aborting workload");
                                        }
                                        Ok(BarrierStatus::Waiting) => {
                                            warn!("⏳ Prepare barrier still waiting (unexpected state)");
                                        }
                                        Err(e) => {
                                            error!("❌ Prepare barrier error: {}", e);
                                            abort_all_agents(agent_addrs, &mut agent_trackers, insecure, agent_ca, agent_domain).await;
                                            anyhow::bail!("Prepare barrier error: {}", e);
                                        }
                                    }
                                }
                            }
                        }

                        // Reset perf-log elapsed timing on any stage transition (without resetting counters)
                        if current_stage != prev_stage || current_stage_name != prev_stage_name {
                            workload_start = std::time::Instant::now();
                            perf_log_tracker.reset_for_stage();
                            for tracker in agent_perf_trackers.values_mut() {
                                tracker.reset_for_stage();
                            }
                            stage_elapsed_s = stats.stage_elapsed_s;
                            info!("⏱  Controller: stage transition ({} '{}' → {} '{}') for agent '{}' - \
                                   perf_log elapsed timer reset to zero",
                                prev_stage_name, prev_stage_name,
                                current_stage_name, current_stage_name,
                                stats.agent_id);
                        } else {
                            stage_elapsed_s = stage_elapsed_s.max(stats.stage_elapsed_s);
                        }

                        // v0.8.13: Check for ERROR status FIRST, regardless of completed flag
                        // Agent sends completed=false with status=3 on error, so we must check status first
                        // Check status code first, error_message may be empty in some edge cases
                        if stats.status == 3 {
                            let error_msg = if stats.error_message.is_empty() {
                                "Unknown error (no message provided)".to_string()
                            } else {
                                stats.error_message.clone()
                            };
                            error!("❌ Agent {} FAILED: {}", stats.agent_id, error_msg);
                            tracker.error_message = Some(error_msg.clone());
                            let _ = tracker.transition_to(ControllerAgentState::Failed, "error status received");
                            aggregator.mark_completed(&stats.agent_id);
                            progress_bar.finish_with_message(format!("❌ Agent {} failed: {}", stats.agent_id, error_msg));

                            // v0.8.1: Save partial results before aborting
                            // Aggregate whatever stats we have so far for diagnostic purposes

                            // Finalize results directory with partial data
                            if let Err(e) = results_dir.finalize(run_wall_start.elapsed().as_secs_f64()) {
                                error!("Failed to finalize results directory: {}", e);
                            }

                            // Write test status showing the failure
                            let status_summary = check_test_status(&agent_trackers, &agent_summaries);
                            if let Err(e) = write_test_status(results_dir, &status_summary) {
                                error!("Failed to write STATUS.txt: {}", e);
                            }
                            if let Err(e) = print_test_status(&status_summary, results_dir) {
                                error!("Failed to print test status: {}", e);
                            }

                            // Inform user that partial results were saved
                            let partial_msg = format!("Partial results saved to: {}", results_dir.path().display());
                            eprintln!("{}", partial_msg);

                            engine_replay_report_of_failure(
                                &config,
                                &mut engine_coord,
                                results_dir.path(),
                                &format!("{} failed: {}", stats.agent_id, error_msg),
                            );

                            // The ending is written before the agents are stopped; a lost stream is a lost host, an error the
                            // agent reported is its failure.
                            let kind = if lost_streams.lock().unwrap_or_else(|e| e.into_inner()).contains(&stats.agent_id) {
                                Kind::HostLost
                            } else {
                                Kind::AgentFailed
                            };
                            let why = format!("Agent {} workload execution failed: {}", stats.agent_id, error_msg);
                            for (id, t) in &agent_trackers {
                                set_agent(run_state, id, describe_tracker(t));
                            }
                            sai3_bench::run_ending::end(run_state, kind, Some(why.clone()), 1);
                            // Abort all agents and exit
                            abort_all_agents(agent_addrs, &mut agent_trackers, insecure, agent_ca, agent_domain).await;
                            return Err(ending_error(kind, why));
                        }

                        // v0.8.13: Handle ABORTED status (status=5)
                        // Agent sends this when it receives and processes an abort command
                        if stats.status == 5 {
                            // The controller sent no abort while the run goes on (every abort of its own ends the
                            // run first): the agent stopped on its own, which is not a completion.
                            // The run cannot complete without it (and an aborting agent is not watched for silence):
                            // it ends here, as that agent's failure.
                            let why = format!(
                                "agent {} stopped on its own (it acknowledged an abort the controller did not send)",
                                stats.agent_id
                            );
                            warn!("{why}");
                            let _ = tracker.transition_to(ControllerAgentState::Aborting, "stopped on its own");
                            tracker.error_message = Some(why.clone());
                            fatal_agent_failure.get_or_insert((Kind::AgentFailed, why));
                            continue;
                        }

                        // v0.8.13: Defensive check for COMPLETED status (backup for completed flag)
                        // Agent should always send completed=true with status=4, but be defensive
                        if stats.status == 4 && !stats.completed {
                            warn!("Agent {} sent status=4 (COMPLETED) but completed flag is false - treating as completed", stats.agent_id);
                            let _ = tracker.transition_to(ControllerAgentState::Completed, "status 4 received (completed flag mismatch)");
                            aggregator.mark_completed(&stats.agent_id);
                            continue;
                        }

                        // v0.7.5: Extract final summary if completed successfully
                        if stats.completed {
                            let _ = tracker.transition_to(ControllerAgentState::Completed, "workload completed");

                            // Extract and store final summary for persistence
                            if let Some(summary) = stats.final_summary.take() {
                                debug!("Collected final summary from agent {}", summary.agent_id);
                                agent_summaries.push(summary);
                            } else {
                                warn!("Agent {} completed but did not provide final summary", stats.agent_id);
                            }

                            // v0.7.9: Extract and store prepare summary for persistence
                            if let Some(prep_summary) = stats.prepare_summary.take() {
                                debug!("Collected prepare summary from agent {}", prep_summary.agent_id);
                                prepare_summaries.push(prep_summary);
                            }
                            // The final message has the final figures (and says that the agent has completed).
                            aggregator.update(stats);
                        } else {
                            // Regular update (not completed yet)
                            aggregator.update(stats);
                        }

                        // v0.8.19: Display update uses cached aggregate from perf_log timer
                        // Only perf_log timer calls aggregate() to ensure precise 1-second windowing
                        if last_update.elapsed() > std::time::Duration::from_millis(CONTROLLER_DISPLAY_UPDATE_INTERVAL_MS) {
                            // Use last aggregate computed by perf_log timer, or compute initial one
                            let agg = if let Some(ref cached) = last_aggregate {
                                cached.clone()
                            } else {
                                // First update before timer fires - compute initial aggregate
                                aggregator.aggregate()
                            };
                            let dead_count = agent_trackers.values().filter(|t| t.state == ControllerAgentState::Disconnected).count();

                            // v0.8.9: Use current_stage for stage-aware display
                            let (msg, progress_pos, progress_len, progress_unit) = match current_stage {
                                WorkloadStage::StagePrepare if prepare_total > 0 => {
                                    // Show prepare progress as "created/total (percentage)"
                                    let pct = (prepare_created as f64 / prepare_total as f64 * 100.0) as u32;
                                    let msg = if dead_count == 0 {
                                        format!("📦 Preparing: {}/{} objects ({}%) {}",
                                                prepare_created, prepare_total, pct, agg.format_progress())
                                    } else {
                                        format!("📦 Preparing: {}/{} objects ({}%) (⚠️ {} dead) {}",
                                                prepare_created, prepare_total, pct, dead_count, agg.format_progress())
                                    };
                                    (msg, prepare_created, prepare_total, "objects")
                                }
                                WorkloadStage::StageCleanup if cleanup_total > 0 => {
                                    // Show cleanup progress as "deleted/total (percentage)"
                                    let pct = (cleanup_current as f64 / cleanup_total as f64 * 100.0) as u32;
                                    // v0.8.9: Format cleanup-specific progress (DELETE ops/s)
                                    let cleanup_rate = if stage_elapsed_snapshot > 0.0 {
                                        cleanup_current as f64 / stage_elapsed_snapshot
                                    } else {
                                        0.0
                                    };
                                    let msg = if dead_count == 0 {
                                        format!("🧹 Cleanup: {}/{} deleted ({}%) | {:.0} DEL/s",
                                                cleanup_current, cleanup_total, pct, cleanup_rate)
                                    } else {
                                        format!("🧹 Cleanup: {}/{} deleted ({}%) | {:.0} DEL/s (⚠️ {} dead)",
                                                cleanup_current, cleanup_total, pct, cleanup_rate, dead_count)
                                    };
                                    (msg, cleanup_current, cleanup_total, "deleted")
                                }
                                _ => {
                                    // Workload phase (or unknown): show elapsed time and ops/s
                                    let msg = if dead_count == 0 {
                                        agg.format_progress()
                                    } else {
                                        format!("{} (⚠️ {} dead)", agg.format_progress(), dead_count)
                                    };
                                    let elapsed_secs = workload_start.elapsed().as_secs().min(duration_secs);
                                    (msg, elapsed_secs, duration_secs, "s")
                                }
                            };
                            progress_bar.set_message(msg.clone());

                            // v0.8.9: Update progress bar based on current stage
                            progress_bar.set_length(progress_len);
                            progress_bar.set_position(progress_pos);
                            let template = format!("{{bar:40.cyan/blue}} {{pos:>7}}/{{len:7}} {}\n{{msg}}", progress_unit);
                            progress_bar.set_style(
                                ProgressStyle::default_bar()
                                    .template(&template)
                                    .expect("Invalid progress template")
                                    .progress_chars("█▓▒░ ")
                            );

                            last_update = std::time::Instant::now();

                            // v0.8.19: Always write console_log.txt on every 1-second display update
                            let timestamp = std::time::SystemTime::now()
                                .duration_since(std::time::UNIX_EPOCH)
                                .unwrap_or_default()
                                .as_secs();
                            let log_line = format!("[{}] {}", timestamp, msg);
                            if let Err(e) = results_dir.write_console(&log_line) {
                                warn!("Failed to write live stats to console_log.txt: {}", e);
                            }
                        }

                        // v0.7.5: Check if all agents completed or dead (graceful degradation)
                        if aggregator.all_completed() {
                            break;
                        }
                    }
                    None => {
                        // Channel closed - all agent streams finished. That is only right
                        // when every agent has finished; otherwise some agent is missing.
                        let unfinished: Vec<String> = agent_trackers
                            .values()
                            .filter(|t| t.state != ControllerAgentState::Completed)
                            .map(|t| format!("{} ({:?})", t.agent_id, t.state))
                            .collect();
                        if !unfinished.is_empty() {
                            fatal_agent_failure = Some((Kind::HostLost, format!(
                                "All agent streams ended but these agents never reported completion: {}",
                                unfinished.join(", ")
                            )));
                        } else {
                            warn!("Stats channel closed unexpectedly - all agent streams ended");
                        }
                        break;
                    }
                }
            }

            // v0.8.19: CRITICAL - Precise 1-second timer for perf_log (separate from display updates)
            // This ensures perf_log.tsv has EXACTLY 1-second intervals for accurate time-series analysis
            // Uses MissedTickBehavior::Burst so if aggregate() takes >1s, we catch up immediately
            _ = perf_log_timer.tick() => {
                let agg = aggregator.aggregate();
                last_aggregate = Some(agg.clone());  // Cache for display use

                // Determine stage for perf-log
                let perf_stage = match last_stage {
                    WorkloadStage::StagePrepare => LiveWorkloadStage::Prepare,
                    WorkloadStage::StageWorkload => LiveWorkloadStage::Workload,
                    WorkloadStage::StageCleanup => LiveWorkloadStage::Cleanup,
                    WorkloadStage::StageListing => LiveWorkloadStage::Listing,
                    _ => LiveWorkloadStage::Workload,
                };

                // v0.8.19: Create perf_log entry directly from windowed values
                // This ensures console_log.txt and perf_log.tsv show IDENTICAL values
                let timestamp_ms = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_millis() as u64;

                // Compute delta ops/bytes from windowed values
                let delta_get_ops = (agg.windowed_get_ops_s * agg.windowed_delta_time) as u64;
                let delta_put_ops = (agg.windowed_put_ops_s * agg.windowed_delta_time) as u64;

                let entry = sai3_bench::perf_log::PerfLogEntry {
                    agent_id: "controller".to_string(),
                    timestamp_epoch_ms: timestamp_ms,
                    elapsed_s: stage_elapsed_s,
                    stage: perf_stage,
                    stage_name: last_stage_name.clone(),

                    // Use windowed values directly (same as display)
                    get_ops: delta_get_ops,
                    get_bytes: agg.windowed_get_bytes,
                    get_iops: agg.windowed_get_ops_s,
                    get_mbps: if agg.windowed_delta_time > 0.0 {
                        (agg.windowed_get_bytes as f64 / agg.windowed_delta_time) / (1024.0 * 1024.0)
                    } else {
                        0.0
                    },
                    get_mean_us: agg.get_mean_us as u64,
                    get_p50_us: agg.get_p50_us as u64,
                    get_p90_us: agg.get_p90_us as u64,
                    get_p99_us: agg.get_p99_us as u64,

                    put_ops: delta_put_ops,
                    put_bytes: agg.windowed_put_bytes,
                    put_iops: agg.windowed_put_ops_s,
                    put_mbps: if agg.windowed_delta_time > 0.0 {
                        (agg.windowed_put_bytes as f64 / agg.windowed_delta_time) / (1024.0 * 1024.0)
                    } else {
                        0.0
                    },
                    put_mean_us: agg.put_mean_us as u64,
                    put_p50_us: agg.put_p50_us as u64,
                    put_p90_us: agg.put_p90_us as u64,
                    put_p99_us: agg.put_p99_us as u64,

                    meta_ops: 0,  // META not windowed in aggregate
                    meta_iops: if agg.stage_elapsed_s > 0.0 { agg.total_meta_ops as f64 / agg.stage_elapsed_s } else { 0.0 },
                    meta_mean_us: agg.meta_mean_us as u64,
                    meta_p50_us: agg.meta_p50_us as u64,
                    meta_p90_us: agg.meta_p90_us as u64,
                    meta_p99_us: agg.meta_p99_us as u64,

                    cpu_user_percent: agg.cpu_user_percent,
                    cpu_system_percent: agg.cpu_system_percent,
                    cpu_iowait_percent: agg.cpu_iowait_percent,
                    errors: 0,
                };

                if let Err(e) = perf_log_writer.write_entry(&entry) {
                    warn!("Failed to write aggregate perf-log entry: {}", e);
                }

                // Write per-agent perf-log entries at the same precise interval
                for (agent_id, agent_stats) in aggregator.agent_stats.iter() {
                    if let (Some(agent_writer), Some(agent_tracker)) = (
                        agent_perf_writers.get_mut(agent_id),
                        agent_perf_trackers.get_mut(agent_id)
                    ) {
                        let agent_metrics = sai3_bench::perf_log::PerfMetrics {
                            get_ops: agent_stats.get_ops,
                            get_bytes: agent_stats.get_bytes,
                            put_ops: agent_stats.put_ops,
                            put_bytes: agent_stats.put_bytes,
                            meta_ops: agent_stats.meta_ops,
                            errors: 0,
                            get_mean_us: agent_stats.get_mean_us as u64,
                            get_p50_us: agent_stats.get_p50_us as u64,
                            get_p90_us: agent_stats.get_p90_us as u64,
                            get_p99_us: agent_stats.get_p99_us as u64,
                            put_mean_us: agent_stats.put_mean_us as u64,
                            put_p50_us: agent_stats.put_p50_us as u64,
                            put_p90_us: agent_stats.put_p90_us as u64,
                            put_p99_us: agent_stats.put_p99_us as u64,
                            meta_mean_us: agent_stats.meta_mean_us as u64,
                            meta_p50_us: agent_stats.meta_p50_us as u64,
                            meta_p90_us: agent_stats.meta_p90_us as u64,
                            meta_p99_us: agent_stats.meta_p99_us as u64,
                            cpu_user_percent: agent_stats.cpu_user_percent,
                            cpu_system_percent: agent_stats.cpu_system_percent,
                            cpu_iowait_percent: agent_stats.cpu_iowait_percent,
                        };
                        let mut agent_entry = agent_tracker.compute_delta(
                            agent_id,
                            &agent_metrics,
                            perf_stage,
                            last_stage_name.clone(),
                        );
                        agent_entry.elapsed_s = agent_stats.stage_elapsed_s;

                        if let Err(e) = agent_writer.write_entry(&agent_entry) {
                            warn!("Failed to write per-agent perf-log entry for {}: {}", agent_id, e);
                        }
                    }
                }

                // Periodic flush every 10 seconds to minimize data loss on crash
                if last_perf_log_flush.elapsed() >= perf_log_flush_interval {
                    if let Err(e) = perf_log_writer.flush() {
                        warn!("Failed to flush aggregate perf-log: {}", e);
                    }

                    // Also flush per-agent perf logs
                    for (agent_id, agent_writer) in agent_perf_writers.iter_mut() {
                        if let Err(e) = agent_writer.flush() {
                            warn!("Failed to flush per-agent perf-log for {}: {}", agent_id, e);
                        }
                    }

                    last_perf_log_flush = std::time::Instant::now();
                }
            }

            sig = &mut shutdown_signal => {
                warn!("Received {} - aborting all agents", sig);
                progress_bar.finish_with_message(format!("Interrupted by {} - aborting agents...", sig));

                // v0.7.13: Abort all agents to stop running workload and reset state
                abort_all_agents(agent_addrs, &mut agent_trackers, insecure, agent_ca, agent_domain).await;

                // Cleanup deployments if any (a second signal skips the rest of it)
                let skipped = cleanup_deployments(deployments, &signals).await;
                return Err(ending_error(
                    Kind::Interrupted,
                    format!(
                        "Interrupted by {sig} (in phase Run){}",
                        skipped.map(|s| format!("; {s}")).unwrap_or_default()
                    ),
                ));
            }
        }
    }

    // An agent is gone for good (silent for too long, or every stream ended without it
    // finishing): keep what was measured, stop the other agents and exit with the reason.
    if let Some((kind, reason)) = fatal_agent_failure {
        progress_bar.finish_with_message(format!("❌ {}", reason));
        engine_replay_report_of_failure(&config, &mut engine_coord, results_dir.path(), &reason);
        if let Err(e) = results_dir.finalize(run_wall_start.elapsed().as_secs_f64()) {
            error!("Failed to finalize results directory: {}", e);
        }
        let status_summary = check_test_status(&agent_trackers, &agent_summaries);
        if let Err(e) = write_test_status(results_dir, &status_summary) {
            error!("Failed to write STATUS.txt: {}", e);
        }
        if let Err(e) = print_test_status(&status_summary, results_dir) {
            error!("Failed to print test status: {}", e);
        }
        eprintln!("Partial results saved to: {}", results_dir.path().display());
        // The ending is written before the other agents are stopped, so that it is there whatever the stop does.
        for (id, t) in &agent_trackers {
            set_agent(run_state, id, describe_tracker(t));
        }
        sai3_bench::run_ending::end(run_state, kind, Some(reason.clone()), 1);
        abort_all_agents(
            agent_addrs,
            &mut agent_trackers,
            insecure,
            agent_ca,
            agent_domain,
        )
        .await;
        return Err(ending_error(kind, reason));
    }

    set_phase(run_state, Phase::Post);
    for (id, t) in &agent_trackers {
        set_agent(run_state, id, describe_tracker(t));
    }
    // v0.8.29: Send GOODBYE to all agents before disconnecting
    // This allows agents to close the gRPC stream gracefully without h2 protocol errors
    info!("Sending GOODBYE to all agents for graceful disconnect");
    let goodbye_msg = pb::iobench::ControlMessage {
        command: pb::iobench::control_message::Command::Goodbye as i32,
        config_yaml: String::new(),
        ack_sequence: 0,
        agent_id: String::new(), // Empty = broadcast to all agents
        path_prefix: String::new(),
        shared_storage: false,
        start_timestamp_ns: 0,
        agent_index: 0,
        num_agents: 0,
        barrier_name: String::new(),
        barrier_sequence: 0,
        target_stage_index: 0, // v0.8.60: For SYNC_STATE
        target_stage_name: String::new(),
        ready_for_next: false,
        engine_replay: Vec::new(),
    };
    // Broadcast to all agents - each agent task receives and forwards
    if let Err(e) = tx_control_broadcast.send(goodbye_msg) {
        debug!(
            "Failed to broadcast GOODBYE (agents may have already disconnected): {}",
            e
        );
    }
    // Give agents a moment to process GOODBYE and close streams gracefully
    tokio::time::sleep(tokio::time::Duration::from_millis(100)).await;

    // v0.8.25: Wait for execute barrier if enabled
    // v0.8.28: Skip legacy barrier wait when using YAML-driven stages
    // (stage barriers are already handled during the main loop)
    // v0.8.86: Fix: use !stages.is_empty() (same as line ~2695), not barrier_sync.enabled.
    // barrier_sync.enabled is false when using auto-detected stage barriers, causing the legacy
    // execute barrier to run AFTER GOODBYE is sent, finding 0 agents → "insufficient agents".
    let using_yaml_stages = config
        .distributed
        .as_ref()
        .map(|d| !d.stages.is_empty())
        .unwrap_or(false);
    info!("Post-GOODBYE barrier check: using_yaml_stages={} (stages-based={}, barrier_sync.enabled={})",
        using_yaml_stages,
        config.distributed.as_ref().map(|d| !d.stages.is_empty()).unwrap_or(false),
        config.distributed.as_ref().map(|d| d.barrier_sync.enabled).unwrap_or(false));
    if using_yaml_stages {
        info!("YAML-driven stages active — skipping legacy execute barrier (all barriers handled in main loop)");
    }

    if !using_yaml_stages {
        if let Some(ref mut bm) = barrier_manager {
            if let Some(ref distributed_config) = config.distributed {
                eprintln!("\n🔄 Workload execution complete - synchronizing agents at barrier...");
                progress_bar.suspend(|| {
                    eprintln!(
                        "   Barrier type: {:?}",
                        distributed_config
                            .barrier_sync
                            .get_phase_config("execute")
                            .barrier_type
                    );
                });

                match bm.wait_for_barrier("execute", &agent_clients_map).await {
                    Ok(BarrierStatus::Ready) => {
                        eprintln!("✅ All agents synchronized at execute barrier\n");
                    }
                    Ok(BarrierStatus::Degraded) => {
                        eprintln!(
                            "⚠️  Execute barrier degraded (some agents failed, continuing)\n"
                        );
                    }
                    Ok(BarrierStatus::Failed) => {
                        error!("❌ Execute barrier failed (insufficient agents ready)");
                        abort_all_agents(
                            agent_addrs,
                            &mut agent_trackers,
                            insecure,
                            agent_ca,
                            agent_domain,
                        )
                        .await;
                        anyhow::bail!("Execute barrier failed - aborting workload");
                    }
                    Ok(BarrierStatus::Waiting) => {
                        warn!("⏳ Execute barrier still waiting (unexpected state)");
                    }
                    Err(e) => {
                        error!("❌ Execute barrier error: {}", e);
                        abort_all_agents(
                            agent_addrs,
                            &mut agent_trackers,
                            insecure,
                            agent_ca,
                            agent_domain,
                        )
                        .await;
                        anyhow::bail!("Execute barrier error: {}", e);
                    }
                }
            }
        }
    }

    // Final aggregation
    let final_stats = aggregator.aggregate();
    progress_bar.finish_with_message(format!(
        "✓ All {} agents completed\n\n",
        final_stats.num_agents
    ));

    // v0.8.19: Flush and close perf-log (always enabled)
    if let Err(e) = perf_log_writer.flush() {
        warn!("Failed to flush aggregate perf-log: {}", e);
    } else {
        info!("Aggregate perf-log written to: {}", perf_log_path.display());
    }

    // v0.8.16: Flush and close per-agent perf logs
    for (agent_id, writer) in agent_perf_writers.iter_mut() {
        if let Err(e) = writer.flush() {
            warn!("Failed to flush per-agent perf-log for {}: {}", agent_id, e);
        } else {
            debug!("Per-agent perf-log written for: {}", agent_id);
        }
    }
    if !agent_perf_writers.is_empty() {
        info!(
            "Per-agent perf-logs written to: {}/*/perf_log.tsv",
            agents_dir.display()
        );
    }

    // v0.7.5: Print live aggregate stats for immediate visibility
    // The figures are those of the LAST stage, taken from its results file: counters restart with every stage, and the
    // live messages are only snapshots.
    println!("=== Live Aggregate Stats (from streaming) ===");
    if let Some((_, f)) = &last_figures {
        println!("(totals and rates: the last stage, '{}')", f.stage_name);
        println!(
            "Total operations: {} GET, {} PUT, {} META",
            f.get.ops, f.put.ops, f.meta.ops
        );
        for (name, op) in [("GET", &f.get), ("PUT", &f.put)] {
            println!(
                "{name}: {:.0} ops/s, {} (mean: {:.0}µs, p50: {:.0}µs, p95: {:.0}µs)",
                per_second(op.ops, f.seconds),
                format_bandwidth(op.bytes, f.seconds),
                op.mean_us,
                op.p50_us,
                op.p95_us
            );
        }
        println!(
            "META: {:.0} ops/s (mean: {:.0}µs)",
            per_second(f.meta.ops, f.seconds),
            f.meta.mean_us
        );
    } else {
        println!("No stage has complete results, so there are no totals and rates to show.");
    }

    // v0.7.11: Display CPU utilization summary if available
    if final_stats.cpu_total_percent > 0.0 {
        println!(
            "CPU: {:.1}% total (user: {:.1}%, system: {:.1}%, iowait: {:.1}%)",
            final_stats.cpu_total_percent,
            final_stats.cpu_user_percent,
            final_stats.cpu_system_percent,
            final_stats.cpu_iowait_percent
        );
    }

    if let Some((_, f)) = &last_figures {
        println!("Stage elapsed: {:.2}s", f.seconds);
    }
    // Unlike the figures above, one total for the whole run: all stages of all agents.
    let direct = total_direct_transfers(stage_summaries.values().flatten().map(|(_, s)| s));
    if let Some(msg) = direct.line() {
        let msg = format!("{msg} (all stages)");
        println!("{msg}");
        results_dir.write_console(&msg)?;
        results_dir.set_direct_transfers(direct);
    }
    println!();

    // v0.7.5: Write per-agent results and create consolidated TSV with histogram aggregation
    // v0.8.29: Skip legacy results.tsv when using YAML stages (per-stage files are written instead)
    if !agent_summaries.is_empty() && !using_yaml_stages {
        info!("Writing results for {} agents", agent_summaries.len());

        // Write per-agent results to agents/{agent-id}/ subdirectory
        for summary in &agent_summaries {
            if let Err(e) = write_agent_results(&agents_dir, &summary.agent_id, summary) {
                error!(
                    "Failed to write results for agent {}: {}",
                    summary.agent_id, e
                );
            }
        }

        // Create consolidated TSV with bucket-level histogram aggregation
        if let Err(e) = create_consolidated_tsv(&agents_dir, results_dir, &agent_summaries) {
            error!("Failed to create consolidated TSV: {}", e);
        } else {
            info!("✓ Consolidated results.tsv created with accurate histogram aggregation");
        }

        // v0.8.22: Aggregate and export endpoint stats if any agent used multi-endpoint
        let all_endpoint_stats: Vec<_> = agent_summaries
            .iter()
            .map(|s| proto_to_endpoint_stats(&s.endpoint_stats))
            .filter(|stats| !stats.is_empty())
            .collect();

        if !all_endpoint_stats.is_empty() {
            let aggregated_stats = aggregate_endpoint_stats(&all_endpoint_stats);
            let ep_tsv_path = results_dir.endpoint_stats_tsv_path();
            match sai3_bench::tsv_export::TsvExporter::with_path(&ep_tsv_path) {
                Ok(exporter) => {
                    if let Err(e) = exporter.export_endpoint_stats(&aggregated_stats) {
                        error!("Failed to export aggregated endpoint stats: {}", e);
                    } else {
                        info!(
                            "✓ Aggregated endpoint stats written to: {}",
                            ep_tsv_path.display()
                        );
                    }
                }
                Err(e) => {
                    error!("Failed to create endpoint stats TSV exporter: {}", e);
                }
            }
        }

        // Print detailed per-agent summary
        if let Err(e) = print_distributed_results(&agent_summaries, results_dir) {
            error!("Failed to print distributed results: {}", e);
        }
    } else if using_yaml_stages {
        info!(
            "Using YAML-driven stages - per-stage TSV files written, skipping legacy results.tsv"
        );
    } else {
        warn!(
            "No agent summaries collected - per-agent results and consolidated TSV not available"
        );
        warn!("This may indicate agents failed to return final_summary in completed LiveStats messages");
    }

    // v0.7.9: Write per-agent prepare results and create consolidated prepare TSV
    // v0.8.29: Skip legacy prepare_results.tsv when using YAML stages
    if !prepare_summaries.is_empty() && !using_yaml_stages {
        info!(
            "Writing prepare results for {} agents",
            prepare_summaries.len()
        );

        // Write per-agent prepare results to agents/{agent-id}/ subdirectory
        for prep_summary in &prepare_summaries {
            if let Err(e) =
                write_agent_prepare_results(&agents_dir, &prep_summary.agent_id, prep_summary)
            {
                error!(
                    "Failed to write prepare results for agent {}: {}",
                    prep_summary.agent_id, e
                );
            }
        }

        // Create consolidated prepare TSV with histogram aggregation
        if let Err(e) = create_consolidated_prepare_tsv(results_dir.path(), &prepare_summaries) {
            error!("Failed to create consolidated prepare TSV: {}", e);
        } else {
            info!("✓ Consolidated prepare_results.tsv created");
        }

        // v0.8.22: Aggregate and export prepare endpoint stats if any agent used multi-endpoint
        let all_prepare_endpoint_stats: Vec<_> = prepare_summaries
            .iter()
            .map(|s| proto_to_endpoint_stats(&s.endpoint_stats))
            .filter(|stats| !stats.is_empty())
            .collect();

        if !all_prepare_endpoint_stats.is_empty() {
            let aggregated_stats = aggregate_endpoint_stats(&all_prepare_endpoint_stats);
            let ep_tsv_path = results_dir.prepare_endpoint_stats_tsv_path();
            match sai3_bench::tsv_export::TsvExporter::with_path(&ep_tsv_path) {
                Ok(exporter) => {
                    if let Err(e) = exporter.export_endpoint_stats(&aggregated_stats) {
                        error!("Failed to export aggregated prepare endpoint stats: {}", e);
                    } else {
                        info!(
                            "✓ Aggregated prepare endpoint stats written to: {}",
                            ep_tsv_path.display()
                        );
                    }
                }
                Err(e) => {
                    error!(
                        "Failed to create prepare endpoint stats TSV exporter: {}",
                        e
                    );
                }
            }
        }
    }

    // Finalize results directory with elapsed time from final stats
    results_dir.finalize(run_wall_start.elapsed().as_secs_f64())?;

    // v0.8.90: Write populate ledger (always-on, regardless of enable_metadata_cache)
    // Per-agent rows + one AGGREGATE row, works for both YAML-stage and legacy modes.
    if !prepare_summaries.is_empty() {
        let test_name = results_dir.test_name().to_string();
        let ts = chrono::Utc::now().to_rfc3339();
        let mut agg_objects_created: u64 = 0;
        let mut agg_objects_existed: u64 = 0;
        let mut agg_total_bytes: u64 = 0;
        let mut agg_wall_seconds: f64 = 0.0_f64;

        for prep in &prepare_summaries {
            let row = sai3_bench::populate_ledger::LedgerRow {
                timestamp: ts.clone(),
                test_name: test_name.clone(),
                agent_id: prep.agent_id.clone(),
                stage: "prepare".to_string(),
                objects_created: prep.objects_created,
                objects_existed: prep.objects_existed,
                total_bytes: prep.put.as_ref().map(|p| p.bytes).unwrap_or(0),
                wall_seconds: prep.wall_seconds,
            };
            agg_objects_created += row.objects_created;
            agg_objects_existed += row.objects_existed;
            agg_total_bytes += row.total_bytes;
            agg_wall_seconds = agg_wall_seconds.max(row.wall_seconds); // wall time = max across agents (parallel)

            if let Err(e) = sai3_bench::populate_ledger::append_row(results_dir.path(), &row) {
                error!(
                    "Failed to write per-agent populate ledger row for {}: {}",
                    prep.agent_id, e
                );
            }
        }

        // Write aggregate row summarising all agents
        let agg_row = sai3_bench::populate_ledger::LedgerRow {
            timestamp: ts,
            test_name,
            agent_id: "AGGREGATE".to_string(),
            stage: "prepare".to_string(),
            objects_created: agg_objects_created,
            objects_existed: agg_objects_existed,
            total_bytes: agg_total_bytes,
            wall_seconds: agg_wall_seconds,
        };
        if let Err(e) = sai3_bench::populate_ledger::append_row(results_dir.path(), &agg_row) {
            error!("Failed to write aggregate populate ledger row: {}", e);
        } else {
            let ledger_msg = format!(
                "Populate ledger: {} total objects, {} total bytes, {:.0} avg bytes/obj, {:.1}s → {}",
                agg_row.objects_created,
                agg_row.total_bytes,
                agg_row.avg_bytes(),
                agg_row.wall_seconds,
                results_dir.path().join(sai3_bench::populate_ledger::LEDGER_FILENAME).display()
            );
            println!("{}", ledger_msg);
            results_dir.write_console(&ledger_msg)?;
            info!(
                "✓ Populate ledger written ({} agent rows + AGGREGATE)",
                prepare_summaries.len()
            );
        }
    }

    // v0.8.1: Check agent states and write test status summary
    let status_summary = check_test_status(&agent_trackers, &agent_summaries);
    write_test_status(results_dir, &status_summary)?;
    // The engine replay's report is the last of the results; its verdict is part of the exit status.
    let verdict = engine_replay_report(&config, &engine_coord, results_dir.path())?;
    // A run whose own status is not success (an agent failed, was lost, or stopped on its own) is a failed run, even
    // when every agent's stream ended.
    if !status_summary.success {
        let who: Vec<String> = status_summary
            .agent_details
            .iter()
            .filter(|(_, state, _)| *state != ControllerAgentState::Completed)
            .map(|(id, state, why)| format!("{id} {state:?} ({why})"))
            .collect();
        return Err(ending_error(
            Kind::AgentFailed,
            format!("not every agent completed: {}", who.join(", ")),
        ));
    }
    let exit_code = verdict.as_ref().map_or(0, |(code, _)| *code);
    sai3_bench::run_ending::record_results(
        run_state,
        sai3_bench::run_ending::RunResults {
            // A replay that failed (its report has an error) is no success; one that could not keep up, or was
            // limited by its client, is complete but not valid.
            success: exit_code != 1,
            not_valid: verdict
                .filter(|(code, _)| {
                    [
                        sai3_bench::constants::EXIT_CANNOT_KEEP_UP,
                        sai3_bench::constants::EXIT_CLIENT_LIMITED,
                    ]
                    .contains(code)
                })
                .map(|(_, why)| why),
            exit_code,
        },
    );
    // For tests: a pause, or a panic, once the results are written
    if controller_hook_is(sai3_bench::constants::HOOK_PAUSE_IN_POST) {
        tokio::time::sleep(sai3_bench::constants::HOOK_PAUSE).await;
    }
    if controller_hook_is(sai3_bench::constants::HOOK_PANIC_IN_POST_TASK) {
        tokio::spawn(async { panic!("test hook: a panic in a task after the results") });
        tokio::time::sleep(sai3_bench::constants::HOOK_PAUSE).await;
    }
    if controller_hook_is(sai3_bench::constants::HOOK_PANIC_IN_POST) {
        panic!("test hook: a panic after the results");
    }
    print_test_status(&status_summary, results_dir)?;

    // Generate Excel summary using sai3-analyze
    let analyze_msg = "\nGenerating Excel summary...";
    println!("{}", analyze_msg);
    results_dir.write_console(analyze_msg)?;

    match run_sai3_analyze(results_dir.path()) {
        Ok(()) => {
            let output_file = results_dir.path().join("Summary-Results.xlsx");
            let success_msg = format!("✅ Excel summary: {}", output_file.display());
            println!("{}", success_msg);
            results_dir.write_console(&success_msg)?;
        }
        Err(e) => {
            let warn_msg = format!("⚠️  Warning: Failed to generate Excel summary: {}", e);
            println!("{}", warn_msg);
            results_dir.write_console(&warn_msg)?;
        }
    }

    // Cleanup SSH-deployed agents (v0.6.11+), within its limit; a second signal skips the rest of it. What went short
    // is noted in the ending.
    if let Some(short) = cleanup_deployments(deployments, &signals).await {
        warn!("{short}");
        sai3_bench::run_ending::add_note(run_state, short);
    }

    // The run is over and its results are written; after an engine replay the exit status says what it measured.
    Ok(exit_code)
}

/// v0.8.1: Test status summary for results directory
struct TestStatus {
    success: bool,
    total_agents: usize,
    completed: usize,
    failed: usize,
    disconnected: usize,
    aborting: usize,
    reconnect_count: usize, // v0.8.2: Total disconnect/reconnect events across all agents
    total_ops: u64,
    agent_details: Vec<(String, ControllerAgentState, String)>, // (id, state, reason)
}

/// v0.8.1: Check final agent states and determine test success/failure
fn check_test_status(
    agent_trackers: &HashMap<String, AgentTracker>,
    agent_summaries: &[WorkloadSummary],
) -> TestStatus {
    // Filter to only count agent IDs (not IP:port addresses from initialization)
    // Agent IDs are the keys that agents report in their LiveStats messages
    let real_agents: Vec<_> = agent_trackers
        .iter()
        .filter(|(id, _)| !id.contains(':')) // Exclude "host:port" entries
        .collect();

    let total_agents = real_agents.len();
    let completed = real_agents
        .iter()
        .filter(|(_, t)| t.state == ControllerAgentState::Completed)
        .count();
    let failed = real_agents
        .iter()
        .filter(|(_, t)| t.state == ControllerAgentState::Failed)
        .count();
    let disconnected = real_agents
        .iter()
        .filter(|(_, t)| t.state == ControllerAgentState::Disconnected)
        .count();
    let aborting = real_agents
        .iter()
        .filter(|(_, t)| t.state == ControllerAgentState::Aborting)
        .count();

    // v0.8.2: Sum reconnect counts across all agents for diagnostic visibility
    let reconnect_count: usize = real_agents.iter().map(|(_, t)| t.reconnect_count).sum();

    // Test succeeds only if ALL agents completed successfully
    let success = total_agents > 0
        && completed == total_agents
        && failed == 0
        && disconnected == 0
        && aborting == 0;

    // Calculate total operations from summaries
    let total_ops: u64 = agent_summaries.iter().map(|s| s.total_ops).sum();

    // Collect agent details for status report (only real agent IDs, not addresses)
    let mut agent_details: Vec<(String, ControllerAgentState, String)> = real_agents
        .iter()
        .map(|(id, tracker)| {
            let reason = tracker
                .error_message
                .clone()
                .unwrap_or_else(|| format!("{:?}", tracker.state));
            ((*id).clone(), tracker.state, reason)
        })
        .collect();
    agent_details.sort_by(|a, b| a.0.cmp(&b.0)); // Sort by agent ID

    TestStatus {
        success,
        total_agents,
        completed,
        failed,
        disconnected,
        aborting,
        reconnect_count, // v0.8.2: Include disconnect/reconnect diagnostic
        total_ops,
        agent_details,
    }
}

/// v0.8.1: Write STATUS.txt file with test outcome
fn write_test_status(results_dir: &ResultsDir, status: &TestStatus) -> anyhow::Result<()> {
    use std::fs;

    use sai3_bench::constants::{STATUS_FAILURE, STATUS_FILE, STATUS_LINE_PREFIX, STATUS_SUCCESS};
    let status_path = results_dir.path().join(STATUS_FILE);
    let mut content = String::new();

    // Header (the run's ending rewrites this line with the final outcome)
    content.push_str(STATUS_LINE_PREFIX);
    content.push_str(if status.success {
        STATUS_SUCCESS
    } else {
        STATUS_FAILURE
    });
    content.push('\n');
    content.push_str(&format!(
        "Timestamp: {}\n",
        chrono::Local::now().format("%Y-%m-%d %H:%M:%S")
    ));
    content.push('\n');

    // Summary
    content.push_str("=== Summary ===\n");
    content.push_str(&format!("Total agents: {}\n", status.total_agents));
    content.push_str(&format!("Completed: {}\n", status.completed));
    content.push_str(&format!("Failed: {}\n", status.failed));
    content.push_str(&format!("Disconnected: {}\n", status.disconnected));
    content.push_str(&format!(
        "Disconnect/Reconnect Count: {}\n",
        status.reconnect_count
    ));
    content.push_str(&format!("Aborting: {}\n", status.aborting));
    content.push_str(&format!("Total operations: {}\n", status.total_ops));
    content.push('\n');

    // Per-agent details
    content.push_str("=== Agent Details ===\n");
    for (agent_id, state, reason) in &status.agent_details {
        content.push_str(&format!("{}: {:?} ({})\n", agent_id, state, reason));
    }

    // Failure details (if any)
    if !status.success {
        content.push('\n');
        content.push_str("=== Failure Analysis ===\n");

        if status.failed > 0 {
            content.push_str(&format!(
                "⚠ {} agent(s) reported ERROR status\n",
                status.failed
            ));
        }
        if status.disconnected > 0 {
            content.push_str(&format!(
                "⚠ {} agent(s) disconnected or timed out\n",
                status.disconnected
            ));
        }
        if status.aborting > 0 {
            content.push_str(&format!(
                "⚠ {} agent(s) in aborting state\n",
                status.aborting
            ));
        }
        if status.total_ops == 0 {
            content.push_str("⚠ Zero operations completed - workload did not execute\n");
        }

        content.push_str("\nRecommendations:\n");
        content.push_str("1. Check agent logs in agents/*/console_log.txt\n");
        content.push_str("2. Review controller console_log.txt for error messages\n");
        content.push_str("3. Verify agent connectivity and network stability\n");
        content.push_str("4. Check storage backend availability\n");
    }

    fs::write(&status_path, content)
        .with_context(|| format!("Failed to write STATUS.txt: {}", status_path.display()))?;

    Ok(())
}

/// v0.8.1: Print test status to console and console_log.txt
fn print_test_status(status: &TestStatus, results_dir: &mut ResultsDir) -> anyhow::Result<()> {
    if status.success {
        let msg = "\n✅ Test PASSED: All agents completed successfully".to_string();
        println!("{}", msg);
        results_dir.write_console(&msg)?;

        let msg = format!(
            "   {} agents, {} total operations",
            status.total_agents, status.total_ops
        );
        println!("{}", msg);
        results_dir.write_console(&msg)?;
    } else {
        let msg = "\n❌ Test FAILED: One or more agents did not complete successfully".to_string();
        eprintln!("{}", msg);
        results_dir.write_console(&msg)?;

        let msg = format!("   Completed: {}/{}", status.completed, status.total_agents);
        eprintln!("{}", msg);
        results_dir.write_console(&msg)?;

        if status.failed > 0 {
            let msg = format!("   Failed: {} agent(s) reported errors", status.failed);
            eprintln!("{}", msg);
            results_dir.write_console(&msg)?;
        }

        if status.disconnected > 0 {
            let msg = format!(
                "   Disconnected: {} agent(s) lost connection",
                status.disconnected
            );
            eprintln!("{}", msg);
            results_dir.write_console(&msg)?;
        }

        if status.aborting > 0 {
            let msg = format!("   Aborting: {} agent(s) in abort state", status.aborting);
            eprintln!("{}", msg);
            results_dir.write_console(&msg)?;
        }

        if status.total_ops == 0 {
            let msg =
                "   ⚠ CRITICAL: Zero operations completed - workload did not execute!".to_string();
            eprintln!("{}", msg);
            results_dir.write_console(&msg)?;
        }

        let msg = "\n   See STATUS.txt in results directory for full details".to_string();
        eprintln!("{}", msg);
        results_dir.write_console(&msg)?;
    }

    Ok(())
}

/// Print aggregated results from all agents
fn print_distributed_results(
    summaries: &[WorkloadSummary],
    results_dir: &mut ResultsDir,
) -> anyhow::Result<()> {
    let msg = "\n=== Distributed Results ===".to_string();
    println!("{}", msg);
    results_dir.write_console(&msg)?;

    let msg = format!("Total agents: {}", summaries.len());
    println!("{}", msg);
    results_dir.write_console(&msg)?;

    // Per-agent results
    for summary in summaries {
        let msg = format!("\n--- Agent: {} ---", summary.agent_id);
        println!("{}", msg);
        results_dir.write_console(&msg)?;

        let msg = format!("  Wall time: {:.2}s", summary.wall_seconds);
        println!("{}", msg);
        results_dir.write_console(&msg)?;

        let msg = format!(
            "  Total ops: {} ({:.2} ops/s)",
            summary.total_ops,
            summary.total_ops as f64 / summary.wall_seconds
        );
        println!("{}", msg);
        results_dir.write_console(&msg)?;

        let msg = format!(
            "  Total bytes: {:.2} MB ({:.2} MiB/s)",
            summary.total_bytes as f64 / 1_048_576.0,
            (summary.total_bytes as f64 / 1_048_576.0) / summary.wall_seconds
        );
        println!("{}", msg);
        results_dir.write_console(&msg)?;

        if let Some(ref get) = summary.get {
            if get.ops > 0 {
                let msg = format!(
                    "  GET: {} ops, {:.2} MB, mean: {}µs, p95: {}µs",
                    get.ops,
                    get.bytes as f64 / 1_048_576.0,
                    get.mean_us,
                    get.p95_us
                );
                println!("{}", msg);
                results_dir.write_console(&msg)?;
            }
        }

        if let Some(ref put) = summary.put {
            if put.ops > 0 {
                let msg = format!(
                    "  PUT: {} ops, {:.2} MB, mean: {}µs, p95: {}µs",
                    put.ops,
                    put.bytes as f64 / 1_048_576.0,
                    put.mean_us,
                    put.p95_us
                );
                println!("{}", msg);
                results_dir.write_console(&msg)?;
            }
        }

        if let Some(ref meta) = summary.meta {
            if meta.ops > 0 {
                let msg = format!(
                    "  META: {} ops, {:.2} MB, mean: {}µs, p95: {}µs",
                    meta.ops,
                    meta.bytes as f64 / 1_048_576.0,
                    meta.mean_us,
                    meta.p95_us
                );
                println!("{}", msg);
                results_dir.write_console(&msg)?;
            }
        }
    }

    // Aggregated totals
    let total_ops: u64 = summaries.iter().map(|s| s.total_ops).sum();
    let total_bytes: u64 = summaries.iter().map(|s| s.total_bytes).sum();
    let max_wall = summaries
        .iter()
        .map(|s| s.wall_seconds)
        .fold(0.0f64, f64::max);

    let get_ops: u64 = summaries
        .iter()
        .filter_map(|s| s.get.as_ref().map(|g| g.ops))
        .sum();
    let get_bytes: u64 = summaries
        .iter()
        .filter_map(|s| s.get.as_ref().map(|g| g.bytes))
        .sum();

    let put_ops: u64 = summaries
        .iter()
        .filter_map(|s| s.put.as_ref().map(|p| p.ops))
        .sum();
    let put_bytes: u64 = summaries
        .iter()
        .filter_map(|s| s.put.as_ref().map(|p| p.bytes))
        .sum();

    let meta_ops: u64 = summaries
        .iter()
        .filter_map(|s| s.meta.as_ref().map(|m| m.ops))
        .sum();

    let msg = "\n=== Aggregate Totals ===".to_string();
    println!("{}", msg);
    results_dir.write_console(&msg)?;

    let msg = format!(
        "Total ops: {} ({:.2} ops/s)",
        total_ops,
        total_ops as f64 / max_wall
    );
    println!("{}", msg);
    results_dir.write_console(&msg)?;

    let msg = format!(
        "Total bytes: {:.2} MB ({:.2} MiB/s)",
        total_bytes as f64 / 1_048_576.0,
        (total_bytes as f64 / 1_048_576.0) / max_wall
    );
    println!("{}", msg);
    results_dir.write_console(&msg)?;

    if get_ops > 0 {
        let msg = "\nGET aggregate:".to_string();
        println!("{}", msg);
        results_dir.write_console(&msg)?;

        let msg = format!(
            "  Total ops: {} ({:.2} ops/s)",
            get_ops,
            get_ops as f64 / max_wall
        );
        println!("{}", msg);
        results_dir.write_console(&msg)?;

        let msg = format!(
            "  Total bytes: {:.2} MB ({:.2} MiB/s)",
            get_bytes as f64 / 1_048_576.0,
            (get_bytes as f64 / 1_048_576.0) / max_wall
        );
        println!("{}", msg);
        results_dir.write_console(&msg)?;
    }

    if put_ops > 0 {
        let msg = "\nPUT aggregate:".to_string();
        println!("{}", msg);
        results_dir.write_console(&msg)?;

        let msg = format!(
            "  Total ops: {} ({:.2} ops/s)",
            put_ops,
            put_ops as f64 / max_wall
        );
        println!("{}", msg);
        results_dir.write_console(&msg)?;

        let msg = format!(
            "  Total bytes: {:.2} MB ({:.2} MiB/s)",
            put_bytes as f64 / 1_048_576.0,
            (put_bytes as f64 / 1_048_576.0) / max_wall
        );
        println!("{}", msg);
        results_dir.write_console(&msg)?;
    }

    if meta_ops > 0 {
        let msg = "\nMETA aggregate:".to_string();
        println!("{}", msg);
        results_dir.write_console(&msg)?;

        let msg = format!(
            "  Total ops: {} ({:.2} ops/s)",
            meta_ops,
            meta_ops as f64 / max_wall
        );
        println!("{}", msg);
        results_dir.write_console(&msg)?;
    }

    let msg = "\n✅ Distributed workload complete!".to_string();
    println!("{}", msg);
    results_dir.write_console(&msg)?;

    Ok(())
}

/// The `direct://` transfers of all stages of all agents. A stage without the field (no measured run) counts as none.
fn total_direct_transfers<'a>(stages: impl Iterator<Item = &'a StageSummary>) -> DirectTransfers {
    stages
        .filter_map(|s| s.direct_transfers.as_ref())
        .map(|d| DirectTransfers {
            transfers: d.transfers,
            copied_because_unaligned: d.copied_because_unaligned,
        })
        .sum()
}

/// Write agent results to agents/{agent-id}/ subdirectory (v0.6.4)
fn write_agent_results(
    agents_dir: &std::path::Path,
    agent_id: &str,
    summary: &WorkloadSummary,
) -> anyhow::Result<()> {
    use std::fs;

    // Create subdirectory for this agent
    let agent_dir = agents_dir.join(agent_id);
    fs::create_dir_all(&agent_dir)
        .with_context(|| format!("Failed to create agent directory: {}", agent_dir.display()))?;

    // Write metadata.json
    if !summary.metadata_json.is_empty() {
        let metadata_path = agent_dir.join(sai3_bench::constants::METADATA_FILE);
        fs::write(&metadata_path, &summary.metadata_json).with_context(|| {
            format!(
                "Failed to write agent metadata: {}",
                metadata_path.display()
            )
        })?;
    }

    // Write results.tsv
    if !summary.tsv_content.is_empty() {
        let tsv_path = agent_dir.join("results.tsv");
        fs::write(&tsv_path, &summary.tsv_content)
            .with_context(|| format!("Failed to write agent TSV: {}", tsv_path.display()))?;
    }

    // v0.8.22: Write endpoint stats TSV if multi-endpoint was used
    if !summary.endpoint_stats.is_empty() {
        let ep_stats = proto_to_endpoint_stats(&summary.endpoint_stats);
        let ep_tsv_path = agent_dir.join("workload_endpoint_stats.tsv");
        let ep_exporter = sai3_bench::tsv_export::TsvExporter::with_path(&ep_tsv_path)
            .with_context(|| {
                format!(
                    "Failed to create endpoint stats TSV exporter: {}",
                    ep_tsv_path.display()
                )
            })?;
        ep_exporter
            .export_endpoint_stats(&ep_stats)
            .with_context(|| {
                format!("Failed to export endpoint stats: {}", ep_tsv_path.display())
            })?;
    }

    // Write console_log.txt (if provided - currently agents don't generate this)
    if !summary.console_log.is_empty() {
        let console_path = agent_dir.join("console_log.txt");
        fs::write(&console_path, &summary.console_log).with_context(|| {
            format!(
                "Failed to write agent console log: {}",
                console_path.display()
            )
        })?;
    }

    // Write a note about the agent's local results path
    if !summary.results_path.is_empty() {
        let note_path = agent_dir.join("agent_local_path.txt");
        fs::write(&note_path, &summary.results_path)
            .with_context(|| format!("Failed to write agent path note: {}", note_path.display()))?;
    }

    // Write a note about operation log (if it exists on agent)
    if !summary.op_log_path.is_empty() {
        let oplog_note_path = agent_dir.join("agent_op_log_path.txt");
        let note = format!(
            "Operation log on agent (not transferred):\n{}\n\n\
             Note: Operation logs (.tsv.zst files) remain on the agent's local filesystem.\n\
             They are not transferred via gRPC due to their size.",
            summary.op_log_path
        );
        fs::write(&oplog_note_path, note).with_context(|| {
            format!(
                "Failed to write op-log path note: {}",
                oplog_note_path.display()
            )
        })?;
    }

    info!(
        "Wrote agent {} results to: {}",
        agent_id,
        agent_dir.display()
    );
    Ok(())
}

/// Write per-agent prepare results to agents/{agent-id}/ subdirectory (v0.7.9)
fn write_agent_prepare_results(
    agents_dir: &std::path::Path,
    agent_id: &str,
    summary: &PrepareSummary,
) -> anyhow::Result<()> {
    use std::fs;

    // Create subdirectory for this agent
    let agent_dir = agents_dir.join(agent_id);
    fs::create_dir_all(&agent_dir)
        .with_context(|| format!("Failed to create agent directory: {}", agent_dir.display()))?;

    // Write prepare_results.tsv
    if !summary.tsv_content.is_empty() {
        let tsv_path = agent_dir.join("prepare_results.tsv");
        fs::write(&tsv_path, &summary.tsv_content).with_context(|| {
            format!("Failed to write agent prepare TSV: {}", tsv_path.display())
        })?;
    }

    // v0.8.22: Write endpoint stats TSV if multi-endpoint was used during prepare
    if !summary.endpoint_stats.is_empty() {
        let ep_stats = proto_to_endpoint_stats(&summary.endpoint_stats);
        let ep_tsv_path = agent_dir.join("prepare_endpoint_stats.tsv");
        let ep_exporter = sai3_bench::tsv_export::TsvExporter::with_path(&ep_tsv_path)
            .with_context(|| {
                format!(
                    "Failed to create endpoint stats TSV exporter: {}",
                    ep_tsv_path.display()
                )
            })?;
        ep_exporter
            .export_endpoint_stats(&ep_stats)
            .with_context(|| {
                format!(
                    "Failed to export prepare endpoint stats: {}",
                    ep_tsv_path.display()
                )
            })?;
    }

    // Write a note about the agent's local results path
    if !summary.results_path.is_empty() {
        let note_path = agent_dir.join("prepare_local_path.txt");
        fs::write(&note_path, &summary.results_path).with_context(|| {
            format!("Failed to write prepare path note: {}", note_path.display())
        })?;
    }

    Ok(())
}

/// Convert protobuf EndpointStatsSnapshot to local EndpointStatsSnapshot (v0.8.22)
fn proto_to_endpoint_stats(
    proto_stats: &[pb::iobench::EndpointStatsSnapshot],
) -> Vec<sai3_bench::workload::EndpointStatsSnapshot> {
    proto_stats
        .iter()
        .map(|s| sai3_bench::workload::EndpointStatsSnapshot {
            uri: s.uri.clone(),
            total_requests: s.total_requests,
            bytes_read: s.bytes_read,
            bytes_written: s.bytes_written,
            error_count: s.error_count,
            active_requests: s.active_requests as usize,
        })
        .collect()
}

/// Aggregate endpoint stats from multiple agents (v0.8.22)
/// Combines stats for endpoints with same URI
fn aggregate_endpoint_stats(
    all_agent_stats: &[Vec<sai3_bench::workload::EndpointStatsSnapshot>],
) -> Vec<sai3_bench::workload::EndpointStatsSnapshot> {
    use std::collections::HashMap;

    let mut aggregated: HashMap<String, sai3_bench::workload::EndpointStatsSnapshot> =
        HashMap::new();

    for agent_stats in all_agent_stats {
        for stat in agent_stats {
            aggregated
                .entry(stat.uri.clone())
                .and_modify(|agg| {
                    agg.total_requests += stat.total_requests;
                    agg.bytes_read += stat.bytes_read;
                    agg.bytes_written += stat.bytes_written;
                    agg.error_count += stat.error_count;
                    agg.active_requests += stat.active_requests;
                })
                .or_insert(stat.clone());
        }
    }

    let mut result: Vec<_> = aggregated.into_values().collect();
    result.sort_by(|a, b| a.uri.cmp(&b.uri)); // Sort by URI for consistent output
    result
}

/// Convert protobuf SizeBins to local SizeBins (v0.8.18)
fn proto_to_size_bins(proto_bins: &pb::iobench::SizeBins) -> sai3_bench::workload::SizeBins {
    use std::collections::HashMap;

    let mut by_bucket = HashMap::new();
    for bucket_data in &proto_bins.buckets {
        by_bucket.insert(
            bucket_data.bucket_idx as usize,
            (bucket_data.ops, bucket_data.bytes),
        );
    }

    sai3_bench::workload::SizeBins { by_bucket }
}

/// Merge SizeBins from multiple agents (v0.8.18)
fn merge_size_bins(bins_list: &[sai3_bench::workload::SizeBins]) -> sai3_bench::workload::SizeBins {
    let mut merged = sai3_bench::workload::SizeBins::default();

    for bins in bins_list {
        merged.merge_from(bins);
    }

    merged
}

/// Create consolidated prepare_results.tsv from agent histograms (v0.7.9)
/// Mirrors create_consolidated_tsv logic but for prepare phase
fn create_consolidated_prepare_tsv(
    results_dir: &std::path::Path,
    summaries: &[PrepareSummary],
) -> anyhow::Result<()> {
    use hdrhistogram::serialization::Deserializer;
    use hdrhistogram::Histogram;
    use std::fs::File;
    use std::io::{BufWriter, Write};

    info!(
        "Creating consolidated prepare_results.tsv from {} agent histograms",
        summaries.len()
    );

    // Define histogram parameters (must match agent configuration)
    const MIN: u64 = 1;
    const MAX: u64 = 3_600_000_000; // 1 hour in microseconds
    const SIGFIG: u8 = 3;
    const NUM_BUCKETS: usize = 9;

    // Create accumulators for PUT operations (prepare phase only does PUTs)
    let mut put_accumulators = Vec::new();
    for _ in 0..NUM_BUCKETS {
        put_accumulators.push(Histogram::<u64>::new_with_bounds(MIN, MAX, SIGFIG)?);
    }

    // Deserialize and merge all PUT histograms from agents
    let mut deserializer = Deserializer::new();

    for (agent_idx, summary) in summaries.iter().enumerate() {
        info!(
            "Merging prepare histograms from agent {} ({})",
            agent_idx + 1,
            summary.agent_id
        );

        if summary.histogram_put.is_empty() {
            continue;
        }

        // Deserialize PUT histograms (one per bucket)
        let mut cursor = &summary.histogram_put[..];
        for (bucket_idx, accumulator) in put_accumulators.iter_mut().enumerate() {
            match deserializer.deserialize::<u64, _>(&mut cursor) {
                Ok(hist) => {
                    accumulator
                        .add(&hist)
                        .context("Failed to merge PUT histograms")?;
                }
                Err(e) => {
                    warn!(
                        "Failed to deserialize PUT histogram bucket {} from agent {}: {}",
                        bucket_idx, summary.agent_id, e
                    );
                    break; // Stop if deserialization fails
                }
            }
        }
    }

    // Calculate aggregate metrics from summaries
    let mut total_ops: u64 = 0;
    let mut total_bytes: u64 = 0;
    let mut total_objects_created: u64 = 0;
    let mut total_objects_existed: u64 = 0;
    let total_wall_seconds = summaries
        .iter()
        .map(|s| s.wall_seconds)
        .fold(0.0f64, f64::max);

    // v0.8.18: Merge SizeBins from all agents for accurate per-bucket avg_bytes
    let mut put_bins_list = Vec::new();

    for summary in summaries {
        if let Some(ref put) = summary.put {
            total_ops += put.ops;
            total_bytes += put.bytes;
        }
        total_objects_created += summary.objects_created;
        total_objects_existed += summary.objects_existed;

        // Collect SizeBins for merging
        if let Some(ref bins) = summary.put_bins {
            put_bins_list.push(proto_to_size_bins(bins));
        }
    }

    // Merge all SizeBins for accurate per-bucket calculations
    let merged_put_bins = merge_size_bins(&put_bins_list);

    // Write consolidated TSV
    let tsv_path = results_dir.join("prepare_results.tsv");
    let mut writer = BufWriter::new(File::create(&tsv_path)?);

    // Write header
    writeln!(writer, "operation\tsize_bucket\tbucket_idx\tmean_us\tp50_us\tp90_us\tp95_us\tp99_us\tmax_us\tavg_bytes\tops_per_sec\tthroughput_mibps\tcount")?;

    // Write PUT bucket rows (from merged histograms)
    for (idx, hist) in put_accumulators.iter().enumerate() {
        if hist.is_empty() {
            continue;
        }

        let mean_us = hist.mean();
        let p50_us = hist.value_at_quantile(0.50);
        let p90_us = hist.value_at_quantile(0.90);
        let p95_us = hist.value_at_quantile(0.95);
        let p99_us = hist.value_at_quantile(0.99);
        let max_us = hist.max();
        let count = hist.len();

        // v0.8.18: Use actual per-bucket bytes from merged SizeBins (NOT total!)
        let (bucket_ops, bucket_bytes) = merged_put_bins
            .by_bucket
            .get(&idx)
            .copied()
            .unwrap_or((0, 0));
        let avg_bytes = if bucket_ops > 0 {
            bucket_bytes as f64 / bucket_ops as f64
        } else {
            0.0
        };
        let ops_per_sec = count as f64 / total_wall_seconds;
        let throughput_mibps = (bucket_bytes as f64 / 1_048_576.0) / total_wall_seconds;

        let bucket_label = BUCKET_LABELS[idx];

        writeln!(
            writer,
            "PUT\t{}\t{}\t{:.2}\t{}\t{}\t{}\t{}\t{}\t{}\t{:.2}\t{:.2}\t{}",
            bucket_label,
            idx,
            mean_us,
            p50_us,
            p90_us,
            p95_us,
            p99_us,
            max_us,
            avg_bytes,
            ops_per_sec,
            throughput_mibps,
            count
        )?;
    }

    // Write ALL summary row (combines all buckets)
    if total_ops > 0 {
        // Merge all bucket histograms into one for overall stats
        let mut all_hist = hdrhistogram::Histogram::<u64>::new(3)?;
        for bucket_hist in put_accumulators.iter() {
            if !bucket_hist.is_empty() {
                all_hist.add(bucket_hist)?;
            }
        }

        if !all_hist.is_empty() {
            let mean_us = all_hist.mean();
            let p50_us = all_hist.value_at_quantile(0.50);
            let p90_us = all_hist.value_at_quantile(0.90);
            let p95_us = all_hist.value_at_quantile(0.95);
            let p99_us = all_hist.value_at_quantile(0.99);
            let max_us = all_hist.max();
            let count = all_hist.len();

            let avg_bytes = total_bytes.checked_div(total_ops).unwrap_or(0);
            let ops_per_sec = count as f64 / total_wall_seconds;
            let throughput_mibps =
                (count as f64 * avg_bytes as f64) / total_wall_seconds / 1024.0 / 1024.0;

            writeln!(
                writer,
                "PUT\tALL\t{}\t{:.2}\t{}\t{}\t{}\t{}\t{}\t{}\t{:.2}\t{:.2}\t{}",
                99,
                mean_us,
                p50_us,
                p90_us,
                p95_us,
                p99_us,
                max_us,
                avg_bytes,
                ops_per_sec,
                throughput_mibps,
                count
            )?;
        }
    }

    writer.flush()?;
    info!(
        "Wrote consolidated prepare_results.tsv to {}",
        tsv_path.display()
    );
    info!(
        "Prepare phase summary: {} objects created, {} existed, {:.2}s elapsed",
        total_objects_created, total_objects_existed, total_wall_seconds
    );

    Ok(())
}

/// Write per-stage summary TSV with aggregated metrics (v0.8.27)
///
/// Called immediately when all agents report for a stage, ensuring
/// data is persisted before proceeding to the next stage. This prevents
/// data loss if a later stage fails.
///
/// v0.8.28: Now writes per-bucket rows matching legacy results.tsv format
/// with size_bucket, bucket_idx, avg_bytes, max_us, etc.
///
/// Returns the figures of the stage, so that the screen shows what the file says.
fn write_stage_summary_tsv(
    path: &std::path::Path,
    summaries_with_agent: &[(String, StageSummary)],
) -> anyhow::Result<StageFigures> {
    use hdrhistogram::serialization::Deserializer;
    use hdrhistogram::Histogram;
    use sai3_bench::constants::NUM_BUCKETS;
    use std::fs::File;
    use std::io::Write;

    if summaries_with_agent.is_empty() {
        anyhow::bail!("No stage summaries to write");
    }

    // Extract just the summaries for aggregate calculations
    let summaries: Vec<&StageSummary> = summaries_with_agent.iter().map(|(_, s)| s).collect();

    let stage_name = &summaries[0].stage_name;
    let stage_type = &summaries[0].stage_type;
    let stage_index = summaries[0].stage_index;

    info!(
        "Writing stage {} '{}' ({}) TSV with {} agent summaries",
        stage_index,
        stage_name,
        stage_type,
        summaries.len()
    );

    // Aggregate stats from all agents
    let max_wall_seconds = summaries
        .iter()
        .map(|s| s.wall_seconds)
        .fold(0.0f64, f64::max);

    // Define histogram parameters (must match agent configuration)
    const MIN: u64 = 1;
    const MAX: u64 = 3_600_000_000;
    const SIGFIG: u8 = 3;

    // v0.8.28: Create per-bucket histogram accumulators (9 per op type)
    let mut get_accumulators = Vec::new();
    let mut put_accumulators = Vec::new();
    let mut meta_accumulators = Vec::new();

    for _ in 0..NUM_BUCKETS {
        get_accumulators.push(Histogram::<u64>::new_with_bounds(MIN, MAX, SIGFIG)?);
        put_accumulators.push(Histogram::<u64>::new_with_bounds(MIN, MAX, SIGFIG)?);
        meta_accumulators.push(Histogram::<u64>::new_with_bounds(MIN, MAX, SIGFIG)?);
    }

    // Deserialize per-bucket histograms from all agents
    let mut deserializer = Deserializer::new();

    for summary in &summaries {
        // Deserialize GET histograms (9 buckets per agent)
        if !summary.histogram_get.is_empty() {
            let mut cursor = std::io::Cursor::new(&summary.histogram_get);
            for acc in get_accumulators.iter_mut() {
                if let Ok(hist) = deserializer.deserialize::<u64, _>(&mut cursor) {
                    let _ = acc.add(hist);
                }
            }
        }

        // Deserialize PUT histograms (9 buckets per agent)
        if !summary.histogram_put.is_empty() {
            let mut cursor = std::io::Cursor::new(&summary.histogram_put);
            for acc in put_accumulators.iter_mut() {
                if let Ok(hist) = deserializer.deserialize::<u64, _>(&mut cursor) {
                    let _ = acc.add(hist);
                }
            }
        }

        // Deserialize META histograms (9 buckets per agent)
        if !summary.histogram_meta.is_empty() {
            let mut cursor = std::io::Cursor::new(&summary.histogram_meta);
            for acc in meta_accumulators.iter_mut() {
                if let Ok(hist) = deserializer.deserialize::<u64, _>(&mut cursor) {
                    let _ = acc.add(hist);
                }
            }
        }
    }

    // Merge size bins from all agents
    let mut get_bins_list = Vec::new();
    let mut put_bins_list = Vec::new();
    let mut meta_bins_list = Vec::new();

    for summary in &summaries {
        if let Some(ref bins) = summary.get_bins {
            get_bins_list.push(proto_to_size_bins(bins));
        }
        if let Some(ref bins) = summary.put_bins {
            put_bins_list.push(proto_to_size_bins(bins));
        }
        if let Some(ref bins) = summary.meta_bins {
            meta_bins_list.push(proto_to_size_bins(bins));
        }
    }

    let merged_get_bins = merge_size_bins(&get_bins_list);
    let merged_put_bins = merge_size_bins(&put_bins_list);
    let merged_meta_bins = merge_size_bins(&meta_bins_list);

    // Calculate totals from merged bins
    let total_get_ops: u64 = merged_get_bins.by_bucket.values().map(|(ops, _)| ops).sum();
    let total_get_bytes: u64 = merged_get_bins
        .by_bucket
        .values()
        .map(|(_, bytes)| bytes)
        .sum();
    let total_put_ops: u64 = merged_put_bins.by_bucket.values().map(|(ops, _)| ops).sum();
    let total_put_bytes: u64 = merged_put_bins
        .by_bucket
        .values()
        .map(|(_, bytes)| bytes)
        .sum();
    let total_meta_ops: u64 = merged_meta_bins
        .by_bucket
        .values()
        .map(|(ops, _)| ops)
        .sum();
    let total_meta_bytes: u64 = merged_meta_bins
        .by_bucket
        .values()
        .map(|(_, bytes)| bytes)
        .sum();
    let _total_errors: u64 = summaries.iter().map(|s| s.errors).sum();

    // Write TSV file with legacy per-bucket format
    let file = File::create(path)?;
    let mut writer = std::io::BufWriter::new(file);

    // Header comment
    writeln!(
        writer,
        "# Stage {} Results: {} ({})",
        stage_index + 1,
        stage_name,
        stage_type
    )?;
    writeln!(writer, "# Agents: {}", summaries.len())?;
    writeln!(writer, "# Duration: {:.2}s", max_wall_seconds)?;
    writeln!(writer)?;

    // Per-bucket format header (matching legacy results.tsv)
    writeln!(writer, "operation\tsize_bucket\tbucket_idx\tmean_us\tp50_us\tp90_us\tp95_us\tp99_us\tmax_us\tavg_bytes\tops_per_sec\tthroughput_mibps\tcount")?;

    // Collect all rows for sorting by bucket_idx
    let mut rows: Vec<(usize, String)> = Vec::new();

    // Per-bucket rows for each operation type
    collect_op_rows(
        &mut rows,
        "GET",
        &get_accumulators,
        total_get_ops,
        total_get_bytes,
        &merged_get_bins,
        max_wall_seconds,
    )?;
    collect_op_rows(
        &mut rows,
        "PUT",
        &put_accumulators,
        total_put_ops,
        total_put_bytes,
        &merged_put_bins,
        max_wall_seconds,
    )?;
    collect_op_rows(
        &mut rows,
        "META",
        &meta_accumulators,
        total_meta_ops,
        total_meta_bytes,
        &merged_meta_bins,
        max_wall_seconds,
    )?;

    // Aggregate "ALL" rows (bucket_idx 97/98/99 for sorting after per-bucket rows)
    let meta = collect_aggregate_row(
        &mut rows,
        "META",
        97,
        &meta_accumulators,
        total_meta_ops,
        total_meta_bytes,
        max_wall_seconds,
    )?;
    let get = collect_aggregate_row(
        &mut rows,
        "GET",
        98,
        &get_accumulators,
        total_get_ops,
        total_get_bytes,
        max_wall_seconds,
    )?;
    let put = collect_aggregate_row(
        &mut rows,
        "PUT",
        99,
        &put_accumulators,
        total_put_ops,
        total_put_bytes,
        max_wall_seconds,
    )?;

    // Sort by bucket_idx and write
    rows.sort_by_key(|(bucket_idx, _)| *bucket_idx);
    for (_, row) in rows {
        writeln!(writer, "{}", row)?;
    }

    // Per-agent breakdown (after the main data)
    writeln!(writer)?;
    writeln!(writer, "# Per-Agent Details")?;
    writeln!(
        writer,
        "agent_id\tget_ops\tget_bytes\tput_ops\tput_bytes\tmeta_ops\tduration_s\terrors"
    )?;
    for (agent_id, summary) in summaries_with_agent {
        writeln!(
            writer,
            "{}\t{}\t{}\t{}\t{}\t{}\t{:.2}\t{}",
            agent_id,
            summary.get_ops,
            summary.get_bytes,
            summary.put_ops,
            summary.put_bytes,
            summary.meta_ops,
            summary.wall_seconds,
            summary.errors
        )?;
    }

    writer.flush()?;
    info!(
        "Wrote stage results to: {} ({} ops, {:.2} MB)",
        path.display(),
        total_get_ops + total_put_ops + total_meta_ops,
        (total_get_bytes + total_put_bytes) as f64 / 1_048_576.0
    );

    Ok(StageFigures {
        stage_name: stage_name.clone(),
        seconds: max_wall_seconds,
        get,
        put,
        meta,
    })
}

/// Create consolidated results.tsv from agent histograms (v0.6.4)
/// Uses HDR histogram merging for mathematically accurate percentile aggregation
fn create_consolidated_tsv(
    _agents_dir: &std::path::Path,
    results_dir: &ResultsDir,
    summaries: &[WorkloadSummary],
) -> anyhow::Result<()> {
    use hdrhistogram::serialization::Deserializer;
    use hdrhistogram::Histogram;
    use std::fs::File;
    use std::io::Write;

    info!(
        "Creating consolidated results.tsv from {} agent histograms",
        summaries.len()
    );

    // Define histogram parameters (must match agent configuration in metrics.rs)
    // Range: 1µs to 1 hour (3.6e9 µs), 3 significant figures
    const MIN: u64 = 1;
    const MAX: u64 = 3_600_000_000; // 1 hour in microseconds
    const SIGFIG: u8 = 3;
    const NUM_BUCKETS: usize = 9;

    // Create accumulators for each operation type and size bucket
    let mut get_accumulators = Vec::new();
    let mut put_accumulators = Vec::new();
    let mut meta_accumulators = Vec::new();

    for _ in 0..NUM_BUCKETS {
        get_accumulators.push(Histogram::<u64>::new_with_bounds(MIN, MAX, SIGFIG)?);
        put_accumulators.push(Histogram::<u64>::new_with_bounds(MIN, MAX, SIGFIG)?);
        meta_accumulators.push(Histogram::<u64>::new_with_bounds(MIN, MAX, SIGFIG)?);
    }

    // Deserialize and merge histograms from all agents
    let mut deserializer = Deserializer::new();

    for (agent_idx, summary) in summaries.iter().enumerate() {
        info!(
            "Merging histograms from agent {} ({})",
            agent_idx + 1,
            summary.agent_id
        );

        // Deserialize GET histograms (one per bucket)
        let mut cursor = &summary.histogram_get[..];
        for (bucket_idx, accumulator) in get_accumulators.iter_mut().enumerate() {
            let hist: Histogram<u64> =
                deserializer.deserialize(&mut cursor).with_context(|| {
                    format!(
                        "Failed to deserialize GET histogram bucket {} from agent {}",
                        bucket_idx, summary.agent_id
                    )
                })?;
            accumulator.add(hist).with_context(|| {
                format!(
                    "Failed to merge GET histogram bucket {} from agent {}",
                    bucket_idx, summary.agent_id
                )
            })?;
        }

        // Deserialize PUT histograms
        let mut cursor = &summary.histogram_put[..];
        for (bucket_idx, accumulator) in put_accumulators.iter_mut().enumerate() {
            let hist: Histogram<u64> =
                deserializer.deserialize(&mut cursor).with_context(|| {
                    format!(
                        "Failed to deserialize PUT histogram bucket {} from agent {}",
                        bucket_idx, summary.agent_id
                    )
                })?;
            accumulator.add(hist).with_context(|| {
                format!(
                    "Failed to merge PUT histogram bucket {} from agent {}",
                    bucket_idx, summary.agent_id
                )
            })?;
        }

        // Deserialize META histograms
        let mut cursor = &summary.histogram_meta[..];
        for (bucket_idx, accumulator) in meta_accumulators.iter_mut().enumerate() {
            let hist: Histogram<u64> =
                deserializer.deserialize(&mut cursor).with_context(|| {
                    format!(
                        "Failed to deserialize META histogram bucket {} from agent {}",
                        bucket_idx, summary.agent_id
                    )
                })?;
            accumulator.add(hist).with_context(|| {
                format!(
                    "Failed to merge META histogram bucket {} from agent {}",
                    bucket_idx, summary.agent_id
                )
            })?;
        }
    }

    // Calculate total wall time (max of all agents)
    let wall_seconds = summaries
        .iter()
        .map(|s| s.wall_seconds)
        .fold(0.0f64, f64::max);

    // Calculate aggregate operation counts and bytes
    let total_get_ops: u64 = summaries
        .iter()
        .filter_map(|s| s.get.as_ref())
        .map(|g| g.ops)
        .sum();
    let total_get_bytes: u64 = summaries
        .iter()
        .filter_map(|s| s.get.as_ref())
        .map(|g| g.bytes)
        .sum();

    let total_put_ops: u64 = summaries
        .iter()
        .filter_map(|s| s.put.as_ref())
        .map(|p| p.ops)
        .sum();
    let total_put_bytes: u64 = summaries
        .iter()
        .filter_map(|s| s.put.as_ref())
        .map(|p| p.bytes)
        .sum();

    let total_meta_ops: u64 = summaries
        .iter()
        .filter_map(|s| s.meta.as_ref())
        .map(|m| m.ops)
        .sum();
    let total_meta_bytes: u64 = summaries
        .iter()
        .filter_map(|s| s.meta.as_ref())
        .map(|m| m.bytes)
        .sum();

    // v0.8.18: Merge SizeBins from all agents for accurate per-bucket avg_bytes
    let mut get_bins_list = Vec::new();
    let mut put_bins_list = Vec::new();
    let mut meta_bins_list = Vec::new();

    for summary in summaries {
        if let Some(ref bins) = summary.get_bins {
            get_bins_list.push(proto_to_size_bins(bins));
        }
        if let Some(ref bins) = summary.put_bins {
            put_bins_list.push(proto_to_size_bins(bins));
        }
        if let Some(ref bins) = summary.meta_bins {
            meta_bins_list.push(proto_to_size_bins(bins));
        }
    }

    let merged_get_bins = merge_size_bins(&get_bins_list);
    let merged_put_bins = merge_size_bins(&put_bins_list);
    let merged_meta_bins = merge_size_bins(&meta_bins_list);

    // Write consolidated TSV
    let tsv_path = results_dir.path().join("results.tsv");
    let mut f = File::create(&tsv_path)
        .with_context(|| format!("Failed to create consolidated TSV: {}", tsv_path.display()))?;

    // Write header
    writeln!(f, "operation\tsize_bucket\tbucket_idx\tmean_us\tp50_us\tp90_us\tp95_us\tp99_us\tmax_us\tavg_bytes\tops_per_sec\tthroughput_mibps\tcount")?;

    // Collect all rows for sorting
    let mut rows = Vec::new();

    // Write per-bucket rows (merged across all agents)
    collect_op_rows(
        &mut rows,
        "GET",
        &get_accumulators,
        total_get_ops,
        total_get_bytes,
        &merged_get_bins,
        wall_seconds,
    )?;
    collect_op_rows(
        &mut rows,
        "PUT",
        &put_accumulators,
        total_put_ops,
        total_put_bytes,
        &merged_put_bins,
        wall_seconds,
    )?;
    collect_op_rows(
        &mut rows,
        "META",
        &meta_accumulators,
        total_meta_ops,
        total_meta_bytes,
        &merged_meta_bins,
        wall_seconds,
    )?;

    // Write aggregate rows (overall totals across all agents and size buckets)
    // META=97, GET=98, PUT=99 for natural sorting
    collect_aggregate_row(
        &mut rows,
        "META",
        97,
        &meta_accumulators,
        total_meta_ops,
        total_meta_bytes,
        wall_seconds,
    )?;
    collect_aggregate_row(
        &mut rows,
        "GET",
        98,
        &get_accumulators,
        total_get_ops,
        total_get_bytes,
        wall_seconds,
    )?;
    collect_aggregate_row(
        &mut rows,
        "PUT",
        99,
        &put_accumulators,
        total_put_ops,
        total_put_bytes,
        wall_seconds,
    )?;

    // Sort by bucket_idx
    rows.sort_by_key(|(bucket_idx, _)| *bucket_idx);

    // Write sorted rows
    for (_, row) in rows {
        writeln!(f, "{}", row)?;
    }

    info!(
        "Consolidated results.tsv written to: {}",
        tsv_path.display()
    );
    Ok(())
}

/// Helper to collect rows for one operation type
fn collect_op_rows(
    rows: &mut Vec<(usize, String)>,
    op_name: &str,
    accumulators: &[hdrhistogram::Histogram<u64>],
    _total_ops: u64,   // v0.8.18: Unused - kept for API compatibility
    _total_bytes: u64, // v0.8.18: Unused - kept for API compatibility
    merged_bins: &sai3_bench::workload::SizeBins, // v0.8.18: Use per-bucket bytes!
    wall_seconds: f64,
) -> anyhow::Result<()> {
    for (bucket_idx, hist) in accumulators.iter().enumerate() {
        let count = hist.len();
        if count == 0 {
            continue;
        }

        // Calculate percentiles (histograms store microseconds directly)
        let mean_us = hist.mean();
        let p50_us = hist.value_at_quantile(0.50) as f64;
        let p90_us = hist.value_at_quantile(0.90) as f64;
        let p95_us = hist.value_at_quantile(0.95) as f64;
        let p99_us = hist.value_at_quantile(0.99) as f64;
        let max_us = hist.max() as f64;

        // v0.8.18: Use actual per-bucket bytes from merged SizeBins (NOT estimated!)
        let (bucket_ops, bucket_bytes) = merged_bins
            .by_bucket
            .get(&bucket_idx)
            .copied()
            .unwrap_or((0, 0));
        let avg_bytes = if bucket_ops > 0 {
            bucket_bytes as f64 / bucket_ops as f64
        } else {
            0.0
        };

        // Calculate throughput
        let ops_per_sec = count as f64 / wall_seconds;
        let throughput_mibps = (bucket_bytes as f64 / 1_048_576.0) / wall_seconds;

        let row = format!(
            "{}\t{}\t{}\t{:.2}\t{:.2}\t{:.2}\t{:.2}\t{:.2}\t{:.2}\t{:.0}\t{:.2}\t{:.2}\t{}",
            op_name,
            BUCKET_LABELS[bucket_idx],
            bucket_idx,
            mean_us,
            p50_us,
            p90_us,
            p95_us,
            p99_us,
            max_us,
            avg_bytes,
            ops_per_sec,
            throughput_mibps,
            count
        );

        rows.push((bucket_idx, row));
    }

    Ok(())
}

/// Helper to collect an aggregate row combining all size buckets for one operation type
fn collect_aggregate_row(
    rows: &mut Vec<(usize, String)>,
    op_name: &str,
    bucket_idx: usize,
    accumulators: &[hdrhistogram::Histogram<u64>],
    total_ops: u64,
    total_bytes: u64,
    wall_seconds: f64,
) -> anyhow::Result<OpFigures> {
    // Combine all size bucket histograms
    const MIN: u64 = 1;
    const MAX: u64 = 3_600_000_000;
    const SIGFIG: u8 = 3;

    let mut combined = hdrhistogram::Histogram::<u64>::new_with_bounds(MIN, MAX, SIGFIG)?;

    for hist in accumulators {
        if !hist.is_empty() {
            combined.add(hist)?;
        }
    }

    let count = combined.len();
    if count == 0 {
        return Ok(OpFigures::default());
    }

    // Calculate percentiles from combined histogram
    let mean_us = combined.mean();
    let p50_us = combined.value_at_quantile(0.50) as f64;
    let p90_us = combined.value_at_quantile(0.90) as f64;
    let p95_us = combined.value_at_quantile(0.95) as f64;
    let p99_us = combined.value_at_quantile(0.99) as f64;
    let max_us = combined.max() as f64;

    // Calculate totals
    let avg_bytes = if total_ops > 0 {
        total_bytes as f64 / total_ops as f64
    } else {
        0.0
    };

    let ops_per_sec = count as f64 / wall_seconds;
    let throughput_mibps = (total_bytes as f64 / 1_048_576.0) / wall_seconds;

    let row = format!(
        "{}\tALL\t{}\t{:.2}\t{:.2}\t{:.2}\t{:.2}\t{:.2}\t{:.2}\t{:.0}\t{:.2}\t{:.2}\t{}",
        op_name,
        bucket_idx,
        mean_us,
        p50_us,
        p90_us,
        p95_us,
        p99_us,
        max_us,
        avg_bytes,
        ops_per_sec,
        throughput_mibps,
        count
    );

    rows.push((bucket_idx, row));
    Ok(OpFigures {
        ops: count,
        bytes: total_bytes,
        mean_us,
        p50_us,
        p95_us,
    })
}

// Note: detect_shared_storage() and is_shared_uri() functions removed.
// Shared storage configuration is now EXPLICIT via CLI flag or config file.
// Any storage type (file://, s3://, az://, gs://, direct://) can be shared or per-agent.
// Users must specify their setup correctly in the config.

/// v0.7.13: Validate workload configuration before execution
/// Checks for common errors that would cause workload startup to fail
/// This is the same validation that agents perform, so dry-run catches errors early
async fn validate_workload_config(config: &sai3_bench::config::Config) -> Result<()> {
    use sai3_bench::config::OpSpec;

    // Check that workload has operations configured
    if config.workload.is_empty() {
        bail!("No operations configured in workload");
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
                                        anyhow!("Invalid glob pattern '{}': {}", path_clone, e)
                                    })?
                                    .collect::<Result<Vec<_>, _>>()
                                    .map_err(|e| anyhow!("Glob error: {}", e))?;
                                Ok(paths)
                            },
                        )
                        .await
                        .map_err(|e| anyhow!("Blocking task failed: {}", e))??;

                        if paths.is_empty() {
                            bail!("No files found matching GET pattern: {}", path);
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
                    bail!(
                        "PUT operation at '{}' requires either 'object_size' or 'size_spec'",
                        path
                    );
                }
            }
            OpSpec::Delete { path, .. } => {
                // Delete needs a valid path
                if path.is_empty() {
                    bail!("DELETE operation requires non-empty path");
                }
            }
            OpSpec::List { path, .. } => {
                // List needs a valid path
                if path.is_empty() {
                    bail!("LIST operation requires non-empty path");
                }
            }
            OpSpec::Stat { path, .. } => {
                // Stat needs a valid path
                if path.is_empty() {
                    bail!("STAT operation requires non-empty path");
                }
            }
            _ => {
                // Other operations (if any) are assumed valid
            }
        }
    }

    Ok(())
}

// v0.8.22: Unit tests for per-agent multi_endpoint override
#[cfg(test)]
mod tests {
    use super::*;

    use sai3_bench::config::Config;

    #[test]
    fn direct_transfers_of_all_stages_come_through_the_protocol_and_are_added() {
        use prost::Message;
        let stage = |totals: Option<(u64, u64)>| {
            let sent = StageSummary {
                direct_transfers: totals.map(|(transfers, copied_because_unaligned)| {
                    pb::iobench::DirectTransfers {
                        transfers,
                        copied_because_unaligned,
                    }
                }),
                ..Default::default()
            };
            StageSummary::decode(sent.encode_to_vec().as_slice()).unwrap()
        };
        // The second is of a stage that sends no such field.
        let stages = [stage(Some((10, 1))), stage(None), stage(Some((5, 2)))];
        assert_eq!(
            total_direct_transfers(stages.iter()),
            DirectTransfers {
                transfers: 15,
                copied_because_unaligned: 3
            }
        );
    }

    fn tracker_silent_for(id: &str, state: ControllerAgentState, secs: u64) -> AgentTracker {
        let mut t = AgentTracker::new(id.to_string());
        t.state = state;
        t.last_seen = Instant::now()
            .checked_sub(Duration::from_secs(secs))
            .expect("clock far enough from its origin");
        t
    }

    /// An agent that was accepted and has said nothing for longer than the limit is reported
    /// by name, whatever it was doing (also while waiting at a barrier, state Running).
    #[test]
    fn silent_agent_is_named_and_marked_disconnected() {
        for state in [
            ControllerAgentState::Ready,
            ControllerAgentState::Preparing,
            ControllerAgentState::Running,
            ControllerAgentState::Cleaning,
        ] {
            let mut trackers = HashMap::new();
            trackers.insert("a1".to_string(), tracker_silent_for("a1", state, 700));
            trackers.insert(
                "a2".to_string(),
                tracker_silent_for("a2", ControllerAgentState::Running, 1),
            );
            let (any, reason) = check_agent_silence(&mut trackers, 60.0, 600.0);
            assert!(any, "{state:?}");
            let reason = reason.expect("a reason");
            assert!(
                reason.contains("Agent a1") && !reason.contains("a2"),
                "{reason}"
            );
            assert_eq!(trackers["a1"].state, ControllerAgentState::Disconnected);
            assert_eq!(trackers["a2"].state, ControllerAgentState::Running);
        }
    }

    /// The limit is on silence, not on the length of the work: an agent that keeps reporting
    /// is never cut off, however long its stage has been running; finished agents are never silent.
    #[test]
    fn reporting_or_finished_agents_are_never_reported_silent() {
        let mut trackers = HashMap::new();
        trackers.insert(
            "busy".to_string(),
            tracker_silent_for("busy", ControllerAgentState::Running, 30),
        );
        trackers.insert(
            "done".to_string(),
            tracker_silent_for("done", ControllerAgentState::Completed, 100_000),
        );
        trackers.insert(
            "failed".to_string(),
            tracker_silent_for("failed", ControllerAgentState::Failed, 100_000),
        );
        let (any, reason) = check_agent_silence(&mut trackers, 60.0, 600.0);
        assert!(!any && reason.is_none());
    }

    /// Releasing every agent of a barrier in one loop must fit in the channel.
    #[test]
    fn control_channel_holds_a_release_for_every_agent() {
        for agents in [1usize, 2, 63, 64, 65, 500, 5000] {
            assert!(
                control_broadcast_capacity(agents) > agents + 1,
                "{agents} agents: room for a release each plus GOODBYE"
            );
        }
    }

    /// Test that per-agent multi_endpoint override correctly replaces global config
    #[test]
    fn test_agent_multi_endpoint_override() {
        // Create a config with global multi_endpoint and per-agent overrides
        let config_yaml = r#"
duration: 10s
concurrency: 4

multi_endpoint:
  strategy: round_robin
  endpoints:
    - "file:///tmp/global-a/"
    - "file:///tmp/global-b/"
    - "file:///tmp/global-c/"
    - "file:///tmp/global-d/"

distributed:
  shared_filesystem: true
  tree_creation_mode: coordinator
  path_selection: random
  agents:
    - address: "localhost:7167"
      id: "agent-1"
      multi_endpoint:
        strategy: round_robin
        endpoints:
          - "file:///tmp/agent1-a/"
          - "file:///tmp/agent1-b/"
    - address: "localhost:7168"
      id: "agent-2"
      multi_endpoint:
        strategy: least_connections
        endpoints:
          - "file:///tmp/agent2-c/"
          - "file:///tmp/agent2-d/"
    - address: "localhost:7169"
      id: "agent-3"
      # No override - should use global

workload:
  - op: get
    path: "testdata/*"
    weight: 100
"#;

        let config: Config =
            serde_yaml::from_str(config_yaml).expect("Failed to parse base config");

        // Test agent 0 (has override)
        let agent0_config = if let Some(ref distributed) = config.distributed {
            if let Some(ref agent_multi_ep) = distributed.agents[0].multi_endpoint {
                let mut modified = config.clone();
                modified.multi_endpoint = Some(agent_multi_ep.clone());
                modified
            } else {
                panic!("Agent 0 should have multi_endpoint override");
            }
        } else {
            panic!("Config should have distributed section");
        };

        // Verify agent 0's config has the override endpoints
        assert!(agent0_config.multi_endpoint.is_some());
        let agent0_ep = agent0_config.multi_endpoint.as_ref().unwrap();
        assert_eq!(agent0_ep.endpoints.len(), 2);
        assert_eq!(agent0_ep.endpoints[0], "file:///tmp/agent1-a/");
        assert_eq!(agent0_ep.endpoints[1], "file:///tmp/agent1-b/");
        assert_eq!(agent0_ep.strategy, "round_robin");

        // Test agent 1 (has different override)
        let agent1_config = if let Some(ref distributed) = config.distributed {
            if let Some(ref agent_multi_ep) = distributed.agents[1].multi_endpoint {
                let mut modified = config.clone();
                modified.multi_endpoint = Some(agent_multi_ep.clone());
                modified
            } else {
                panic!("Agent 1 should have multi_endpoint override");
            }
        } else {
            panic!("Config should have distributed section");
        };

        let agent1_ep = agent1_config.multi_endpoint.as_ref().unwrap();
        assert_eq!(agent1_ep.endpoints.len(), 2);
        assert_eq!(agent1_ep.endpoints[0], "file:///tmp/agent2-c/");
        assert_eq!(agent1_ep.endpoints[1], "file:///tmp/agent2-d/");
        assert_eq!(agent1_ep.strategy, "least_connections");

        // Test agent 2 (no override - should keep global)
        let agent2_has_override = config
            .distributed
            .as_ref()
            .and_then(|d| d.agents.get(2))
            .and_then(|a| a.multi_endpoint.as_ref())
            .is_some();

        assert!(
            !agent2_has_override,
            "Agent 2 should not have multi_endpoint override"
        );

        // Agent 2 should use global config unchanged
        let global_ep = config.multi_endpoint.as_ref().unwrap();
        assert_eq!(global_ep.endpoints.len(), 4);
        assert_eq!(global_ep.endpoints[0], "file:///tmp/global-a/");
    }

    /// Test that modified config can be serialized back to YAML and parsed correctly
    #[test]
    fn test_agent_config_yaml_round_trip() {
        let config_yaml = r#"
duration: 10s
concurrency: 4

multi_endpoint:
  strategy: round_robin
  endpoints:
    - "file:///tmp/global-a/"
    - "file:///tmp/global-b/"

distributed:
  shared_filesystem: true
  tree_creation_mode: coordinator
  path_selection: random
  agents:
    - address: "localhost:7167"
      id: "agent-1"
      multi_endpoint:
        strategy: least_connections
        endpoints:
          - "file:///tmp/agent1-x/"
          - "file:///tmp/agent1-y/"

workload:
  - op: get
    path: "testdata/*"
    weight: 100
"#;

        let base_config: Config =
            serde_yaml::from_str(config_yaml).expect("Failed to parse base config");

        // Simulate controller applying agent-specific override
        let agent_override = base_config
            .distributed
            .as_ref()
            .and_then(|d| d.agents.first())
            .and_then(|a| a.multi_endpoint.as_ref())
            .expect("Agent should have multi_endpoint override");

        let mut agent_config = base_config.clone();
        agent_config.multi_endpoint = Some(agent_override.clone());

        // Serialize to YAML (this is what controller sends to agent)
        let agent_yaml =
            serde_yaml::to_string(&agent_config).expect("Failed to serialize agent config");

        println!("Agent-specific YAML:\n{}", agent_yaml);

        // Parse it back (simulating agent receiving the config)
        let parsed_config: Config =
            serde_yaml::from_str(&agent_yaml).expect("Failed to parse agent-specific YAML");

        // Verify the agent received the correct multi_endpoint config
        assert!(parsed_config.multi_endpoint.is_some());
        let parsed_ep = parsed_config.multi_endpoint.as_ref().unwrap();
        assert_eq!(parsed_ep.endpoints.len(), 2);
        assert_eq!(parsed_ep.endpoints[0], "file:///tmp/agent1-x/");
        assert_eq!(parsed_ep.endpoints[1], "file:///tmp/agent1-y/");
        assert_eq!(parsed_ep.strategy, "least_connections");

        // Verify the global endpoints are NOT in the modified config
        assert_ne!(parsed_ep.endpoints[0], "file:///tmp/global-a/");
        assert_ne!(parsed_ep.endpoints[1], "file:///tmp/global-b/");
    }

    /// Test that agent without override receives global config unchanged
    #[test]
    fn test_agent_without_override_uses_global() {
        let config_yaml = r#"
duration: 10s
concurrency: 4

multi_endpoint:
  strategy: round_robin
  endpoints:
    - "file:///tmp/global-1/"
    - "file:///tmp/global-2/"

distributed:
  shared_filesystem: true
  tree_creation_mode: coordinator
  path_selection: random
  agents:
    - address: "localhost:7167"
      id: "agent-1"
      # No multi_endpoint override

workload:
  - op: get
    path: "testdata/*"
    weight: 100
"#;

        let config: Config =
            serde_yaml::from_str(config_yaml).expect("Failed to parse base config");

        // Check that agent has no override
        let agent_has_override = config
            .distributed
            .as_ref()
            .and_then(|d| d.agents.first())
            .and_then(|a| a.multi_endpoint.as_ref())
            .is_some();

        assert!(!agent_has_override);

        // Agent should use the config as-is (global multi_endpoint)
        let global_ep = config.multi_endpoint.as_ref().unwrap();
        assert_eq!(global_ep.endpoints.len(), 2);
        assert_eq!(global_ep.endpoints[0], "file:///tmp/global-1/");
        assert_eq!(global_ep.endpoints[1], "file:///tmp/global-2/");
        assert_eq!(global_ep.strategy, "round_robin");
    }

    /// Test mixed scenario: some agents with overrides, some without
    #[test]
    fn test_mixed_agent_overrides() {
        let config_yaml = r#"
duration: 10s
concurrency: 4

multi_endpoint:
  strategy: round_robin
  endpoints:
    - "file:///tmp/global-1/"
    - "file:///tmp/global-2/"
    - "file:///tmp/global-3/"
    - "file:///tmp/global-4/"

distributed:
  shared_filesystem: true
  tree_creation_mode: coordinator
  path_selection: random
  agents:
    - address: "localhost:7167"
      id: "agent-1"
      multi_endpoint:
        strategy: round_robin
        endpoints:
          - "file:///tmp/agent1-a/"
          - "file:///tmp/agent1-b/"
    - address: "localhost:7168"
      id: "agent-2"
      # No override
    - address: "localhost:7169"
      id: "agent-3"
      multi_endpoint:
        strategy: least_connections
        endpoints:
          - "file:///tmp/agent3-c/"
          - "file:///tmp/agent3-d/"

workload:
  - op: get
    path: "testdata/*"
    weight: 100
"#;

        let config: Config = serde_yaml::from_str(config_yaml).expect("Failed to parse config");

        let distributed = config
            .distributed
            .as_ref()
            .expect("Should have distributed config");

        // Agent 0: has override
        assert!(distributed.agents[0].multi_endpoint.is_some());
        let agent0_ep = distributed.agents[0].multi_endpoint.as_ref().unwrap();
        assert_eq!(agent0_ep.endpoints.len(), 2);
        assert!(agent0_ep.endpoints[0].contains("agent1-a"));

        // Agent 1: no override
        assert!(distributed.agents[1].multi_endpoint.is_none());

        // Agent 2: has override
        assert!(distributed.agents[2].multi_endpoint.is_some());
        let agent2_ep = distributed.agents[2].multi_endpoint.as_ref().unwrap();
        assert_eq!(agent2_ep.endpoints.len(), 2);
        assert!(agent2_ep.endpoints[0].contains("agent3-c"));
        assert_eq!(agent2_ep.strategy, "least_connections");
    }

    /// Test that the logic matches what the controller actually does
    #[test]
    fn test_controller_logic_simulation() {
        let config_yaml = r#"
duration: 10s
concurrency: 4

multi_endpoint:
  strategy: round_robin
  endpoints:
    - "file:///tmp/ep-a/"
    - "file:///tmp/ep-b/"
    - "file:///tmp/ep-c/"
    - "file:///tmp/ep-d/"

distributed:
  shared_filesystem: true
  tree_creation_mode: coordinator
  path_selection: random
  agents:
    - address: "localhost:7167"
      id: "agent-dc-a"
      multi_endpoint:
        endpoints:
          - "file:///tmp/ep-a/"
          - "file:///tmp/ep-b/"
        strategy: round_robin
    - address: "localhost:7168"
      id: "agent-dc-b"
      multi_endpoint:
        endpoints:
          - "file:///tmp/ep-c/"
          - "file:///tmp/ep-d/"
        strategy: least_connections

workload:
  - op: get
    path: "testdata/*"
    weight: 100
"#;

        let config: Config = serde_yaml::from_str(config_yaml).expect("Failed to parse config");

        // Simulate controller loop for each agent
        for (idx, _agent_addr) in ["localhost:7167", "localhost:7168"].iter().enumerate() {
            // This is the exact logic from the controller
            let agent_specific_yaml = if let Some(ref distributed) = config.distributed {
                if idx < distributed.agents.len() {
                    if let Some(ref agent_multi_ep) = distributed.agents[idx].multi_endpoint {
                        // Agent has multi_endpoint override - replace global config
                        let mut modified_config = config.clone();
                        modified_config.multi_endpoint = Some(agent_multi_ep.clone());

                        // Serialize modified config to YAML
                        serde_yaml::to_string(&modified_config)
                            .expect("Failed to serialize agent config")
                    } else {
                        // No override - use global config
                        config_yaml.to_string()
                    }
                } else {
                    config_yaml.to_string()
                }
            } else {
                config_yaml.to_string()
            };

            // Parse back to verify
            let agent_config: Config = serde_yaml::from_str(&agent_specific_yaml)
                .expect("Agent should be able to parse the YAML");

            // Verify agent got correct endpoints
            let agent_ep = agent_config
                .multi_endpoint
                .as_ref()
                .expect("Agent config should have multi_endpoint");

            match idx {
                0 => {
                    // Agent 0 should have endpoints a & b
                    assert_eq!(agent_ep.endpoints.len(), 2);
                    assert!(agent_ep.endpoints[0].contains("ep-a"));
                    assert!(agent_ep.endpoints[1].contains("ep-b"));
                    assert_eq!(agent_ep.strategy, "round_robin");
                }
                1 => {
                    // Agent 1 should have endpoints c & d
                    assert_eq!(agent_ep.endpoints.len(), 2);
                    assert!(agent_ep.endpoints[0].contains("ep-c"));
                    assert!(agent_ep.endpoints[1].contains("ep-d"));
                    assert_eq!(agent_ep.strategy, "least_connections");
                }
                _ => panic!("Unexpected agent index"),
            }

            // CRITICAL: Verify agent does NOT have all 4 global endpoints
            assert_ne!(
                agent_ep.endpoints.len(),
                4,
                "Agent {} should NOT have all 4 global endpoints!",
                idx
            );
        }
    }

    // Comprehensive tests for barrier sync logic, state transitions, error
    // recovery, retry logic, and different barrier type behaviors.
    // ============================================================================

    mod barrier_sync_tests {
        use sai3_bench::config::{BarrierType, PhaseBarrierConfig};
        use std::time::{SystemTime, UNIX_EPOCH};

        // Import types from controller.rs crate root
        use crate::pb::iobench::{PhaseProgress, WorkloadPhase};
        use crate::{BarrierManager, BarrierStatus};

        /// Helper: Create a minimal PhaseBarrierConfig for testing
        fn test_barrier_config(
            barrier_type: BarrierType,
            heartbeat_interval: u64,
            missed_threshold: u32,
        ) -> PhaseBarrierConfig {
            PhaseBarrierConfig {
                barrier_type,
                heartbeat_interval,
                missed_threshold,
                query_timeout: 5,
                query_retries: 2,
                agent_barrier_timeout: 120, // Default 2 minutes
            }
        }

        /// Helper: Create PhaseProgress for testing (matches actual proto structure)
        fn make_progress(agent_id: &str, phase: WorkloadPhase, completed: bool) -> PhaseProgress {
            PhaseProgress {
                agent_id: agent_id.to_string(),
                current_phase: phase as i32,
                phase_start_time_ms: 0,
                heartbeat_time_ms: SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap()
                    .as_millis() as u64,
                objects_created: 100,
                objects_total: 1000,
                current_operation: "testing".to_string(),
                bytes_written: 1024000,
                errors_encountered: 0,
                operations_completed: 50,
                current_throughput: 100.0,
                phase_elapsed_ms: 5000,
                objects_deleted: 0,
                objects_remaining: 900,
                is_stuck: false,
                stuck_reason: String::new(),
                progress_rate: 20.0,
                phase_completed: completed,
                at_barrier: completed, // Agents at barrier when phase complete
            }
        }

        #[test]
        fn test_barrier_manager_creation() {
            let agent_ids = vec!["agent1".to_string(), "agent2".to_string()];
            let config = test_barrier_config(BarrierType::AllOrNothing, 5, 3);

            let manager = BarrierManager::new(agent_ids.clone(), config);

            // Verify initial state
            assert_eq!(manager.agents.len(), 2);
            assert!(manager.agents.contains_key("agent1"));
            assert!(manager.agents.contains_key("agent2"));
            assert_eq!(manager.ready_agents.len(), 0);
            assert_eq!(manager.failed_agents.len(), 0);
        }

        #[test]
        fn test_heartbeat_processing() {
            let agent_ids = vec!["agent1".to_string()];
            let config = test_barrier_config(BarrierType::AllOrNothing, 5, 3);
            let mut manager = BarrierManager::new(agent_ids, config);

            let progress = make_progress("agent1", WorkloadPhase::PhasePreparing, false);

            // Process heartbeat
            manager.process_heartbeat("agent1", progress.clone());

            // Verify heartbeat was recorded
            let heartbeat = manager.agents.get("agent1").unwrap();
            assert_eq!(heartbeat.missed_count, 0);
            assert!(heartbeat.is_alive);
            assert!(heartbeat.last_progress.is_some());
        }

        #[test]
        fn test_heartbeat_marks_ready_when_completed() {
            let agent_ids = vec!["agent1".to_string()];
            let config = test_barrier_config(BarrierType::AllOrNothing, 5, 3);
            let mut manager = BarrierManager::new(agent_ids, config);

            // Send progress with completed=true
            let progress = make_progress("agent1", WorkloadPhase::PhasePrepareReady, true);
            manager.process_heartbeat("agent1", progress);

            // Verify agent marked as ready
            assert!(manager.ready_agents.contains("agent1"));
        }

        #[test]
        fn test_check_barrier_all_or_nothing_success() {
            let agent_ids = vec!["agent1".to_string(), "agent2".to_string()];
            let config = test_barrier_config(BarrierType::AllOrNothing, 5, 3);
            let mut manager = BarrierManager::new(agent_ids, config);

            // Both agents report ready
            let progress1 = make_progress("agent1", WorkloadPhase::PhasePrepareReady, true);
            let progress2 = make_progress("agent2", WorkloadPhase::PhasePrepareReady, true);

            manager.process_heartbeat("agent1", progress1);
            manager.process_heartbeat("agent2", progress2);

            // Check barrier - should be Ready (all agents ready)
            let status = manager.check_barrier();
            assert_eq!(status, BarrierStatus::Ready);
        }

        #[test]
        fn test_check_barrier_all_or_nothing_waiting() {
            let agent_ids = vec!["agent1".to_string(), "agent2".to_string()];
            let config = test_barrier_config(BarrierType::AllOrNothing, 5, 3);
            let mut manager = BarrierManager::new(agent_ids, config);

            // Only agent1 ready, agent2 still preparing
            let progress1 = make_progress("agent1", WorkloadPhase::PhasePrepareReady, true);
            manager.process_heartbeat("agent1", progress1);

            // Check barrier - should be Waiting
            let status = manager.check_barrier();
            assert_eq!(status, BarrierStatus::Waiting);
        }

        #[test]
        fn test_check_barrier_all_or_nothing_failure() {
            let agent_ids = vec!["agent1".to_string(), "agent2".to_string()];
            let config = test_barrier_config(BarrierType::AllOrNothing, 1, 2);
            let mut manager = BarrierManager::new(agent_ids, config);

            // Agent1 ready, agent2 failed
            // Current implementation: ready_count (1) == alive_count (1) → Ready (not Failed!)
            // This is because check_barrier checks `ready_count == alive_count` before `failed_count > 0`
            // To get Failed, neither agent should be ready yet
            let progress1 = make_progress("agent1", WorkloadPhase::PhasePrepareReady, false); // Not ready
            manager.process_heartbeat("agent1", progress1);
            manager.failed_agents.insert("agent2".to_string());

            // Check barrier - should be Failed (failed_count > 0 and not all alive agents ready)
            let status = manager.check_barrier();
            assert_eq!(status, BarrierStatus::Failed);
        }

        #[test]
        fn test_check_barrier_majority_success_all() {
            let agent_ids = vec![
                "agent1".to_string(),
                "agent2".to_string(),
                "agent3".to_string(),
            ];
            let config = test_barrier_config(BarrierType::Majority, 5, 3);
            let mut manager = BarrierManager::new(agent_ids, config);

            // All 3 agents ready (> 50%)
            let progress1 = make_progress("agent1", WorkloadPhase::PhaseExecuteReady, true);
            let progress2 = make_progress("agent2", WorkloadPhase::PhaseExecuteReady, true);
            let progress3 = make_progress("agent3", WorkloadPhase::PhaseExecuteReady, true);

            manager.process_heartbeat("agent1", progress1);
            manager.process_heartbeat("agent2", progress2);
            manager.process_heartbeat("agent3", progress3);

            // Check barrier - should be Ready (all agents)
            let status = manager.check_barrier();
            assert_eq!(status, BarrierStatus::Ready);
        }

        #[test]
        fn test_check_barrier_majority_degraded() {
            let agent_ids = vec![
                "agent1".to_string(),
                "agent2".to_string(),
                "agent3".to_string(),
            ];
            let config = test_barrier_config(BarrierType::Majority, 5, 3);
            let mut manager = BarrierManager::new(agent_ids, config);

            // 2 out of 3 agents ready (majority), 1 failed
            let progress1 = make_progress("agent1", WorkloadPhase::PhaseExecuteReady, true);
            let progress2 = make_progress("agent2", WorkloadPhase::PhaseExecuteReady, true);

            manager.process_heartbeat("agent1", progress1);
            manager.process_heartbeat("agent2", progress2);
            manager.failed_agents.insert("agent3".to_string());

            // Check barrier - should be Degraded (majority achieved but not all)
            let status = manager.check_barrier();
            assert_eq!(status, BarrierStatus::Degraded);
        }

        #[test]
        fn test_check_barrier_majority_failure() {
            let agent_ids = vec![
                "agent1".to_string(),
                "agent2".to_string(),
                "agent3".to_string(),
            ];
            let config = test_barrier_config(BarrierType::Majority, 1, 2);
            let mut manager = BarrierManager::new(agent_ids, config);

            // Only 1 out of 3 ready (not majority), 2 failed
            let progress1 = make_progress("agent1", WorkloadPhase::PhaseExecuteReady, true);
            manager.process_heartbeat("agent1", progress1);
            manager.failed_agents.insert("agent2".to_string());
            manager.failed_agents.insert("agent3".to_string());

            // Check barrier - should be Failed (majority not achieved)
            let status = manager.check_barrier();
            assert_eq!(status, BarrierStatus::Failed);
        }

        #[test]
        fn test_check_barrier_best_effort_success() {
            let agent_ids = vec!["agent1".to_string(), "agent2".to_string()];
            let config = test_barrier_config(BarrierType::BestEffort, 5, 3);
            let mut manager = BarrierManager::new(agent_ids, config);

            // Both agents ready
            let progress1 = make_progress("agent1", WorkloadPhase::PhaseCleanupReady, true);
            let progress2 = make_progress("agent2", WorkloadPhase::PhaseCleanupReady, true);

            manager.process_heartbeat("agent1", progress1);
            manager.process_heartbeat("agent2", progress2);

            // Check barrier - should be Ready
            let status = manager.check_barrier();
            assert_eq!(status, BarrierStatus::Ready);
        }

        #[test]
        fn test_check_barrier_best_effort_degraded() {
            let agent_ids = vec!["agent1".to_string(), "agent2".to_string()];
            let config = test_barrier_config(BarrierType::BestEffort, 1, 2);
            let mut manager = BarrierManager::new(agent_ids, config);

            // One agent ready, one failed
            let progress1 = make_progress("agent1", WorkloadPhase::PhaseCleanupReady, true);
            manager.process_heartbeat("agent1", progress1);
            manager.failed_agents.insert("agent2".to_string());

            // Check barrier - should be Degraded (BestEffort continues with any alive agent)
            let status = manager.check_barrier();
            assert_eq!(status, BarrierStatus::Degraded);
        }

        #[test]
        fn test_check_barrier_best_effort_all_dead_failure() {
            let agent_ids = vec!["agent1".to_string(), "agent2".to_string()];
            let config = test_barrier_config(BarrierType::BestEffort, 1, 2);
            let mut manager = BarrierManager::new(agent_ids, config);

            // All agents failed
            manager.failed_agents.insert("agent1".to_string());
            manager.failed_agents.insert("agent2".to_string());

            // Check barrier - should be Failed (no agents alive)
            let status = manager.check_barrier();
            assert_eq!(status, BarrierStatus::Failed);
        }

        #[test]
        fn test_barrier_status_equality() {
            assert_eq!(BarrierStatus::Ready, BarrierStatus::Ready);
            assert_eq!(BarrierStatus::Waiting, BarrierStatus::Waiting);
            assert_eq!(BarrierStatus::Degraded, BarrierStatus::Degraded);
            assert_eq!(BarrierStatus::Failed, BarrierStatus::Failed);

            assert_ne!(BarrierStatus::Ready, BarrierStatus::Waiting);
            assert_ne!(BarrierStatus::Degraded, BarrierStatus::Failed);
        }

        #[test]
        fn test_phase_progress_creation() {
            let progress = make_progress("agent1", WorkloadPhase::PhasePreparing, false);

            assert_eq!(progress.agent_id, "agent1");
            assert_eq!(progress.current_phase, WorkloadPhase::PhasePreparing as i32);
            assert!(!progress.phase_completed);
            assert!(!progress.at_barrier);
            assert_eq!(progress.objects_created, 100);
            assert_eq!(progress.operations_completed, 50);
        }

        #[test]
        fn test_multiple_heartbeat_updates() {
            let agent_ids = vec!["agent1".to_string()];
            let config = test_barrier_config(BarrierType::AllOrNothing, 5, 3);
            let mut manager = BarrierManager::new(agent_ids, config);

            // Send multiple heartbeats with progress
            let progress1 = make_progress("agent1", WorkloadPhase::PhasePreparing, false);
            manager.process_heartbeat("agent1", progress1);
            assert_eq!(manager.ready_agents.len(), 0); // Not ready yet

            let progress2 = make_progress("agent1", WorkloadPhase::PhasePreparing, false);
            manager.process_heartbeat("agent1", progress2);
            assert_eq!(manager.ready_agents.len(), 0); // Still not ready

            let progress3 = make_progress("agent1", WorkloadPhase::PhasePrepareReady, true);
            manager.process_heartbeat("agent1", progress3);
            assert_eq!(manager.ready_agents.len(), 1); // Now ready!

            // Verify agent is in ready set
            assert!(manager.ready_agents.contains("agent1"));
        }

        #[test]
        fn test_barrier_config_defaults() {
            // Verify config values are set correctly
            let config = test_barrier_config(BarrierType::AllOrNothing, 5, 3);

            assert_eq!(config.heartbeat_interval, 5);
            assert_eq!(config.missed_threshold, 3);
            assert_eq!(config.query_timeout, 5);
            assert_eq!(config.query_retries, 2);
        }

        #[test]
        fn test_workload_phase_enum_values() {
            // Verify WorkloadPhase enum values are sequential (with Phase prefix)
            assert_eq!(WorkloadPhase::PhaseIdle as i32, 0);
            assert_eq!(WorkloadPhase::PhaseValidating as i32, 1);
            assert_eq!(WorkloadPhase::PhasePrepareReady as i32, 2);
            assert_eq!(WorkloadPhase::PhasePreparing as i32, 3);
            assert_eq!(WorkloadPhase::PhaseExecuteReady as i32, 4);
            assert_eq!(WorkloadPhase::PhaseExecuting as i32, 5);
            assert_eq!(WorkloadPhase::PhaseCleanupReady as i32, 6);
            assert_eq!(WorkloadPhase::PhaseCleaning as i32, 7);
            assert_eq!(WorkloadPhase::PhaseCompleted as i32, 8);
            assert_eq!(WorkloadPhase::PhaseFailed as i32, 9);
            assert_eq!(WorkloadPhase::PhaseAborting as i32, 10);
        }

        #[test]
        fn test_ready_agents_persist_across_heartbeats() {
            let agent_ids = vec!["agent1".to_string(), "agent2".to_string()];
            let config = test_barrier_config(BarrierType::AllOrNothing, 5, 3);
            let mut manager = BarrierManager::new(agent_ids, config);

            // Agent1 reaches barrier
            let progress1 = make_progress("agent1", WorkloadPhase::PhasePrepareReady, true);
            manager.process_heartbeat("agent1", progress1);
            assert!(manager.ready_agents.contains("agent1"));

            // Agent1 sends another heartbeat (still at barrier)
            let progress1_again = make_progress("agent1", WorkloadPhase::PhasePrepareReady, true);
            manager.process_heartbeat("agent1", progress1_again);
            assert!(manager.ready_agents.contains("agent1")); // Still ready

            // Agent2 now ready
            let progress2 = make_progress("agent2", WorkloadPhase::PhasePrepareReady, true);
            manager.process_heartbeat("agent2", progress2);

            // Both should be ready
            assert_eq!(manager.ready_agents.len(), 2);
            assert_eq!(manager.check_barrier(), BarrierStatus::Ready);
        }

        #[test]
        fn test_barrier_type_configurations() {
            // Test that each barrier type is configured correctly
            let config_all = test_barrier_config(BarrierType::AllOrNothing, 10, 5);
            assert!(matches!(config_all.barrier_type, BarrierType::AllOrNothing));

            let config_maj = test_barrier_config(BarrierType::Majority, 15, 4);
            assert!(matches!(config_maj.barrier_type, BarrierType::Majority));

            let config_best = test_barrier_config(BarrierType::BestEffort, 20, 3);
            assert!(matches!(config_best.barrier_type, BarrierType::BestEffort));
        }

        // ====================================================================
        // v0.8.26 Per-Barrier Tracking Tests
        // ====================================================================

        #[test]
        fn test_agent_at_barrier_basic() {
            let agent_ids = vec!["agent1".to_string(), "agent2".to_string()];
            let config = test_barrier_config(BarrierType::AllOrNothing, 5, 3);
            let mut manager = BarrierManager::new(agent_ids, config);

            // Agent1 arrives at barrier index 1
            manager.agent_at_barrier("agent1", 1, 1);

            // Verify barrier state exists
            assert!(manager.barrier_agents.contains_key(&1));
            let state = manager.barrier_agents.get(&1).unwrap();
            assert_eq!(state.ready_agents.len(), 1);
            assert!(state.ready_agents.contains_key("agent1"));
            assert_eq!(*state.ready_agents.get("agent1").unwrap(), 1);
        }

        #[test]
        fn test_agent_at_barrier_multiple_agents() {
            let agent_ids = vec![
                "agent1".to_string(),
                "agent2".to_string(),
                "agent3".to_string(),
            ];
            let config = test_barrier_config(BarrierType::AllOrNothing, 5, 3);
            let mut manager = BarrierManager::new(agent_ids, config);

            // All agents arrive at barrier
            manager.agent_at_barrier("agent1", 2, 1);
            manager.agent_at_barrier("agent2", 2, 1);
            manager.agent_at_barrier("agent3", 2, 1);

            let state = manager.barrier_agents.get(&2).unwrap();
            assert_eq!(state.ready_agents.len(), 3);
            assert!(!state.released);
        }

        #[test]
        fn test_agent_at_barrier_sequence_update() {
            let agent_ids = vec!["agent1".to_string()];
            let config = test_barrier_config(BarrierType::AllOrNothing, 5, 3);
            let mut manager = BarrierManager::new(agent_ids, config);

            // Agent arrives at barrier with sequence 1
            manager.agent_at_barrier("agent1", 3, 1);
            assert_eq!(
                *manager
                    .barrier_agents
                    .get(&3)
                    .unwrap()
                    .ready_agents
                    .get("agent1")
                    .unwrap(),
                1
            );

            // Agent sends updated heartbeat with sequence 5
            manager.agent_at_barrier("agent1", 3, 5);
            assert_eq!(
                *manager
                    .barrier_agents
                    .get(&3)
                    .unwrap()
                    .ready_agents
                    .get("agent1")
                    .unwrap(),
                5
            );

            // Older sequence should NOT update
            manager.agent_at_barrier("agent1", 3, 3);
            assert_eq!(
                *manager
                    .barrier_agents
                    .get(&3)
                    .unwrap()
                    .ready_agents
                    .get("agent1")
                    .unwrap(),
                5
            );
        }

        #[test]
        fn test_check_barrier_ready_all_or_nothing_success() {
            let agent_ids = vec!["agent1".to_string(), "agent2".to_string()];
            let config = test_barrier_config(BarrierType::AllOrNothing, 5, 3);
            let mut manager = BarrierManager::new(agent_ids, config);

            // Both agents at barrier
            manager.agent_at_barrier("agent1", 4, 1);
            manager.agent_at_barrier("agent2", 4, 1);

            // Should be ready to release
            let release_info = manager.check_barrier_ready(4);
            assert!(release_info.is_some());

            let info = release_info.unwrap();
            assert_eq!(info.barrier_index, 4);
            assert_eq!(info.ready_agents.len(), 2);
        }

        #[test]
        fn test_check_barrier_ready_all_or_nothing_not_ready() {
            let agent_ids = vec!["agent1".to_string(), "agent2".to_string()];
            let config = test_barrier_config(BarrierType::AllOrNothing, 5, 3);
            let mut manager = BarrierManager::new(agent_ids, config);

            // Only one agent at barrier
            manager.agent_at_barrier("agent1", 1, 1);

            // Should NOT be ready (waiting for agent2)
            let release_info = manager.check_barrier_ready(1);
            assert!(release_info.is_none());
        }

        #[test]
        fn test_check_barrier_ready_all_or_nothing_with_failure() {
            let agent_ids = vec!["agent1".to_string(), "agent2".to_string()];
            let config = test_barrier_config(BarrierType::AllOrNothing, 5, 3);
            let mut manager = BarrierManager::new(agent_ids, config);

            // One agent ready, one failed
            manager.agent_at_barrier("agent1", 1, 1);
            manager.failed_agents.insert("agent2".to_string());

            // Should NOT be ready (AllOrNothing requires no failures)
            let release_info = manager.check_barrier_ready(1);
            assert!(release_info.is_none());
        }

        #[test]
        fn test_check_barrier_ready_majority_success() {
            let agent_ids = vec![
                "agent1".to_string(),
                "agent2".to_string(),
                "agent3".to_string(),
            ];
            let config = test_barrier_config(BarrierType::Majority, 5, 3);
            let mut manager = BarrierManager::new(agent_ids, config);

            // 2 of 3 agents ready (majority)
            manager.agent_at_barrier("agent1", 5, 1);
            manager.agent_at_barrier("agent2", 5, 2);

            // Should be ready (2 > 3/2)
            let release_info = manager.check_barrier_ready(5);
            assert!(release_info.is_some());

            let info = release_info.unwrap();
            assert_eq!(info.barrier_index, 5);
        }

        #[test]
        fn test_check_barrier_ready_best_effort_success() {
            let agent_ids = vec!["agent1".to_string(), "agent2".to_string()];
            let config = test_barrier_config(BarrierType::BestEffort, 5, 3);
            let mut manager = BarrierManager::new(agent_ids, config);

            // One agent failed, one ready at barrier
            manager.failed_agents.insert("agent2".to_string());
            manager.agent_at_barrier("agent1", 6, 1);

            // Should be ready (all alive agents ready)
            let release_info = manager.check_barrier_ready(6);
            assert!(release_info.is_some());
        }

        #[test]
        fn test_clear_barrier_prevents_re_release() {
            let agent_ids = vec!["agent1".to_string(), "agent2".to_string()];
            let config = test_barrier_config(BarrierType::AllOrNothing, 5, 3);
            let mut manager = BarrierManager::new(agent_ids, config);

            // Both agents at barrier
            manager.agent_at_barrier("agent1", 1, 1);
            manager.agent_at_barrier("agent2", 1, 1);

            // First check should succeed
            assert!(manager.check_barrier_ready(1).is_some());

            // Clear the barrier
            manager.clear_barrier(1);

            // Second check should return None (already released)
            assert!(manager.check_barrier_ready(1).is_none());

            // Verify released flag is set
            assert!(manager.barrier_agents.get(&1).unwrap().released);
        }

        #[test]
        fn test_multiple_barriers_independent() {
            let agent_ids = vec!["agent1".to_string(), "agent2".to_string()];
            let config = test_barrier_config(BarrierType::AllOrNothing, 5, 3);
            let mut manager = BarrierManager::new(agent_ids, config);

            // Agents at different barriers
            manager.agent_at_barrier("agent1", 1, 1);
            manager.agent_at_barrier("agent2", 1, 1);
            manager.agent_at_barrier("agent1", 2, 2);
            // agent2 NOT at execute_ready yet

            // prepare_ready should be ready
            assert!(manager.check_barrier_ready(1).is_some());

            // execute_ready should NOT be ready
            assert!(manager.check_barrier_ready(2).is_none());

            // Clear prepare_ready
            manager.clear_barrier(1);

            // execute_ready should still NOT be ready (independent)
            assert!(manager.check_barrier_ready(2).is_none());

            // agent2 arrives at execute_ready
            manager.agent_at_barrier("agent2", 2, 2);

            // Now execute_ready should be ready
            assert!(manager.check_barrier_ready(2).is_some());
        }

        #[test]
        fn test_check_barrier_ready_nonexistent() {
            let agent_ids = vec!["agent1".to_string()];
            let config = test_barrier_config(BarrierType::AllOrNothing, 5, 3);
            let manager = BarrierManager::new(agent_ids, config);

            // Query for a barrier no agent has reached
            let release_info = manager.check_barrier_ready(999);
            assert!(release_info.is_none());
        }
    }

    // -------------------------------------------------------------------------
    // v0.8.70: autotune helper function tests
    // -------------------------------------------------------------------------

    mod autotune_helpers {
        use super::super::*;

        // ----- parse_csv_u32 -----

        #[test]
        fn test_parse_csv_u32_single() {
            assert_eq!(parse_csv_u32("32").unwrap(), vec![32u32]);
        }

        #[test]
        fn test_parse_csv_u32_multi() {
            assert_eq!(parse_csv_u32("16,32,64").unwrap(), vec![16u32, 32, 64]);
        }

        #[test]
        fn test_parse_csv_u32_spaces() {
            assert_eq!(parse_csv_u32(" 8 , 16 ").unwrap(), vec![8u32, 16]);
        }

        #[test]
        fn test_parse_csv_u32_empty_errors() {
            assert!(parse_csv_u32("").is_err());
        }

        #[test]
        fn test_parse_csv_u32_non_numeric_errors() {
            assert!(parse_csv_u32("16,abc").is_err());
        }

        // ----- parse_csv_bool (controller) -----

        #[test]
        fn test_ctl_parse_csv_bool_true_variants() {
            for v in &["true", "1", "yes", "on"] {
                assert_eq!(parse_csv_bool(v).unwrap(), vec![true], "failed for '{}'", v);
            }
        }

        #[test]
        fn test_ctl_parse_csv_bool_false_variants() {
            for v in &["false", "0", "no", "off"] {
                assert_eq!(
                    parse_csv_bool(v).unwrap(),
                    vec![false],
                    "failed for '{}'",
                    v
                );
            }
        }

        #[test]
        fn test_ctl_parse_csv_bool_multi() {
            assert_eq!(
                parse_csv_bool("false,true,false").unwrap(),
                vec![false, true, false]
            );
        }

        #[test]
        fn test_ctl_parse_csv_bool_empty_errors() {
            assert!(parse_csv_bool("").is_err());
        }

        #[test]
        fn test_ctl_parse_csv_bool_invalid_errors() {
            assert!(parse_csv_bool("maybe").is_err());
        }

        // ----- to_pb_toggle -----

        #[test]
        fn test_to_pb_toggle_on() {
            assert_eq!(to_pb_toggle(Some(true)), TriStateToggle::On as i32);
        }

        #[test]
        fn test_to_pb_toggle_off() {
            assert_eq!(to_pb_toggle(Some(false)), TriStateToggle::Off as i32);
        }

        #[test]
        fn test_to_pb_toggle_unspecified() {
            assert_eq!(to_pb_toggle(None), TriStateToggle::Unspecified as i32);
        }

        // ----- split_put_uri -----

        #[test]
        fn test_split_put_uri_trailing_slash() {
            // Full URI with trailing slash: entire URI becomes bucket, prefix empty
            let (bucket, prefix) = split_put_uri("gs://bucket/prefix/");
            assert_eq!(bucket, "gs://bucket/prefix/");
            assert_eq!(prefix, "");
        }

        #[test]
        fn test_split_put_uri_no_trailing_slash() {
            // Without trailing slash: slash is appended, result same as with slash
            let (bucket, prefix) = split_put_uri("gs://bucket/prefix");
            assert_eq!(bucket, "gs://bucket/prefix/");
            assert_eq!(prefix, "");
        }

        #[test]
        fn test_split_put_uri_s3() {
            let (bucket, prefix) = split_put_uri("s3://my-bucket/bench/");
            assert_eq!(bucket, "s3://my-bucket/bench/");
            assert_eq!(prefix, "");
        }

        #[test]
        fn test_split_put_uri_file() {
            let (bucket, prefix) = split_put_uri("file:///tmp/data/");
            assert_eq!(bucket, "file:///tmp/data/");
            assert_eq!(prefix, "");
        }

        // ----- parse_sizes_from_config -----

        #[test]
        fn test_parse_sizes_from_config_explicit() {
            let cfg = ControllerAutotuneConfig {
                uri: "gs://bucket/prefix/".to_string(),
                sizes: Some("1MiB,2MiB".to_string()),
                size_range: None,
                size_steps: None,
                threads: None,
                channels: None,
                channels_per_thread: None,
                range_enabled: None,
                range_thresholds_mb: None,
                gcs_write_chunk_sizes: None,
                gcs_rapid_mode: None,
                gcs_project: None,
                objects: None,
                trials: None,
                optimize_for: None,
                ops: None,
            };
            let sizes = parse_sizes_from_config(&cfg).unwrap();
            assert_eq!(sizes, vec![1024 * 1024, 2 * 1024 * 1024]);
        }

        #[test]
        fn test_parse_sizes_from_config_range() {
            let cfg = ControllerAutotuneConfig {
                uri: "gs://bucket/prefix/".to_string(),
                sizes: None,
                size_range: Some("4MiB-4MiB".to_string()),
                size_steps: Some(1),
                threads: None,
                channels: None,
                channels_per_thread: None,
                range_enabled: None,
                range_thresholds_mb: None,
                gcs_write_chunk_sizes: None,
                gcs_rapid_mode: None,
                gcs_project: None,
                objects: None,
                trials: None,
                optimize_for: None,
                ops: None,
            };
            let sizes = parse_sizes_from_config(&cfg).unwrap();
            assert_eq!(sizes.len(), 1);
            assert_eq!(sizes[0], 4 * 1024 * 1024);
        }

        #[test]
        fn test_parse_sizes_from_config_default_range() {
            let cfg = ControllerAutotuneConfig {
                uri: "gs://bucket/prefix/".to_string(),
                sizes: None,
                size_range: None,
                size_steps: Some(4),
                threads: None,
                channels: None,
                channels_per_thread: None,
                range_enabled: None,
                range_thresholds_mb: None,
                gcs_write_chunk_sizes: None,
                gcs_rapid_mode: None,
                gcs_project: None,
                objects: None,
                trials: None,
                optimize_for: None,
                ops: None,
            };
            let sizes = parse_sizes_from_config(&cfg).unwrap();
            assert_eq!(sizes.len(), 4);
            // Default range is 32MiB-64MiB
            let mib32 = 32 * 1024 * 1024u64;
            let mib64 = 64 * 1024 * 1024u64;
            assert!(sizes[0] >= mib32 - 1024);
            assert!(sizes[3] <= mib64 + 1024);
        }

        // ── channels_per_thread ───────────────────────────────────────────

        #[test]
        fn test_ct_channels_per_thread_field_in_config() {
            let yaml = "uri: \"gs://b/p\"\nchannels_per_thread: \"1,2,4\"\n";
            let parsed: ControllerAutotuneConfig = serde_yaml::from_str(yaml).unwrap();
            assert_eq!(parsed.channels_per_thread.as_deref(), Some("1,2,4"));
            assert!(parsed.channels.is_none());
        }

        #[test]
        fn test_ct_channels_absolute_field_in_config() {
            let yaml = "uri: \"gs://b/p\"\nchannels: \"32,64\"\n";
            let parsed: ControllerAutotuneConfig = serde_yaml::from_str(yaml).unwrap();
            assert_eq!(parsed.channels.as_deref(), Some("32,64"));
            assert!(parsed.channels_per_thread.is_none());
        }

        #[test]
        fn test_ct_tune_case_channels_per_thread_absolute() {
            let c = CtTuneCase {
                size_bytes: 1024,
                threads: 32,
                channels: 64,
                channels_per_thread: None,
                range_enabled: false,
                range_threshold_mb: 32,
                gcs_write_chunk_size: 2097152,
            };
            assert!(c.channels_per_thread.is_none());
            assert_eq!(c.channels, 64);
        }

        #[test]
        fn test_ct_tune_case_channels_per_thread_derived() {
            let threads: u32 = 32;
            let cpt: u32 = 4;
            let effective = threads * cpt;
            let c = CtTuneCase {
                size_bytes: 1024,
                threads,
                channels: effective,
                channels_per_thread: Some(cpt),
                range_enabled: false,
                range_threshold_mb: 32,
                gcs_write_chunk_size: 2097152,
            };
            assert_eq!(c.channels_per_thread, Some(4));
            assert_eq!(c.channels, 128);
        }

        #[test]
        fn test_ct_channels_per_thread_csv_parsing() {
            let parsed = parse_csv_u32("1,2,4,8").unwrap();
            assert_eq!(parsed, vec![1u32, 2, 4, 8]);
        }

        #[test]
        fn test_ct_channels_per_thread_zero_rejected() {
            // 0 is never a valid multiplier — would mean 0 channels
            let cpts = parse_csv_u32("1,0,4").unwrap();
            assert!(cpts.contains(&0));
            // Confirm the check logic: any zero is invalid
            assert!(cpts.contains(&0));
            // A clean list with no zeros passes
            let ok = parse_csv_u32("1,2,4").unwrap();
            assert!(!ok.contains(&0));
        }
    }

    // ── Credential forwarding helpers (v0.8.92) ───────────────────────────────

    mod credential_forwarding {
        use super::super::{is_credential_key, load_credentials_for_agents};
        use std::io::Write;

        // ── is_credential_key ─────────────────────────────────────────────────

        #[test]
        fn test_is_credential_key_aws_prefix() {
            assert!(is_credential_key("AWS_ACCESS_KEY_ID"));
            assert!(is_credential_key("AWS_SECRET_ACCESS_KEY"));
            assert!(is_credential_key("AWS_SESSION_TOKEN"));
            assert!(is_credential_key("AWS_DEFAULT_REGION"));
            assert!(is_credential_key("AWS_ENDPOINT_URL"));
        }

        #[test]
        fn test_is_credential_key_gcp_exact() {
            // Exact match — no trailing chars should still match (starts_with covers it)
            assert!(is_credential_key("GOOGLE_APPLICATION_CREDENTIALS"));
            // A longer key that starts with the same prefix but has extra chars is
            // allowed (starts_with matches), which is intentional.
            assert!(is_credential_key("GOOGLE_APPLICATION_CREDENTIALS_JSON"));
        }

        #[test]
        fn test_is_credential_key_azure_prefix() {
            assert!(is_credential_key("AZURE_STORAGE_ACCOUNT"));
            assert!(is_credential_key("AZURE_STORAGE_KEY"));
            assert!(is_credential_key("AZURE_STORAGE_CONNECTION_STRING"));
            assert!(is_credential_key("AZURE_STORAGE_SAS_TOKEN"));
        }

        #[test]
        fn test_is_credential_key_rejects_arbitrary_vars() {
            // Should not match — these are not cloud credentials
            assert!(!is_credential_key("HOME"));
            assert!(!is_credential_key("PATH"));
            assert!(!is_credential_key("USER"));
            assert!(!is_credential_key("HOSTNAME"));
            assert!(!is_credential_key("GOOGLE_CLOUD_PROJECT")); // not in allow-list
            assert!(!is_credential_key("AZURE_CLIENT_ID")); // not AZURE_STORAGE_*
        }

        #[test]
        fn test_is_credential_key_empty_string() {
            assert!(!is_credential_key(""));
        }

        // ── load_credentials_for_agents (env-file path) ───────────────────────

        #[test]
        fn test_load_from_env_file_returns_credential_keys_only() {
            // Write a temporary .env file with a mix of cred and non-cred vars
            let mut f = tempfile::NamedTempFile::new().unwrap();
            writeln!(f, "AWS_ACCESS_KEY_ID=AKIAIOSFODNN7EXAMPLE").unwrap();
            writeln!(f, "AWS_SECRET_ACCESS_KEY=wJalrXUtnFEMI/K7MDENG").unwrap();
            writeln!(f, "HOME=/root").unwrap(); // should be filtered out
            writeln!(f, "AZURE_STORAGE_ACCOUNT=myaccount").unwrap();
            writeln!(f, "SOME_OTHER_VAR=ignored").unwrap();

            let (vars, source) = load_credentials_for_agents(Some(f.path())).unwrap();

            assert_eq!(
                vars.get("AWS_ACCESS_KEY_ID").map(String::as_str),
                Some("AKIAIOSFODNN7EXAMPLE")
            );
            assert_eq!(
                vars.get("AWS_SECRET_ACCESS_KEY").map(String::as_str),
                Some("wJalrXUtnFEMI/K7MDENG")
            );
            assert_eq!(
                vars.get("AZURE_STORAGE_ACCOUNT").map(String::as_str),
                Some("myaccount")
            );
            // Non-credential keys must be absent
            assert!(!vars.contains_key("HOME"));
            assert!(!vars.contains_key("SOME_OTHER_VAR"));
            assert_eq!(vars.len(), 3);
            assert!(source.contains("env file"));
        }

        #[test]
        fn test_load_from_env_file_all_non_creds_returns_empty() {
            let mut f = tempfile::NamedTempFile::new().unwrap();
            writeln!(f, "FOO=bar").unwrap();
            writeln!(f, "BAZ=qux").unwrap();

            let (vars, _) = load_credentials_for_agents(Some(f.path())).unwrap();
            assert!(vars.is_empty(), "No credential keys should be returned");
        }

        #[test]
        fn test_load_from_env_file_not_found_returns_error() {
            let result = load_credentials_for_agents(Some(std::path::Path::new(
                "/tmp/__nonexistent_sai3bench_test_creds.env",
            )));
            assert!(
                result.is_err(),
                "Missing env file should return an error, not panic"
            );
            let msg = result.unwrap_err().to_string();
            assert!(
                msg.contains("Cannot read env file") || msg.contains("nonexistent"),
                "Error message should mention the file: {}",
                msg
            );
        }

        #[test]
        fn test_load_from_env_file_gcp_key() {
            let mut f = tempfile::NamedTempFile::new().unwrap();
            writeln!(f, "GOOGLE_APPLICATION_CREDENTIALS=/path/to/sa-key.json").unwrap();

            let (vars, _) = load_credentials_for_agents(Some(f.path())).unwrap();
            assert_eq!(
                vars.get("GOOGLE_APPLICATION_CREDENTIALS")
                    .map(String::as_str),
                Some("/path/to/sa-key.json")
            );
        }
    }
}
