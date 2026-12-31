// src/lib.rs

use regex::escape;

// Protobuf-generated gRPC definitions (generated at build time)
pub mod pb {
    // tonic-generated code returns tonic::Status (large) in Result; not ours to change
    #[allow(clippy::result_large_err)]
    pub mod iobench {
        include!("pb/iobench.rs");
    }
}

pub mod allocator; // The memory allocator of every program of this crate
pub mod cleanup; // Cleanup operations for prepared objects (v0.8.7+)
pub mod config;
pub mod config_converter; // Legacy YAML to explicit stages converter (v0.8.61+)
pub mod constants; // Central constants and defaults (v0.8.0+)
pub mod cpu_monitor;
pub mod data_gen_pool; // Thread-local data generator pool for 50+ GB/s performance (v0.8.20+)
pub mod direct_transfers; // direct:// transfers that had to copy, one total for a run
pub mod directory_tree; // Directory structure generation (width/depth model)
pub mod engine_replay; // Engine replay: loads, engines, report (see docs/USAGE.md)
pub mod job_gate; // Stops a distributed job for real: no operation starts any more, the last ones are waited for
pub mod live_stats;
pub mod liveness;
pub mod run_ending;
pub mod source_id; // Live stats tracking for distributed execution (v0.7.5+)

#[cfg(test)]
mod config_tests; // Unit tests for config module (base_uri handling, etc.)
pub mod metadata_cache; // Distributed metadata cache with fjall v3 + state tracking (v0.8.60+)
pub mod metadata_prefetch; // Async metadata pre-fetching (v0.6.9+)
pub mod metrics; // Shared metrics infrastructure (v0.5.1+)
pub mod multiprocess; // Multi-process scaling for parallel I/O (v0.7.3+)
pub mod multiruntime; // Multi-runtime scaling with separate tokio runtimes (v0.7.3+)
pub mod object_order; // Order of operations on one object (replay)
pub mod oplog_merge; // Op-log merging for multi-worker execution (v0.7.3+)
pub mod oplog_session; // One op-log session per long-lived process (agent) (v0.9.0)
pub mod perf_log; // Performance log for time-series metrics (v0.8.15+)
pub mod populate_ledger; // Always-on prepare object count/size ledger (v0.8.90+)
pub mod precise_timer; // One shared precise timer for replay
pub mod preflight; // Pre-flight validation for filesystem and object storage (v0.8.23+)
pub mod prepare; // Prepare phase: object pre-population and directory trees (v0.7.2+)
pub mod rate_controller; // I/O rate control (v0.7.1+)
pub mod remap; // Advanced remapping for replay (v0.5.0+)
pub mod replay; // Legacy in-memory replay (v0.4.0)
pub mod replay_streaming; // New streaming replay (v0.5.0+)
pub mod results_dir; // Results directory management (v0.6.4+)
pub mod serde_helpers; // Custom serde deserializers for YAML parsing (v0.8.52+)
pub mod size_generator; // Size distributions for realistic workloads (v0.5.3+)
pub mod size_parser; // Size string parsing (KB/KiB, MB/MiB, etc.) (v0.8.24+)
pub mod ssh_deploy; // SSH-based distributed deployment (v0.6.11+)
pub mod ssh_setup; // SSH key setup automation (v0.6.11+)
pub mod thread_limits;
pub mod tsv_export; // TSV export for machine-readable results (v0.5.1+)
pub mod validation; // Configuration validation and summary display (v0.7.12+)
pub mod workload;

// Re-export bucket_index from metrics for backward compatibility
pub use metrics::bucket_index;

/// Converts a simple glob (with `*`) into a fully-anchored regex string.
pub fn glob_to_regex(glob: &str) -> String {
    format!("^{}$", escape(glob).replace(r"\*", ".*"))
}
