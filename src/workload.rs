// src/workload.rs
//
use anyhow::{anyhow, bail, Context, Result};
use hdrhistogram::Histogram;
use indicatif::{ProgressBar, ProgressStyle};
use serde::{Deserialize, Serialize};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use tokio::sync::Semaphore;
use tracing::{debug, error, info, trace, warn};

use rand::{rng, Rng};
//use rand::rngs::SmallRng;
use rand::distr::weighted::WeightedIndex;
use rand_distr::Distribution;

use crate::config::{Config, OpSpec, PathSelectionStrategy};
use crate::direct_transfers::DirectTransfers;
use crate::directory_tree::TreeManifest;
use std::time::{Duration, Instant};

use crate::bucket_index;
use std::collections::HashMap;

use s3dlio::file_store::{FileSystemConfig, FileSystemObjectStore};
use s3dlio::object_store::{store_for_uri, GcsConfig, GcsObjectStore, ObjectStore};
use s3dlio::object_store_logger::LoggedObjectStore;
use s3dlio::PageCacheMode as S3dlioPageCacheMode;
use s3dlio::{finalize_op_logger, global_logger, init_op_logger};

// Re-export prepare module functions for convenience
pub use crate::prepare::{
    generate_cleanup_objects, prepare_objects, verify_prepared_objects, PathSelector,
    PrepareMetrics, PreparedObject,
};

// Re-export cleanup module functions
pub use crate::cleanup::cleanup_prepared_objects;

// -----------------------------------------------------------------------------
// Import chunked read constants from constants module
use crate::constants::{CHUNKED_READ_THRESHOLD, DIRECT_IO_CHUNK_SIZE, WORKER_THREADS_MAX};
use crate::job_gate::store_is_local;
use crate::thread_limits::room_for;

// -----------------------------------------------------------------------------
// Multi-backend support infrastructure
// -----------------------------------------------------------------------------

/// Backend types supported by sai3-bench
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BackendType {
    S3,
    Azure,
    Gcs,
    File,
    DirectIO,
}

impl BackendType {
    /// Detect backend type from URI scheme
    pub fn from_uri(uri: &str) -> Self {
        if uri.starts_with("s3://") {
            BackendType::S3
        } else if uri.starts_with("az://") || uri.starts_with("azure://") {
            BackendType::Azure
        } else if uri.starts_with("gs://") || uri.starts_with("gcs://") {
            BackendType::Gcs
        } else if uri.starts_with("file://") {
            BackendType::File
        } else if uri.starts_with("direct://") {
            BackendType::DirectIO
        } else {
            // Default to File for unrecognized schemes or bare paths
            BackendType::File
        }
    }

    /// Get human-readable name for backend
    pub fn name(&self) -> &'static str {
        match self {
            BackendType::S3 => "S3",
            BackendType::Azure => "Azure Blob",
            BackendType::Gcs => "Google Cloud Storage",
            BackendType::File => "Local File",
            BackendType::DirectIO => "Direct I/O",
        }
    }
}

// -----------------------------------------------------------------------------
// Multi-endpoint wrapper for shared stats collection (v0.8.23+)
// -----------------------------------------------------------------------------

use futures::Stream;
use std::pin::Pin;

/// Wrapper around Arc<MultiEndpointStore> that implements ObjectStore trait.
///
/// This allows us to create a single MultiEndpointStore instance, wrap it in Arc,
/// and use it both as a Box<dyn ObjectStore> (via this wrapper) and as an
/// Arc<MultiEndpointStore> for stats collection. Both share the same underlying
/// instance, so stats are correctly tracked.
pub struct ArcMultiEndpointWrapper(pub Arc<s3dlio::MultiEndpointStore>);

#[async_trait::async_trait]
impl ObjectStore for ArcMultiEndpointWrapper {
    async fn get(&self, uri: &str) -> anyhow::Result<bytes::Bytes> {
        self.0.get(uri).await
    }

    async fn get_range(
        &self,
        uri: &str,
        offset: u64,
        length: Option<u64>,
    ) -> anyhow::Result<bytes::Bytes> {
        self.0.get_range(uri, offset, length).await
    }

    async fn put(&self, uri: &str, data: bytes::Bytes) -> anyhow::Result<()> {
        self.0.put(uri, data).await
    }

    async fn put_with_report(
        &self,
        uri: &str,
        data: bytes::Bytes,
    ) -> anyhow::Result<s3dlio::object_store::TransferReport> {
        self.0.put_with_report(uri, data).await
    }

    async fn put_multipart(
        &self,
        uri: &str,
        data: bytes::Bytes,
        part_size: Option<usize>,
    ) -> anyhow::Result<()> {
        self.0.put_multipart(uri, data, part_size).await
    }

    async fn delete(&self, uri: &str) -> anyhow::Result<()> {
        self.0.delete(uri).await
    }

    async fn delete_batch(&self, uris: &[String]) -> anyhow::Result<()> {
        self.0.delete_batch(uris).await
    }

    async fn delete_prefix(&self, uri_prefix: &str) -> anyhow::Result<()> {
        self.0.delete_prefix(uri_prefix).await
    }

    async fn list(&self, prefix: &str, recursive: bool) -> anyhow::Result<Vec<String>> {
        self.0.list(prefix, recursive).await
    }

    fn list_stream<'a>(
        &'a self,
        uri_prefix: &'a str,
        recursive: bool,
    ) -> Pin<Box<dyn Stream<Item = anyhow::Result<String>> + Send + 'a>> {
        self.0.list_stream(uri_prefix, recursive)
    }

    async fn stat(&self, uri: &str) -> anyhow::Result<s3dlio::object_store::ObjectMetadata> {
        self.0.stat(uri).await
    }

    async fn create_container(&self, name: &str) -> anyhow::Result<()> {
        self.0.create_container(name).await
    }

    async fn delete_container(&self, name: &str) -> anyhow::Result<()> {
        self.0.delete_container(name).await
    }

    async fn get_writer(
        &self,
        uri: &str,
    ) -> anyhow::Result<Box<dyn s3dlio::object_store::ObjectWriter>> {
        self.0.get_writer(uri).await
    }
}

/// Wrap `store` so its operations are recorded in the op-log, when one is active.
///
/// Since s3dlio 0.9.122 each op-log row has ONE owner: only a store wrapped with
/// `LoggedObjectStore` records rows (the backends no longer write their own). This is
/// the single place sai3-bench applies that wrapper. It covers the single-URI stores
/// built by `create_store_for_uri_with_config` and `create_store_with_logger_and_config`
/// (prepare, cleanup, directory tree, metadata cache, workload). With no op-log active
/// the store is returned unchanged (no wrapper).
///
/// Multi-endpoint stores (`MultiEndpointStore`) are deliberately NOT wrapped: s3dlio
/// builds their bucket-form `s3://` endpoints with `S3ObjectStore::with_helper_rows()`,
/// which writes its own GET/PUT rows and assumes it is never wrapped, so wrapping would
/// log every GET/PUT twice. Their LIST/DELETE/STAT rows are not logged (s3dlio #175).
fn with_op_logger(store: Box<dyn ObjectStore>) -> Box<dyn ObjectStore> {
    match global_logger() {
        Some(logger) => Box::new(LoggedObjectStore::new(Arc::from(store), logger)),
        None => store,
    }
}

/// Create ObjectStore instance for given URI with optional RangeEngine and PageCache configuration
///
/// If range_config is provided and enabled=true for GCS/Azure/S3 backends, creates
/// store with custom RangeEngine settings. Otherwise uses defaults (RangeEngine disabled).
///
/// If page_cache_mode is provided for a file:// backend, configures posix_fadvise hints
/// for kernel page cache optimization (Linux/Unix only). direct:// stores use O_DIRECT,
/// which bypasses the page cache, so the mode is ignored for them (debug log).
///
/// When an op-log is active the configured store is wrapped by `with_op_logger`, so
/// the operations performed through it are recorded once. Multi-endpoint stores are
/// not created here (see `with_op_logger`).
pub fn create_store_for_uri_with_config(
    uri: &str,
    range_config: Option<&crate::config::RangeEngineConfig>,
    page_cache_mode: Option<crate::config::PageCacheMode>,
) -> anyhow::Result<Box<dyn ObjectStore>> {
    Ok(crate::job_gate::gated(
        with_op_logger(build_configured_store(uri, range_config, page_cache_mode)?),
        uri,
    ))
}

/// Create the configured ObjectStore for `uri` WITHOUT op-log wrapping (replay helpers,
/// which must not record their own operations in an active op-log).
pub fn create_store_for_uri_unlogged(uri: &str) -> anyhow::Result<Box<dyn ObjectStore>> {
    Ok(crate::job_gate::gated(
        build_configured_store(uri, None, None)?,
        uri,
    ))
}

/// Build the configured (never op-log-wrapped) ObjectStore for `uri`.
fn build_configured_store(
    uri: &str,
    range_config: Option<&crate::config::RangeEngineConfig>,
    page_cache_mode: Option<crate::config::PageCacheMode>,
) -> anyhow::Result<Box<dyn ObjectStore>> {
    // direct:// opens files with O_DIRECT, which bypasses the page cache, so
    // page_cache_mode (posix_fadvise hints) does not apply to it. s3dlio's file-store
    // config (FileSystemConfig) is file://-only and its store rejects direct:// URIs,
    // so direct:// always gets its own O_DIRECT store from store_for_uri.
    if uri.starts_with("direct://") {
        if let Some(mode) = page_cache_mode {
            debug!(
                "direct:// URI: page_cache_mode {:?} does not apply to O_DIRECT I/O (ignored)",
                mode
            );
        }
        return store_for_uri(uri).context("Failed to create object store");
    }

    // For file:// URIs, apply FileSystemConfig with page_cache_mode
    if uri.starts_with("file://") {
        if let Some(mode) = page_cache_mode {
            // Convert config::PageCacheMode to s3dlio::PageCacheMode
            let s3dlio_mode = match mode {
                crate::config::PageCacheMode::Auto => S3dlioPageCacheMode::Auto,
                crate::config::PageCacheMode::Sequential => S3dlioPageCacheMode::Sequential,
                crate::config::PageCacheMode::Random => S3dlioPageCacheMode::Random,
                crate::config::PageCacheMode::DontNeed => S3dlioPageCacheMode::DontNeed,
                crate::config::PageCacheMode::Normal => S3dlioPageCacheMode::Normal,
            };

            debug!("File system URI detected - page_cache_mode: {:?}", mode);

            let config = FileSystemConfig {
                enable_range_engine: false, // Local files rarely benefit from range parallelism
                range_engine: Default::default(),
                page_cache_mode: Some(s3dlio_mode),
            };

            let store = FileSystemObjectStore::with_config(config);
            return Ok(Box::new(store));
        } else {
            return store_for_uri(uri).context("Failed to create object store");
        }
    }

    // For GCS URIs, apply RangeEngine configuration.
    //
    // Priority order (highest wins):
    //   1. Explicit `range_engine:` YAML block (range_config parameter)
    //   2. S3DLIO_ENABLE_RANGE_OPTIMIZATION env var — set by apply_request_tuning()
    //      from `s3dlio_optimization.enable_range_downloads` in the YAML.
    //      Bridge note: GcsObjectStore does not read this env var itself
    //      (an s3dlio limitation to be fixed in a future s3dlio release).
    if uri.starts_with("gs://") || uri.starts_with("gcs://") {
        // Read env vars that apply_request_tuning() may have already set.
        let env_range_enabled = std::env::var("S3DLIO_ENABLE_RANGE_OPTIMIZATION")
            .map(|v| {
                !matches!(
                    v.to_lowercase().as_str(),
                    "0" | "false" | "no" | "off" | "disable" | "disabled"
                )
            })
            .unwrap_or(false);
        let env_threshold_bytes: u64 = std::env::var("S3DLIO_RANGE_THRESHOLD_MB")
            .ok()
            .and_then(|v| v.parse::<u64>().ok())
            .map(|mb| mb * 1024 * 1024)
            .unwrap_or(crate::constants::DEFAULT_MIN_SPLIT_SIZE);

        let config = if let Some(cfg) = range_config {
            // Explicit range_engine: block always takes highest priority.
            debug!(
                "GCS RangeEngine: enabled via range_engine: config block for {}",
                uri
            );
            GcsConfig {
                enable_range_engine: cfg.enabled,
                range_engine: s3dlio::range_engine_generic::RangeEngineConfig {
                    chunk_size: cfg.chunk_size as usize,
                    max_concurrent_ranges: cfg.max_concurrent_ranges,
                    min_split_size: cfg.min_split_size,
                    range_timeout: std::time::Duration::from_secs(cfg.range_timeout_secs),
                },
                size_cache_ttl_secs: 60,
            }
        } else if env_range_enabled {
            // Bridge: honour s3dlio_optimization.enable_range_downloads for GCS.
            // GcsObjectStore does not read S3DLIO_ENABLE_RANGE_OPTIMIZATION itself,
            // so sai3-bench propagates it here into the struct config.
            info!(
                "GCS RangeEngine: enabled via s3dlio_optimization.enable_range_downloads \
                 (threshold {} MiB) for {}",
                env_threshold_bytes / (1024 * 1024),
                uri
            );
            GcsConfig {
                enable_range_engine: true,
                range_engine: s3dlio::range_engine_generic::RangeEngineConfig {
                    min_split_size: env_threshold_bytes,
                    ..Default::default()
                },
                size_cache_ttl_secs: 60,
            }
        } else {
            debug!("GCS RangeEngine: disabled for {}", uri);
            GcsConfig {
                enable_range_engine: false,
                size_cache_ttl_secs: 60,
                ..Default::default()
            }
        };

        let store = GcsObjectStore::with_config(config);
        return Ok(Box::new(store));
    }

    // For other backends, use standard creation
    // TODO: Add Azure/S3 config support here when needed
    store_for_uri(uri).context("Failed to create object store")
}

/// Create ObjectStore instance for given URI (backward compatible - no config)
/// Uses default RangeEngine settings (disabled) and no page cache hints
pub fn create_store_for_uri(uri: &str) -> anyhow::Result<Box<dyn ObjectStore>> {
    create_store_for_uri_with_config(uri, None, None)
}

/// Create ObjectStore instance from Config, respecting multi-endpoint configuration
///
/// Priority order:
/// 1. Per-agent multi_endpoint (if agent_config provided and has multi_endpoint)
/// 2. Global multi_endpoint (from config)
/// 3. Per-agent target_override (if agent_config provided)
/// 4. Global target (from config)
///
/// This enables:
/// - Static per-agent endpoint mapping (Agent 1 -> [IP1, IP2], Agent 2 -> [IP3, IP4])
/// - Global endpoint pool shared by all agents
/// - Traditional single-target mode (backward compatible)
pub fn create_store_from_config(
    config: &Config,
    agent_config: Option<&crate::config::AgentConfig>,
) -> anyhow::Result<Box<dyn ObjectStore>> {
    // Priority 1: Per-agent multi-endpoint override
    if let Some(agent) = agent_config {
        if let Some(ref multi_ep) = agent.multi_endpoint {
            debug!("Using per-agent multi-endpoint config for agent: {:?} ({} endpoints, strategy: {})",
                   agent.id, multi_ep.endpoints.len(), multi_ep.strategy);
            let multi_store = create_multi_endpoint_store(
                multi_ep,
                config.range_engine.as_ref(),
                config.page_cache_mode,
            )?;
            // Coerce Arc<MultiEndpointStore> to Box<dyn ObjectStore>
            return Ok(crate::job_gate::gated_remote(Box::new(
                ArcMultiEndpointWrapper(multi_store),
            )));
        }
    }

    // Priority 2: Global multi-endpoint config
    if let Some(ref multi_ep) = config.multi_endpoint {
        debug!(
            "Using global multi-endpoint config ({} endpoints, strategy: {})",
            multi_ep.endpoints.len(),
            multi_ep.strategy
        );
        let multi_store = create_multi_endpoint_store(
            multi_ep,
            config.range_engine.as_ref(),
            config.page_cache_mode,
        )?;
        return Ok(crate::job_gate::gated_remote(Box::new(
            ArcMultiEndpointWrapper(multi_store),
        )));
    }

    // Priority 2.5: S3_ENDPOINT_URIS environment variable fallback
    // When no YAML multi_endpoint block is present, check whether the s3dlio-specific
    // S3_ENDPOINT_URIS env var is set.  It may contain one or more comma-separated URIs
    // and acts as a runtime multi-endpoint config without requiring a YAML edit.
    // YAML always wins: we only reach this point when config.multi_endpoint is None.
    if let Ok(raw) = std::env::var("S3_ENDPOINT_URIS") {
        if !raw.trim().is_empty() {
            use s3dlio::multi_endpoint::{LoadBalanceStrategy, MultiEndpointStore};
            let store = MultiEndpointStore::from_env(LoadBalanceStrategy::RoundRobin, None)
                .context("S3_ENDPOINT_URIS is set but failed to create MultiEndpointStore")?;
            info!(
                "Using S3_ENDPOINT_URIS env var fallback: {} endpoint(s)",
                store.endpoint_count()
            );
            return Ok(crate::job_gate::gated_remote(Box::new(
                ArcMultiEndpointWrapper(Arc::new(store)),
            )));
        }
    }

    // Priority 3: Per-agent target override
    if let Some(agent) = agent_config {
        if let Some(ref target_override) = agent.target_override {
            debug!("Using per-agent target override: {}", target_override);
            return create_store_for_uri_with_config(
                target_override,
                config.range_engine.as_ref(),
                config.page_cache_mode,
            );
        }
    }

    // Priority 4: Global target
    if let Some(ref target) = config.target {
        debug!("Using global target: {}", target);
        return create_store_for_uri_with_config(
            target,
            config.range_engine.as_ref(),
            config.page_cache_mode,
        );
    }

    bail!("No target configuration specified: must provide 'target', 'multi_endpoint', S3_ENDPOINT_URIS env var, or per-agent override")
}

/// Create MultiEndpointStore from configuration
///
/// Converts load balance strategy string to enum and creates s3dlio MultiEndpointStore.
/// Each endpoint is created with appropriate RangeEngine and PageCache config.
///
/// v0.8.23: Returns Arc<MultiEndpointStore> which can be:
/// - Cloned and coerced to Arc<dyn ObjectStore> for operations (Arc coercion)
/// - Used directly for stats collection via get_all_stats()
///
/// Both share the SAME underlying instance, so stats are correctly tracked.
pub fn create_multi_endpoint_store(
    multi_ep_config: &crate::config::MultiEndpointConfig,
    _range_config: Option<&crate::config::RangeEngineConfig>,
    _page_cache_mode: Option<crate::config::PageCacheMode>,
) -> anyhow::Result<Arc<s3dlio::MultiEndpointStore>> {
    use s3dlio::multi_endpoint::{LoadBalanceStrategy, MultiEndpointStore};

    if multi_ep_config.endpoints.is_empty() {
        bail!("multi_endpoint.endpoints cannot be empty");
    }

    // Convert strategy string to enum
    let strategy = match multi_ep_config.strategy.to_lowercase().as_str() {
        "round_robin" | "roundrobin" => LoadBalanceStrategy::RoundRobin,
        "least_connections" | "leastconnections" => LoadBalanceStrategy::LeastConnections,
        _ => bail!(
            "Invalid load_balance_strategy '{}': must be 'round_robin' or 'least_connections'",
            multi_ep_config.strategy
        ),
    };

    info!(
        "Creating MultiEndpointStore with {} endpoints, strategy: {:?}",
        multi_ep_config.endpoints.len(),
        strategy
    );

    for (i, endpoint) in multi_ep_config.endpoints.iter().enumerate() {
        debug!("  Endpoint {}: {}", i + 1, endpoint);
    }

    // Create ONE MultiEndpointStore wrapped in Arc for shared ownership
    // The Arc can be:
    // 1. Cloned and coerced to Arc<dyn ObjectStore> for operations
    // 2. Kept as Arc<MultiEndpointStore> for stats collection
    // Both point to the SAME instance, so stats are correctly tracked
    let store = Arc::new(
        MultiEndpointStore::new(
            multi_ep_config.endpoints.clone(),
            strategy,
            None, // thread_count_per_endpoint - let s3dlio decide based on hardware
        )
        .context("Failed to create MultiEndpointStore")?,
    );

    Ok(store)
}

/// Extract file index from path for round-robin endpoint mapping
///
/// Parses file names like "file_00000009.dat" or "prepared-00000042.dat" to extract the numeric index.
/// Used to map files to endpoints using the same round-robin logic as prepare phase.
///
/// # Examples
/// ```text
/// extract_file_index_from_path("d1_w1.dir/file_00000009.dat") => Some(9)
/// extract_file_index_from_path("prepared-00000042.dat") => Some(42)
/// extract_file_index_from_path("file_00000000.dat") => Some(0)
/// ```
fn extract_file_index_from_path(path: &str) -> Option<usize> {
    // Extract filename from path (after last '/')
    let filename = path.rsplit('/').next().unwrap_or(path);

    // Remove extension
    let name_without_ext = filename.strip_suffix(".dat").unwrap_or(filename);

    // Extract numeric part after last '_' or '-'
    if let Some(idx) = name_without_ext
        .rfind('_')
        .or_else(|| name_without_ext.rfind('-'))
    {
        let num_str = &name_without_ext[idx + 1..];
        num_str.parse::<usize>().ok()
    } else {
        None
    }
}

/// Create ObjectStore instance with op-logger and optional RangeEngine/PageCache configuration
///
/// Identical to [`create_store_for_uri_with_config`]: the configured store (GCS range
/// settings, file/direct page cache mode) is wrapped by `with_op_logger` when an
/// op-log is active.
pub fn create_store_with_logger_and_config(
    uri: &str,
    range_config: Option<&crate::config::RangeEngineConfig>,
    page_cache_mode: Option<crate::config::PageCacheMode>,
) -> anyhow::Result<Box<dyn ObjectStore>> {
    create_store_for_uri_with_config(uri, range_config, page_cache_mode)
}

/// Create ObjectStore instance with op-logger if available (backward compatible)
pub fn create_store_with_logger(uri: &str) -> anyhow::Result<Box<dyn ObjectStore>> {
    create_store_with_logger_and_config(uri, None, None)
}

/// Initialize operation logger for performance analysis and replay
pub fn init_operation_logger(path: &std::path::Path) -> anyhow::Result<()> {
    let path_str = path
        .to_str()
        .ok_or_else(|| anyhow!("Invalid path for op-log"))?;
    init_op_logger(path_str).context("Failed to initialize operation logger")
}

/// Finalize and flush operation logger
pub fn finalize_operation_logger() -> anyhow::Result<()> {
    finalize_op_logger();
    Ok(())
}

// -----------------------------------------------------------------------------
// Prepare/Pre-population Support (Warp Parity - Phase 1)
// -----------------------------------------------------------------------------

/// Detect if workload requires separate readonly and deletable object pools
/// Returns (has_delete, has_readonly) where readonly = GET or STAT operations
pub fn detect_pool_requirements(workload: &[crate::config::WeightedOp]) -> (bool, bool) {
    let mut has_delete = false;
    let mut has_readonly = false;

    for wo in workload {
        match &wo.spec {
            OpSpec::Delete { .. } | OpSpec::Rmdir { .. } => has_delete = true,
            OpSpec::Get { .. } | OpSpec::Stat { .. } => has_readonly = true,
            _ => {}
        }
    }

    (has_delete, has_readonly)
}

/// Rewrite pattern to use the correct object pool for mixed workloads
///
/// When mixed workload is detected (DELETE + GET/STAT), automatically rewrites patterns:
/// - GET/STAT: prepared-*.dat → prepared-*.dat (readonly pool)
/// - DELETE: prepared-*.dat → deletable-*.dat (consumable pool)
pub fn rewrite_pattern_for_pool(
    pattern: &str,
    is_delete: bool,
    needs_separate_pools: bool,
) -> String {
    if !needs_separate_pools {
        // Not a mixed workload, use pattern as-is
        return pattern.to_string();
    }

    // For mixed workloads: rewrite "prepared-" to appropriate pool prefix
    if pattern.contains("prepared-") {
        if is_delete {
            // DELETE operations use deletable pool
            pattern.replace("prepared-", "deletable-")
        } else {
            // GET/STAT keep readonly pool (prepared-)
            pattern.to_string()
        }
    } else {
        // Pattern doesn't use prepared- prefix, use as-is
        // (user may be using custom prefixes)
        pattern.to_string()
    }
}

/// Helper to build full URI from components for different backends
pub fn build_full_uri(backend: BackendType, base_uri: &str, key: &str) -> String {
    match backend {
        BackendType::S3 | BackendType::Gcs => {
            if base_uri.ends_with('/') {
                format!("{}{}", base_uri, key)
            } else {
                format!("{}/{}", base_uri, key)
            }
        }
        BackendType::Azure => {
            if base_uri.ends_with('/') {
                format!("{}{}", base_uri, key)
            } else {
                format!("{}/{}", base_uri, key)
            }
        }
        BackendType::File | BackendType::DirectIO => {
            let path = if let Some(stripped) = base_uri.strip_prefix("file://") {
                stripped
            } else if let Some(stripped) = base_uri.strip_prefix("direct://") {
                stripped
            } else {
                base_uri
            };

            let scheme = match backend {
                BackendType::DirectIO => "direct://",
                _ => "file://",
            };

            if path.ends_with('/') {
                format!("{}{}{}", scheme, path, key)
            } else {
                format!("{}{}/{}", scheme, path, key)
            }
        }
    }
}

/// Multi-backend GET operation using ObjectStore trait
///
/// **CRITICAL OPTIMIZATION FOR direct:// ONLY**
/// Automatically uses chunked reads for direct:// URIs on large files (>8 MiB)
/// to achieve optimal performance (173x faster than whole-file reads).
///
/// **Cloud storage backends (s3://, gs://, az://) always use whole-file reads**
/// to avoid multiple HTTP requests and network latency amplification.
///
/// **Local file:// URIs use whole-file reads** - acceptable performance (0.57 GiB/s)
/// and simpler implementation.
///
/// Performance characteristics (1 GiB test):
/// - s3://  whole-file:     OPTIMAL (ObjectStore handles efficiently)
/// - gs://  whole-file:     OPTIMAL (ObjectStore handles efficiently)
/// - az://  whole-file:     OPTIMAL (ObjectStore handles efficiently)
/// - file:// whole-file:    0.57 GiB/s (acceptable, keep simple)
/// - direct:// whole-file:  0.01 GiB/s (CATASTROPHIC - 76 seconds!)
/// - direct:// 4M chunks:   1.73 GiB/s (OPTIMAL - 0.6 seconds, 173x faster!)
pub async fn get_object_multi_backend(uri: &str) -> anyhow::Result<bytes::Bytes> {
    trace!("GET operation starting for URI: {}", uri);

    let is_direct_io = uri.starts_with("direct://");

    // ONLY use chunked reads for direct:// URIs
    // Cloud storage (s3://, gs://, az://) and file:// use whole-file reads
    if is_direct_io {
        // Extract file path from URI
        let path_str = uri.strip_prefix("direct://").unwrap_or(uri);

        // Get file size, in a blocking thread within the time limit (past it the GET fails; any other error of the
        // metadata falls back to a whole-file read)
        let path = path_str.to_string();
        match crate::job_gate::blocking_op(
            "stat",
            || uri.to_string(),
            move || std::fs::metadata(path),
        )
        .await?
        {
            Ok(meta) => {
                let file_size = meta.len();
                trace!("direct:// file size: {} bytes", file_size);

                // Use chunked reads for files larger than threshold
                if file_size > CHUNKED_READ_THRESHOLD {
                    trace!(
                        "Using chunked reads (4 MiB chunks) for {} byte file",
                        file_size
                    );
                    return get_object_chunked(uri, file_size).await;
                }
            }
            Err(e) => {
                // If metadata fetch fails, fall back to whole-file read
                trace!(
                    "Failed to get file size for {}: {}, using whole-file read",
                    uri,
                    e
                );
            }
        }
    }

    // Use optimized GET for cloud storage (leverages size cache and concurrent ranges)
    // For cloud storage backends (s3://, gs://, az://): get_optimized() uses:
    //   - Size cache from pre_stat_and_cache() to avoid HEAD requests (v0.9.10)
    //     NOTE: Testing shows this provides NO benefit for high-bandwidth same-region GCS
    //           Only run pre-stat when RangeEngine is enabled (when we actually need sizes)
    //   - Concurrent range requests for large objects (>32MB default threshold)
    //     NOTE: RangeEngine adds ~35% overhead for GCS same-region due to coordination costs
    //           Only enable for cross-region, high-latency, or throttled scenarios
    // For local file:// URIs: get_optimized() delegates to regular get()
    let store = create_store_with_logger(uri)?;
    debug!("ObjectStore created successfully for URI: {}", uri);

    let bytes = if uri.starts_with("s3://")
        || uri.starts_with("gs://")
        || uri.starts_with("gcs://")
        || uri.starts_with("az://")
    {
        // Cloud storage: use get_optimized() to benefit from size cache
        trace!(
            "Using get_optimized() for cloud storage URI: {} (should use size cache if available)",
            uri
        );
        let start = std::time::Instant::now();
        let result = store
            .get_optimized(uri)
            .await
            .with_context(|| format!("Failed to get object from URI: {}", uri))?;
        let elapsed = start.elapsed();
        trace!(
            "get_optimized() completed for {}: {} bytes in {:?}",
            uri,
            result.len(),
            elapsed
        );
        result
    } else {
        // Local storage: use regular get()
        trace!("Using regular get() for local storage URI: {}", uri);
        store
            .get(uri)
            .await
            .with_context(|| format!("Failed to get object from URI: {}", uri))?
    };

    trace!(
        "GET operation completed successfully for URI: {}, {} bytes retrieved",
        uri,
        bytes.len()
    );
    Ok(bytes) // Zero-copy: return Bytes directly
}

/// Chunked read implementation for optimal direct:// performance
///
/// **INTERNAL USE ONLY - Called only for direct:// URIs with files >8 MiB**
///
/// Uses get_range() with 4 MiB chunks to achieve 173x better performance
/// than whole-file reads for direct:// URIs. This optimization is NOT
/// beneficial for cloud storage backends (s3://, gs://, az://) where
/// multiple HTTP requests add latency.
///
/// # Safety
/// This function should NEVER be called for cloud storage URIs.
async fn get_object_chunked(uri: &str, file_size: u64) -> anyhow::Result<bytes::Bytes> {
    // Safety check: Ensure this is only called for direct:// URIs
    if !uri.starts_with("direct://") {
        bail!(
            "INTERNAL ERROR: get_object_chunked called for non-direct:// URI: {}",
            uri
        );
    }

    let store = create_store_with_logger(uri)?;
    trace!(
        "Chunked read starting for URI: {}, size: {} bytes",
        uri,
        file_size
    );

    // Use BytesMut for zero-copy assembly
    let mut result = bytes::BytesMut::with_capacity(file_size as usize);
    let mut offset = 0u64;
    let chunk_size = DIRECT_IO_CHUNK_SIZE as u64;

    while offset < file_size {
        let remaining = file_size - offset;
        let chunk_len = remaining.min(chunk_size);

        trace!("Fetching chunk at offset {} (length {})", offset, chunk_len);

        // get_range(uri, offset, length)
        let chunk_bytes = store
            .get_range(uri, offset, Some(chunk_len))
            .await
            .with_context(|| format!("Failed to read chunk at offset {} from {}", offset, uri))?;

        result.extend_from_slice(&chunk_bytes);
        offset += chunk_len;
    }

    trace!(
        "Chunked read completed: {} bytes in {} chunks",
        result.len(),
        file_size.div_ceil(chunk_size)
    );
    Ok(result.freeze()) // Zero-copy: BytesMut→Bytes
}

/// Multi-backend PUT operation using ObjectStore trait (zero-copy with Bytes)
pub async fn put_object_multi_backend(uri: &str, data: bytes::Bytes) -> anyhow::Result<()> {
    trace!(
        "PUT operation starting for URI: {}, {} bytes",
        uri,
        data.len()
    );
    let store = create_store_with_logger(uri)?;
    trace!("ObjectStore created successfully for URI: {}", uri);

    // Use ObjectStore put method with full URI (s3dlio handles URI parsing)
    // Zero-copy: Bytes is Arc-like, clone() just increments refcount
    store
        .put(uri, data)
        .await
        .with_context(|| format!("Failed to put object to URI: {}", uri))?;

    trace!("PUT operation completed successfully for URI: {}", uri);
    Ok(())
}

/// Multi-backend LIST operation using ObjectStore trait
pub async fn list_objects_multi_backend(uri: &str) -> anyhow::Result<Vec<String>> {
    trace!("LIST operation starting for URI: {}", uri);
    let store = create_store_with_logger(uri)?;
    trace!("ObjectStore created successfully for URI: {}", uri);

    // Use ObjectStore list method with full URI and recursive=true (s3dlio handles URI parsing)
    let keys = store
        .list(uri, true)
        .await
        .with_context(|| format!("Failed to list objects from URI: {}", uri))?;

    trace!(
        "LIST operation completed successfully for URI: {}, {} objects found",
        uri,
        keys.len()
    );
    Ok(keys)
}

/// Multi-backend STAT operation using ObjectStore trait
/// Uses s3dlio's native stat() method (v0.8.8+)
pub async fn stat_object_multi_backend(uri: &str) -> anyhow::Result<u64> {
    trace!("STAT operation starting for URI: {}", uri);
    let store = create_store_with_logger(uri)?;
    trace!("ObjectStore created successfully for URI: {}", uri);

    // Use s3dlio's native stat() method for proper HEAD/metadata operations
    let metadata = store
        .stat(uri)
        .await
        .with_context(|| format!("Failed to stat object from URI: {}", uri))?;

    let size = metadata.size;
    trace!(
        "STAT operation completed successfully for URI: {}, size: {} bytes",
        uri,
        size
    );
    Ok(size)
}

/// Multi-backend DELETE operation using ObjectStore trait
pub async fn delete_object_multi_backend(uri: &str) -> anyhow::Result<()> {
    trace!("DELETE operation starting for URI: {}", uri);
    let store = create_store_with_logger(uri)?;
    trace!("ObjectStore created successfully for URI: {}", uri);

    // Use ObjectStore delete method with full URI (s3dlio handles URI parsing)
    store
        .delete(uri)
        .await
        .with_context(|| format!("Failed to delete object from URI: {}", uri))?;

    trace!("DELETE operation completed successfully for URI: {}", uri);
    Ok(())
}

// -----------------------------------------------------------------------------
// ObjectStore caching for connection pool reuse (v0.7.3+)
// -----------------------------------------------------------------------------

/// Store cache type for efficient connection pooling across operations.
/// Uses base URI as key to reuse HTTP clients and connection pools.
/// Pre-created ObjectStore pool for workload execution (NO MUTEX - read-only after init)
/// All stores are created ONCE before workers start, eliminating lock contention in hot path
/// Workers do direct HashMap access with zero synchronization overhead (1,866x performance improvement!)
pub type PreCreatedStores = Arc<std::collections::HashMap<String, Arc<Box<dyn ObjectStore>>>>;

/// Store cache with lazy creation (for replay module which processes unknown URIs from log files)
/// Uses Mutex for thread-safe lazy initialization - NOT used in hot I/O path of workload execution
pub type StoreCache =
    Arc<std::sync::Mutex<std::collections::HashMap<String, Arc<Box<dyn ObjectStore>>>>>;

/// Multi-endpoint store cache for per-endpoint statistics collection (v0.8.22+)
/// Parallel to StoreCache, stores concrete MultiEndpointStore instances for stats access.
/// Key format: "multi_ep:{strategy}:{endpoints}:{range_config}:{cache_mode}"
pub type MultiEndpointCache =
    Arc<std::sync::Mutex<std::collections::HashMap<String, Arc<s3dlio::MultiEndpointStore>>>>;

/// HashMap key for the pre-created MultiEndpointStore used by ALL operation types
/// (put, get, list, stat, delete) when a `multi_endpoint:` block is present.
/// Impossible to collide with any real storage URI.
const MULTI_EP_STORE_KEY: &str = "__multi_endpoint_store__";

/// Extract base URI from full URI (protocol + bucket/container, no path)
/// Examples:
///   "s3://bucket/path/file.dat" -> "s3://bucket"
///   "file:///mnt/nvme/data/file.dat" -> "file:///mnt/nvme"
///   "az://container/file.dat" ->"az://container"
fn extract_base_uri(uri: &str) -> String {
    if let Some(idx) = uri.find("://") {
        let after_proto = &uri[idx + 3..];
        if let Some(slash_idx) = after_proto.find('/') {
            uri[..idx + 3 + slash_idx].to_string()
        } else {
            uri.to_string()
        }
    } else {
        uri.to_string()
    }
}

/// Get ObjectStore from pre-created pool (NO LOCKING - direct HashMap access for workload execution)
/// All stores were created during initialization, so this is a simple lookup with zero contention
///
/// # Arguments
/// * `use_multi_endpoint` - When true, return the pre-created MultiEndpointStore instead of
///   looking up by URI.  The MultiEndpointStore handles endpoint selection and URI rewriting
///   internally (round-robin or least-connections).
fn get_cached_store(
    uri: &str,
    cache: &PreCreatedStores,
    _multi_ep_cache: &MultiEndpointCache,
    _config: &Config,
    _agent_config: Option<&crate::config::AgentConfig>,
    use_multi_endpoint: bool,
) -> anyhow::Result<Arc<Box<dyn ObjectStore>>> {
    if use_multi_endpoint {
        return cache.get(MULTI_EP_STORE_KEY).cloned().ok_or_else(|| {
            anyhow!(
                "multi_endpoint: block present but MultiEndpointStore was not pre-created \
                 (internal error — this should not happen)."
            )
        });
    }

    // Extract base URI and lookup in pre-created cache
    // NO mutex, NO locking - just a simple HashMap read!
    let base_uri = extract_base_uri(uri);

    cache
        .get(&base_uri)
        .cloned()
        .ok_or_else(|| anyhow!("Store not found for base URI: {} (from {})", base_uri, uri))
}

// -----------------------------------------------------------------------------
// Internal config-aware variants (used by workload::run with YAML configs)
// -----------------------------------------------------------------------------

/// A storage call within the job's time limit where the gate does not apply it (outside an agent). In an agent the job
/// gate applies the limit to every storage operation, so the call goes as it is (B-005).
async fn limited<T>(op: &str, uri: &str, call: impl std::future::Future<Output = T>) -> Result<T> {
    match crate::job_gate::limit_outside_gate() {
        Some(limit) => tokio::time::timeout(limit, call).await.map_err(|_| {
            anyhow!(
                "storage operation {op} on {uri} took longer than its time limit of {} s (op_timeout_secs)",
                limit.as_secs_f64()
            )
        }),
        None => Ok(call.await),
    }
}

/// Internal GET operation with cached store (for performance-critical workloads)
///
/// # Arguments
/// * `use_multi_endpoint` - When true, route through MultiEndpointStore for load balancing (v0.8.23+)
async fn get_object_cached(
    uri: &str,
    cache: &PreCreatedStores,
    multi_ep_cache: &MultiEndpointCache,
    config: &Config,
    agent_config: Option<&crate::config::AgentConfig>,
    use_multi_endpoint: bool,
) -> anyhow::Result<bytes::Bytes> {
    trace!("GET operation (cached store) starting for URI: {}", uri);
    let store = get_cached_store(
        uri,
        cache,
        multi_ep_cache,
        config,
        agent_config,
        use_multi_endpoint,
    )?;

    let bytes = limited("get", uri, store.get(uri))
        .await?
        .with_context(|| format!("Failed to get object from URI: {}", uri))?;

    // v0.8.71: Detect zero-byte returns from stalled/reset gRPC subchannels.
    // GCS sometimes returns Ok(empty) instead of an error on degraded connections.
    // Treat as a retriable error so it goes through ErrorHandlingConfig logic.
    if bytes.is_empty() {
        return Err(anyhow!("GET returned empty body (0 bytes): {}", uri));
    }

    trace!(
        "GET operation completed successfully for URI: {}, {} bytes retrieved",
        uri,
        bytes.len()
    );
    Ok(bytes) // Zero-copy: return Bytes directly
}

/// Internal PUT operation with cached store (for performance-critical workloads)
///
/// Returns the duration of the underlying `store.put()` call only (external / I/O latency).
/// The caller can compare this against the total call time to derive internal overhead.
///
/// # Arguments
/// * `use_multi_endpoint` - When true, route through MultiEndpointStore for load balancing (v0.8.23+)
async fn put_object_cached(
    uri: &str,
    data: bytes::Bytes, // Zero-copy: Bytes instead of &[u8]
    cache: &PreCreatedStores,
    multi_ep_cache: &MultiEndpointCache,
    config: &Config,
    agent_config: Option<&crate::config::AgentConfig>,
    use_multi_endpoint: bool,
) -> anyhow::Result<Duration> {
    trace!(
        "PUT operation (cached store) starting for URI: {}, {} bytes",
        uri,
        data.len()
    );
    let store = get_cached_store(
        uri,
        cache,
        multi_ep_cache,
        config,
        agent_config,
        use_multi_endpoint,
    )?;

    // Measure only the I/O wait time (external latency): from handoff to store until response.
    let t_io = Instant::now();
    limited("put", uri, store.put(uri, data))
        .await?
        .with_context(|| format!("Failed to put object to URI: {}", uri))?;
    let io_duration = t_io.elapsed();

    trace!("PUT operation completed successfully for URI: {}", uri);
    Ok(io_duration)
}

/// Internal DELETE operation with cached store (for performance-critical workloads)
///
/// # Arguments
/// * `use_multi_endpoint` - When true, route through MultiEndpointStore for load balancing (v0.8.23+)
async fn delete_object_cached(
    uri: &str,
    cache: &PreCreatedStores,
    multi_ep_cache: &MultiEndpointCache,
    config: &Config,
    agent_config: Option<&crate::config::AgentConfig>,
    use_multi_endpoint: bool,
) -> anyhow::Result<()> {
    trace!("DELETE operation (cached store) starting for URI: {}", uri);
    let store = get_cached_store(
        uri,
        cache,
        multi_ep_cache,
        config,
        agent_config,
        use_multi_endpoint,
    )?;

    limited("delete", uri, store.delete(uri))
        .await?
        .with_context(|| format!("Failed to delete object from URI: {}", uri))?;

    trace!("DELETE operation completed successfully for URI: {}", uri);
    Ok(())
}

/// Internal LIST operation with cached store (for performance-critical workloads)
///
/// # Arguments
/// * `use_multi_endpoint` - When true, route through MultiEndpointStore for load balancing (v0.8.23+)
async fn list_objects_cached(
    uri: &str,
    cache: &PreCreatedStores,
    multi_ep_cache: &MultiEndpointCache,
    config: &Config,
    agent_config: Option<&crate::config::AgentConfig>,
    use_multi_endpoint: bool,
) -> anyhow::Result<Vec<String>> {
    trace!("LIST operation (cached store) starting for URI: {}", uri);
    let store = get_cached_store(
        uri,
        cache,
        multi_ep_cache,
        config,
        agent_config,
        use_multi_endpoint,
    )?;

    let keys = limited("list", uri, store.list(uri, true))
        .await?
        .with_context(|| format!("Failed to list objects from URI: {}", uri))?;

    trace!(
        "LIST operation completed successfully for URI: {}, {} objects found",
        uri,
        keys.len()
    );
    Ok(keys)
}

/// Internal STAT operation with cached store (for performance-critical workloads)
///
/// # Arguments
/// * `use_multi_endpoint` - When true, route through MultiEndpointStore for load balancing (v0.8.23+)
async fn stat_object_cached(
    uri: &str,
    cache: &PreCreatedStores,
    multi_ep_cache: &MultiEndpointCache,
    config: &Config,
    agent_config: Option<&crate::config::AgentConfig>,
    use_multi_endpoint: bool,
) -> anyhow::Result<u64> {
    trace!("STAT operation (cached store) starting for URI: {}", uri);
    let store = get_cached_store(
        uri,
        cache,
        multi_ep_cache,
        config,
        agent_config,
        use_multi_endpoint,
    )?;

    let metadata = limited("stat", uri, store.stat(uri))
        .await?
        .with_context(|| format!("Failed to stat object from URI: {}", uri))?;

    let size = metadata.size;
    trace!(
        "STAT operation completed successfully for URI: {}, size: {} bytes",
        uri,
        size
    );
    Ok(size)
}

// -----------------------------------------------------------------------------
// Internal config-aware variants (used by workload::run with YAML configs)
// -----------------------------------------------------------------------------

/// Internal MKDIR operation with config support (for filesystem backends)
async fn mkdir_with_config(
    uri: &str,
    range_config: Option<&crate::config::RangeEngineConfig>,
    page_cache_mode: Option<crate::config::PageCacheMode>,
) -> anyhow::Result<()> {
    trace!("MKDIR operation (with config) starting for URI: {}", uri);
    let store = create_store_with_logger_and_config(uri, range_config, page_cache_mode)?;

    store
        .mkdir(uri)
        .await
        .with_context(|| format!("Failed to create directory at URI: {}", uri))?;

    trace!("MKDIR operation completed successfully for URI: {}", uri);
    Ok(())
}

/// Internal RMDIR operation with config support (for filesystem backends)
async fn rmdir_with_config(
    uri: &str,
    recursive: bool,
    range_config: Option<&crate::config::RangeEngineConfig>,
    page_cache_mode: Option<crate::config::PageCacheMode>,
) -> anyhow::Result<()> {
    trace!(
        "RMDIR operation (with config, recursive={}) starting for URI: {}",
        recursive,
        uri
    );
    let store = create_store_with_logger_and_config(uri, range_config, page_cache_mode)?;

    store
        .rmdir(uri, recursive)
        .await
        .with_context(|| format!("Failed to remove directory at URI: {}", uri))?;

    trace!("RMDIR operation completed successfully for URI: {}", uri);
    Ok(())
}

// -----------------------------------------------------------------------------
// NON-LOGGING variants for replay (avoid logging replay operations)
// -----------------------------------------------------------------------------

/// GET operation WITHOUT logging (for replay)
pub async fn get_object_no_log(uri: &str) -> anyhow::Result<bytes::Bytes> {
    let store = create_store_for_uri_unlogged(uri)?;
    let bytes = store
        .get(uri)
        .await
        .with_context(|| format!("Failed to get object from URI: {}", uri))?;
    // Zero-copy: return Bytes directly
    Ok(bytes)
}

/// PUT operation WITHOUT logging (for replay)
pub async fn put_object_no_log(uri: &str, data: bytes::Bytes) -> anyhow::Result<()> {
    let store = create_store_for_uri_unlogged(uri)?;
    store
        .put(uri, data)
        .await // Zero-copy: Bytes passed directly
        .with_context(|| format!("Failed to put object to URI: {}", uri))
}

/// LIST operation WITHOUT logging (for replay)
pub async fn list_objects_no_log(uri: &str) -> anyhow::Result<Vec<String>> {
    let store = create_store_for_uri_unlogged(uri)?;
    store
        .list(uri, true)
        .await
        .with_context(|| format!("Failed to list objects from URI: {}", uri))
}

/// STAT operation WITHOUT logging (for replay)
pub async fn stat_object_no_log(uri: &str) -> anyhow::Result<u64> {
    let store = create_store_for_uri_unlogged(uri)?;
    let metadata = store
        .stat(uri)
        .await
        .with_context(|| format!("Failed to stat object at URI: {}", uri))?;
    Ok(metadata.size)
}

/// DELETE operation WITHOUT logging (for replay)
pub async fn delete_object_no_log(uri: &str) -> anyhow::Result<()> {
    let store = create_store_for_uri_unlogged(uri)?;
    store
        .delete(uri)
        .await
        .with_context(|| format!("Failed to delete object from URI: {}", uri))
}

// -----------------------------------------------------------------------------
// Cached operations for replay (v0.8.9+) - efficient store reuse
// -----------------------------------------------------------------------------

/// Get or create an ObjectStore from cache (simple version for replay).
/// Uses base URI as cache key for connection pool reuse.
pub fn get_or_create_store(
    uri: &str,
    cache: &StoreCache,
) -> anyhow::Result<Arc<Box<dyn ObjectStore>>> {
    // Extract base URI (protocol + bucket/container)
    let base_uri = if let Some(idx) = uri.find("://") {
        let after_proto = &uri[idx + 3..];
        if let Some(slash_idx) = after_proto.find('/') {
            &uri[..idx + 3 + slash_idx]
        } else {
            uri
        }
    } else {
        uri
    };

    // Check cache first
    {
        let cache_lock = cache.lock().unwrap();
        if let Some(store) = cache_lock.get(base_uri) {
            return Ok(Arc::clone(store));
        }
    }

    // Not in cache - create new store
    let store = create_store_for_uri_unlogged(uri)?;
    let arc_store = Arc::new(store);

    // Add to cache
    {
        let mut cache_lock = cache.lock().unwrap();
        cache_lock.insert(base_uri.to_string(), Arc::clone(&arc_store));
    }

    Ok(arc_store)
}

/// GET operation with cached store (for replay - no per-call store creation)
pub async fn get_object_cached_simple(
    uri: &str,
    cache: &StoreCache,
) -> anyhow::Result<bytes::Bytes> {
    let store = get_or_create_store(uri, cache)?;
    let bytes = store
        .get(uri)
        .await
        .with_context(|| format!("Failed to get object from URI: {}", uri))?;
    Ok(bytes) // Zero-copy: return Bytes directly
}

/// PUT operation with cached store (for replay - no per-call store creation)
pub async fn put_object_cached_simple(
    uri: &str,
    data: bytes::Bytes,
    cache: &StoreCache,
) -> anyhow::Result<()> {
    let store = get_or_create_store(uri, cache)?;
    store
        .put(uri, data)
        .await // Zero-copy: Bytes passed directly
        .with_context(|| format!("Failed to put object to URI: {}", uri))
}

/// DELETE operation with cached store (for replay - no per-call store creation)
pub async fn delete_object_cached_simple(uri: &str, cache: &StoreCache) -> anyhow::Result<()> {
    let store = get_or_create_store(uri, cache)?;
    store
        .delete(uri)
        .await
        .with_context(|| format!("Failed to delete object from URI: {}", uri))
}

/// LIST operation with cached store (for replay - no per-call store creation)
pub async fn list_objects_cached_simple(
    uri: &str,
    cache: &StoreCache,
) -> anyhow::Result<Vec<String>> {
    let store = get_or_create_store(uri, cache)?;
    store
        .list(uri, true)
        .await
        .with_context(|| format!("Failed to list objects from URI: {}", uri))
}

/// STAT operation with cached store (for replay - no per-call store creation)
pub async fn stat_object_cached_simple(uri: &str, cache: &StoreCache) -> anyhow::Result<u64> {
    let store = get_or_create_store(uri, cache)?;
    let metadata = store
        .stat(uri)
        .await
        .with_context(|| format!("Failed to stat object from URI: {}", uri))?;
    Ok(metadata.size)
}

// -----------------------------------------------------------------------------
// New summary/aggregation types
// -----------------------------------------------------------------------------
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct OpAgg {
    pub bytes: u64,
    pub ops: u64,
    pub mean_us: u64,
    pub p50_us: u64,
    pub p95_us: u64,
    pub p99_us: u64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SizeBins {
    // bucket_index -> (ops, bytes)
    pub by_bucket: HashMap<usize, (u64, u64)>,
}

impl SizeBins {
    pub fn add(&mut self, size_bytes: u64) {
        let b = bucket_index(size_bytes as usize);
        let e = self.by_bucket.entry(b).or_insert((0, 0));
        e.0 += 1;
        e.1 += size_bytes;
    }

    pub fn merge_from(&mut self, other: &SizeBins) {
        for (k, (ops, bytes)) in &other.by_bucket {
            let e = self.by_bucket.entry(*k).or_insert((0, 0));
            e.0 += ops;
            e.1 += bytes;
        }
    }
}

// Serializable summary for IPC between processes (v0.7.3+)
// Uses base64-encoded histogram serialization for lossless merging
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IpcSummary {
    pub wall_seconds: f64,
    pub total_bytes: u64,
    pub total_ops: u64,
    pub p50_us: u64,
    pub p95_us: u64,
    pub p99_us: u64,
    pub get: OpAgg,
    pub put: OpAgg,
    pub meta: OpAgg,
    pub get_bins: SizeBins,
    pub put_bins: SizeBins,
    pub meta_bins: SizeBins,

    // Serialized histograms (base64-encoded v2 format)
    // Each is Vec<String> with one entry per bucket
    pub get_hists_serialized: Vec<String>,
    pub put_hists_serialized: Vec<String>,
    pub meta_hists_serialized: Vec<String>,

    // v0.7.13: Error statistics
    pub total_errors: u64,
    pub error_rate: f64,

    #[serde(default)]
    pub direct_transfers: DirectTransfers,

    #[serde(default)]
    pub last_error: Option<String>,
}

impl IpcSummary {
    /// Create IpcSummary from Summary, serializing histograms
    pub fn from_summary(s: &Summary) -> Result<Self> {
        use base64::Engine;
        use hdrhistogram::serialization::Serializer;
        use hdrhistogram::serialization::V2Serializer;

        let serialize_ophists = |ophists: &crate::metrics::OpHists| -> Result<Vec<String>> {
            let mut serialized = Vec::new();
            for i in 0..ophists.buckets.len() {
                let hist = ophists.buckets[i].lock().unwrap();
                let mut buf = Vec::new();
                V2Serializer::new()
                    .serialize(&*hist, &mut buf)
                    .context("Failed to serialize histogram")?;
                let encoded = base64::engine::general_purpose::STANDARD.encode(&buf);
                serialized.push(encoded);
            }
            Ok(serialized)
        };

        Ok(IpcSummary {
            wall_seconds: s.wall_seconds,
            total_bytes: s.total_bytes,
            total_ops: s.total_ops,
            p50_us: s.p50_us,
            p95_us: s.p95_us,
            p99_us: s.p99_us,
            get: s.get.clone(),
            put: s.put.clone(),
            meta: s.meta.clone(),
            get_bins: s.get_bins.clone(),
            put_bins: s.put_bins.clone(),
            meta_bins: s.meta_bins.clone(),
            get_hists_serialized: serialize_ophists(&s.get_hists)?,
            put_hists_serialized: serialize_ophists(&s.put_hists)?,
            meta_hists_serialized: serialize_ophists(&s.meta_hists)?,
            total_errors: s.total_errors,
            error_rate: s.error_rate,
            direct_transfers: s.direct_transfers,
            last_error: s.last_error.clone(),
        })
    }
}

impl From<&Summary> for IpcSummary {
    fn from(s: &Summary) -> Self {
        // Fallback implementation - panics if serialization fails
        // Use from_summary() for proper error handling
        Self::from_summary(s).expect("Failed to serialize summary for IPC")
    }
}

// Old combined fields are kept for backward compatibility.
#[derive(Debug, Clone)]
pub struct Summary {
    pub wall_seconds: f64,
    pub total_bytes: u64,
    pub total_ops: u64,
    pub p50_us: u64,
    pub p95_us: u64,
    pub p99_us: u64,

    // New: per-op aggregates and size bins
    pub get: OpAgg,
    pub put: OpAgg,
    pub meta: OpAgg,
    pub get_bins: SizeBins,
    pub put_bins: SizeBins,
    pub meta_bins: SizeBins,

    // v0.5.1: Expose histograms for TSV export
    pub get_hists: crate::metrics::OpHists,
    pub put_hists: crate::metrics::OpHists,
    pub meta_hists: crate::metrics::OpHists,

    /// Internal PUT latency histogram: setup time before store.put() is called.
    /// Empty in distributed (multiprocess) mode; populated in standalone mode only.
    pub put_hists_setup: crate::metrics::OpHists,
    /// External PUT latency histogram: store.put() I/O wait time only.
    /// Empty in distributed (multiprocess) mode; populated in standalone mode only.
    pub put_hists_io: crate::metrics::OpHists,

    // v0.7.13: Error statistics
    pub total_errors: u64,
    pub error_rate: f64, // Errors per second at end of workload

    // v0.8.22: Multi-endpoint statistics (per-endpoint request/byte counts)
    pub endpoint_stats: Option<Vec<EndpointStatsSnapshot>>,

    /// `direct://` transfers of the measured run, over all its processes
    pub direct_transfers: DirectTransfers,

    /// The last operation error, with its whole chain of causes
    pub last_error: Option<String>,
}

impl Summary {
    /// A run in which there were errors and no operation at all succeeded is a failed run. For several processes or
    /// runtimes this is decided on the merged result.
    pub fn check_some_success(&self) -> Result<()> {
        if self.total_ops == 0 && self.total_errors > 0 {
            let last = self.last_error.as_deref().unwrap_or("not kept");
            return Err(anyhow!(
                "No operation succeeded: {} errors, the last: {last}",
                self.total_errors
            ));
        }
        Ok(())
    }
}

/// Snapshot of per-endpoint statistics (v0.8.22+)
/// Captured at end of workload to verify load balancing behavior
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EndpointStatsSnapshot {
    pub uri: String,
    pub total_requests: u64,
    pub bytes_read: u64,
    pub bytes_written: u64,
    pub error_count: u64,
    pub active_requests: usize,
}

// -----------------------------------------------------------------------------
// Worker stats merged at the end
// -----------------------------------------------------------------------------
#[derive(Default)]
struct WorkerStats {
    hist_get: crate::metrics::OpHists,
    hist_put: crate::metrics::OpHists,
    hist_meta: crate::metrics::OpHists,
    /// Internal PUT latency: time from start of PUT handler (after semaphore/rate-control)
    /// to the moment `store.put()` starts — covers data-gen, URI construction, Arc clones,
    /// and async scheduling/task-dispatch overhead.
    hist_put_setup: crate::metrics::OpHists,
    /// External PUT latency: time from `store.put()` call until the response returns —
    /// the true I/O wait time (syscall, network RTT, server processing).
    hist_put_io: crate::metrics::OpHists,
    get_bytes: u64,
    get_ops: u64,
    put_bytes: u64,
    put_ops: u64,
    meta_bytes: u64,
    meta_ops: u64,
    get_bins: SizeBins,
    put_bins: SizeBins,
    meta_bins: SizeBins,
}

/// Error tracking for workload resilience (v0.7.13+)
///
/// Tracks errors across all worker tasks to implement configurable error thresholds:
/// - Total error count (abort if exceeded)
/// - Error rate (errors/second - trigger backoff if exceeded)
/// - Recent error timestamps for rate calculation
#[derive(Clone)]
struct ErrorTracker {
    total_errors: Arc<AtomicU64>,
    recent_errors: Arc<Mutex<Vec<Instant>>>,
    /// The last operation error, with its whole chain of causes
    last_error: Arc<Mutex<Option<String>>>,
    config: crate::config::ErrorHandlingConfig,
}

impl ErrorTracker {
    fn new(config: crate::config::ErrorHandlingConfig) -> Self {
        Self {
            total_errors: Arc::new(AtomicU64::new(0)),
            recent_errors: Arc::new(Mutex::new(Vec::new())),
            last_error: Arc::new(Mutex::new(None)),
            config,
        }
    }

    /// Record an error and check if thresholds are exceeded
    /// Returns: (should_backoff, should_abort, total_errors, error_rate)
    fn record_error(&self) -> (bool, bool, u64, f64) {
        let now = Instant::now();
        let total = self.total_errors.fetch_add(1, Ordering::Relaxed) + 1;

        // Add to recent errors
        let mut recent = self.recent_errors.lock().unwrap();
        recent.push(now);

        // Clean up old errors outside the rate window
        let window_start = now - Duration::from_secs_f64(self.config.error_rate_window);
        recent.retain(|&t| t >= window_start);

        let errors_in_window = recent.len();
        let error_rate = errors_in_window as f64 / self.config.error_rate_window;

        let should_backoff = error_rate >= self.config.error_rate_threshold;
        let should_abort = total >= self.config.max_total_errors;

        (should_backoff, should_abort, total, error_rate)
    }

    fn keep_error(&self, operation_name: &str, error: &anyhow::Error) {
        *self.last_error.lock().unwrap() = Some(format!("{operation_name} error: {error:#}"));
    }

    fn last_error(&self) -> Option<String> {
        self.last_error.lock().unwrap().clone()
    }

    fn get_stats(&self) -> (u64, f64) {
        let total = self.total_errors.load(Ordering::Relaxed);
        let now = Instant::now();
        let mut recent = self.recent_errors.lock().unwrap();

        // Clean up old errors
        let window_start = now - Duration::from_secs_f64(self.config.error_rate_window);
        recent.retain(|&t| t >= window_start);

        let error_rate = recent.len() as f64 / self.config.error_rate_window;
        (total, error_rate)
    }
}

/// Configuration for retry with exponential backoff (v0.8.13)
#[derive(Debug, Clone)]
pub struct RetryConfig {
    pub max_retries: u32,
    pub initial_delay_ms: u64,
    pub max_delay_ms: u64,
    pub backoff_multiplier: f64,
    pub jitter_factor: f64,
}

impl Default for RetryConfig {
    fn default() -> Self {
        Self {
            max_retries: crate::constants::DEFAULT_MAX_RETRIES,
            initial_delay_ms: crate::constants::DEFAULT_INITIAL_RETRY_DELAY_MS,
            max_delay_ms: crate::constants::DEFAULT_MAX_RETRY_DELAY_MS,
            backoff_multiplier: crate::constants::DEFAULT_RETRY_BACKOFF_MULTIPLIER,
            jitter_factor: crate::constants::DEFAULT_RETRY_JITTER_FACTOR,
        }
    }
}

impl From<&crate::config::ErrorHandlingConfig> for RetryConfig {
    fn from(cfg: &crate::config::ErrorHandlingConfig) -> Self {
        Self {
            max_retries: cfg.max_retries,
            initial_delay_ms: cfg.initial_retry_delay_ms,
            max_delay_ms: cfg.max_retry_delay_ms,
            backoff_multiplier: cfg.retry_backoff_multiplier,
            jitter_factor: cfg.retry_jitter_factor,
        }
    }
}

/// Result of a retry operation
pub enum RetryResult<T> {
    /// Operation succeeded
    Success(T),
    /// All retries failed - contains the last error
    Failed(anyhow::Error),
}

/// Execute an async operation with retry and exponential backoff (v0.8.13)
///
/// This is a reusable utility for both workload and prepare phases.
///
/// # Arguments
/// * `operation_name` - Name for logging purposes
/// * `config` - Retry configuration (delays, multiplier, jitter)
/// * `op_fn` - The async operation to execute
///
/// # Returns
/// * `RetryResult::Success(T)` - Operation succeeded (possibly after retries)
/// * `RetryResult::Failed(Error)` - All retries exhausted
pub async fn retry_with_backoff<F, Fut, T>(
    operation_name: &str,
    config: &RetryConfig,
    op_fn: F,
) -> RetryResult<T>
where
    F: Fn() -> Fut,
    Fut: std::future::Future<Output = Result<T>>,
{
    let max_attempts = config.max_retries + 1; // Initial attempt + retries
    let mut current_delay_ms = config.initial_delay_ms as f64;
    let mut last_error: Option<anyhow::Error> = None;

    for attempt in 1..=max_attempts {
        match op_fn().await {
            Ok(result) => return RetryResult::Success(result),
            Err(e) => {
                last_error = Some(e);

                let is_last_attempt = attempt == max_attempts;

                if is_last_attempt {
                    debug!(
                        "❌ {} failed after {} attempts",
                        operation_name, max_attempts
                    );
                } else {
                    // Calculate delay with jitter
                    let jitter = if config.jitter_factor > 0.0 {
                        let mut rng = rand::rng();
                        let jitter_range = 1.0 - config.jitter_factor..=1.0 + config.jitter_factor;
                        rng.random_range(jitter_range)
                    } else {
                        1.0
                    };

                    let delay_with_jitter_ms =
                        (current_delay_ms * jitter).min(config.max_delay_ms as f64);
                    let delay = Duration::from_millis(delay_with_jitter_ms as u64);

                    trace!(
                        "🔄 Retrying {} (attempt {}/{}) in {:?}",
                        operation_name,
                        attempt + 1,
                        max_attempts,
                        delay
                    );

                    tokio::time::sleep(delay).await;

                    // Exponential backoff for next iteration
                    current_delay_ms = (current_delay_ms * config.backoff_multiplier)
                        .min(config.max_delay_ms as f64);
                }
            }
        }
    }

    RetryResult::Failed(last_error.unwrap_or_else(|| anyhow!("Unknown error in retry")))
}

/// Helper to execute an operation with error handling and retry logic (v0.7.13+)
///
/// v0.8.13: Added exponential backoff with jitter between retries
///
/// Returns: Ok(Some(result)) on success, Ok(None) on error (skip), Err on abort
async fn execute_with_error_handling<F, Fut, T>(
    operation_name: &str,
    error_tracker: &ErrorTracker,
    op_fn: F,
) -> Result<Option<T>>
where
    F: Fn() -> Fut,
    Fut: std::future::Future<Output = Result<T>>,
{
    let config = &error_tracker.config;
    let max_attempts = if config.retry_on_error {
        config.max_retries + 1 // Initial attempt + retries
    } else {
        1 // Single attempt, skip on error
    };

    // Track current backoff delay for exponential growth
    let mut current_delay_ms = config.initial_retry_delay_ms as f64;

    for attempt in 1..=max_attempts {
        match op_fn().await {
            Ok(result) => return Ok(Some(result)),
            Err(e) => {
                // Record error and check thresholds
                error_tracker.keep_error(operation_name, &e);
                let (should_backoff, should_abort, total_errors, error_rate) =
                    error_tracker.record_error();

                // Log individual error (visible with -vv debug level)
                debug!(
                    "❌ {} error (attempt {}/{}): {} [total_errors: {}, rate: {:.2}/sec]",
                    operation_name, attempt, max_attempts, e, total_errors, error_rate
                );

                if should_abort {
                    error!(
                        "❌ ERROR THRESHOLD EXCEEDED: {} total errors (max: {})",
                        total_errors, config.max_total_errors
                    );
                    error!("   Aborting workload to prevent further failures");
                    // The error that tipped it over says what went wrong (an operation past its time limit names
                    // itself and its object, B-005).
                    return Err(anyhow!(
                        "Aborting workload: {} total errors exceeded threshold of {}; the last: {} error: {:#}",
                        total_errors,
                        config.max_total_errors,
                        operation_name,
                        e
                    ));
                }

                // Check if we should apply high-error-rate backoff (separate from retry backoff)
                if should_backoff {
                    warn!(
                        "⚠️  HIGH ERROR RATE: {:.2} errors/sec (threshold: {:.2})",
                        error_rate, config.error_rate_threshold
                    );
                    warn!(
                        "   Backing off for {:?} to allow transient issues to clear",
                        config.backoff_duration
                    );
                    tokio::time::sleep(config.backoff_duration).await;
                }

                let is_last_attempt = attempt == max_attempts;

                if is_last_attempt {
                    // Last attempt failed - skip this operation and continue
                    // Log at warn level (visible with -v) - user should know operations are failing
                    warn!(
                        "⚠️  {} FAILED after {} attempts - SKIPPING (total errors: {})",
                        operation_name, max_attempts, total_errors
                    );
                    warn!("   Last error: {:#}", e);
                    return Ok(None); // Skip operation, don't abort workload
                } else {
                    // v0.8.13: Apply exponential backoff with jitter before retry
                    let jitter = if config.retry_jitter_factor > 0.0 {
                        use rand::Rng;
                        let mut rng = rand::rng();
                        // Jitter range: [1 - jitter_factor, 1 + jitter_factor]
                        let jitter_range =
                            1.0 - config.retry_jitter_factor..=1.0 + config.retry_jitter_factor;
                        rng.random_range(jitter_range)
                    } else {
                        1.0
                    };

                    let delay_with_jitter_ms =
                        (current_delay_ms * jitter).min(config.max_retry_delay_ms as f64);
                    let delay = Duration::from_millis(delay_with_jitter_ms as u64);

                    info!(
                        "🔄 Retrying {} (attempt {}/{}) in {:?} after error: {:#}",
                        operation_name,
                        attempt + 1,
                        max_attempts,
                        delay,
                        e
                    );

                    tokio::time::sleep(delay).await;

                    // Exponential backoff: multiply delay for next iteration
                    current_delay_ms = (current_delay_ms * config.retry_backoff_multiplier)
                        .min(config.max_retry_delay_ms as f64);
                }
            }
        }
    }

    // Should never reach here, but return None as fallback
    Ok(None)
}

/// Collect per-endpoint statistics from MultiEndpointStore instances.
/// Returns None if no multi-endpoint stores are found, otherwise returns a Vec
/// with stats for each endpoint across all cached MultiEndpointStore instances.
///
/// v0.8.23: Made public for use by prepare phase
pub fn collect_endpoint_stats(
    multi_ep_cache: &MultiEndpointCache,
) -> Option<Vec<EndpointStatsSnapshot>> {
    let cache = multi_ep_cache.lock().unwrap();

    if cache.is_empty() {
        return None;
    }

    let mut all_stats = Vec::new();

    for multi_store in cache.values() {
        // Get per-endpoint stats from s3dlio MultiEndpointStore
        let endpoint_stats = multi_store.get_all_stats();

        for (endpoint_uri, s3dlio_stats) in endpoint_stats {
            // Convert s3dlio::EndpointStatsSnapshot to sai3-bench::EndpointStatsSnapshot
            all_stats.push(EndpointStatsSnapshot {
                uri: endpoint_uri,
                total_requests: s3dlio_stats.total_requests,
                bytes_read: s3dlio_stats.bytes_read,
                bytes_written: s3dlio_stats.bytes_written,
                error_count: s3dlio_stats.error_count,
                active_requests: s3dlio_stats.active_requests,
            });
        }
    }

    if all_stats.is_empty() {
        None
    } else {
        debug!(
            "Collected endpoint stats from {} MultiEndpointStore instance(s), {} total endpoints",
            cache.len(),
            all_stats.len()
        );
        Some(all_stats)
    }
}

/// Whether each worker should have a thread of its own. For local files it should: its data, its buffer and its system calls then stay
/// near one core, and the system places the threads well by itself. On a runtime shared by all, an operation goes on in
/// whatever thread is free, with whatever buffer was returned last, and on a large machine that costs a third of the CPU
/// time and a fifth of the speed. Object storage waits for the network and not for system calls: there the runtime is right.
///
/// Whether the system allows so many threads is another question: see [`crate::thread_limits::room_for`].
pub(crate) fn workers_want_threads(cfg: &Config) -> bool {
    let local = match &cfg.multi_endpoint {
        Some(me) => me.endpoints.iter().all(|uri| store_is_local(uri)),
        None => cfg.workload.iter().all(|w| {
            store_is_local(&match &w.spec {
                op @ OpSpec::Get { .. } => cfg.get_uri(op),
                op @ OpSpec::Put { .. } => cfg.get_put_size_spec(op).0,
                op => cfg.get_meta_uri(op),
            })
        }),
    };
    local && cfg.concurrency <= WORKER_THREADS_MAX
}

/// One measured run in this process. A run in which nothing succeeded is an error.
pub async fn run(cfg: &Config, tree_manifest: Option<TreeManifest>) -> Result<Summary> {
    let summary = run_unchecked(cfg, tree_manifest).await?;
    summary.check_some_success()?;
    Ok(summary)
}

/// [`run`] without [`Summary::check_some_success`]: for one of several processes or runtimes, whose caller decides on
/// the merged result.
pub async fn run_unchecked(cfg: &Config, tree_manifest: Option<TreeManifest>) -> Result<Summary> {
    // The job's limit (an agent began the job already; its counts stay across stages)
    crate::job_gate::set_op_limit_for_job(cfg.op_limit_secs());
    info!(
        "Starting workload execution: duration={:?}, concurrency={}",
        cfg.duration, cfg.concurrency
    );

    // CRITICAL: Initialize RNG seed for THIS RUN
    // Combines PID + nanosecond timestamp to ensure each run generates different data
    // This prevents successive runs from generating identical data patterns
    crate::data_gen_pool::set_global_rng_seed(None);

    let start = Instant::now();
    let deadline = start + cfg.duration;
    info!("⏱  Workload timer: start={:?}, duration={:.1}s, workers will exit at deadline (now + {:.1}s)",
        start, cfg.duration.as_secs_f64(), cfg.duration.as_secs_f64());

    // Detect if we need separate object pools for mixed DELETE + (GET|STAT) workloads
    let (has_delete, has_readonly) = detect_pool_requirements(&cfg.workload);
    let needs_separate_pools = has_delete && has_readonly;

    if needs_separate_pools {
        info!("Mixed workload detected: Using separate readonly and deletable object pools");
        println!("Mixed workload: Using separate object pools (readonly for GET/STAT, deletable for DELETE)");
    }

    // Pre-resolve GET, DELETE, and STAT sources once
    // SKIP pre-resolution when using directory tree mode (path_selector handles selection)
    info!(
        "Pre-resolving operation patterns for {} operations",
        cfg.workload.len()
    );

    // Count operations that need resolution
    let mut get_count = 0;
    let mut delete_count = 0;
    let mut stat_count = 0;
    for wo in &cfg.workload {
        match &wo.spec {
            OpSpec::Get { .. } => get_count += 1,
            OpSpec::Delete { .. } => delete_count += 1,
            OpSpec::Stat { .. } => stat_count += 1,
            _ => {}
        }
    }

    let total_patterns = get_count + delete_count + stat_count;

    // Skip URI pre-resolution when in directory tree mode
    // PathSelector will dynamically select files from the tree
    let mut pre = PreResolved::default();
    if tree_manifest.is_none() && total_patterns > 0 {
        println!(
            "Resolving {} operation patterns ({} GET, {} DELETE, {} STAT)...",
            total_patterns, get_count, delete_count, stat_count
        );

        // v0.8.24: Create multi-endpoint store for pattern resolution if configured
        // This is needed to list objects distributed across multiple endpoints
        let multi_store_for_resolution: Option<Box<dyn ObjectStore>> = if let Some(ref me_cfg) =
            cfg.multi_endpoint
        {
            let strategy = match me_cfg.strategy.as_str() {
                "least_connections" => s3dlio::LoadBalanceStrategy::LeastConnections,
                _ => s3dlio::LoadBalanceStrategy::RoundRobin,
            };
            match s3dlio::MultiEndpointStore::new(
                me_cfg.endpoints.clone(),
                strategy,
                None, // thread_count_per_endpoint - let s3dlio decide
            ) {
                Ok(store) => {
                    info!(
                        "Created MultiEndpointStore for pattern resolution ({} endpoints)",
                        me_cfg.endpoints.len()
                    );
                    Some(crate::job_gate::gated_remote(Box::new(
                        ArcMultiEndpointWrapper(Arc::new(store)),
                    )))
                }
                Err(e) => {
                    warn!("Failed to create MultiEndpointStore for pattern resolution: {:#}. Falling back to single-endpoint.", e);
                    None
                }
            }
        } else {
            None
        };

        for wo in &cfg.workload {
            match &wo.spec {
                OpSpec::Get { .. } => {
                    let original_uri = cfg.get_uri(&wo.spec);
                    let uri = rewrite_pattern_for_pool(&original_uri, false, needs_separate_pools);

                    if needs_separate_pools && uri != original_uri {
                        info!(
                            "Rewriting GET pattern for readonly pool: {} -> {}",
                            original_uri, uri
                        );
                    }
                    info!("Resolving GET pattern: {}", uri);

                    // Use multi-endpoint resolution whenever a multi_endpoint block is present.
                    let prefetch_result = if cfg.multi_endpoint.is_some() {
                        if let Some(ref multi_store) = multi_store_for_resolution {
                            prefetch_uris_multi_endpoint(&uri, multi_store.as_ref()).await
                        } else {
                            prefetch_uris_multi_backend(&uri).await
                        }
                    } else {
                        prefetch_uris_multi_backend(&uri).await
                    };

                    match prefetch_result {
                        Ok(full_uris) if !full_uris.is_empty() => {
                            info!("Found {} objects for GET pattern: {}", full_uris.len(), uri);

                            // v0.9.10: Pre-stat objects for size caching (cloud storage optimization)
                            // This eliminates HEAD overhead on subsequent get_optimized() calls
                            // ONLY run when RangeEngine is enabled, since that's when we need object sizes
                            let should_prestat = (uri.starts_with("s3://")
                                || uri.starts_with("gs://")
                                || uri.starts_with("gcs://")
                                || uri.starts_with("az://"))
                                && cfg
                                    .range_engine
                                    .as_ref()
                                    .map(|re| re.enabled)
                                    .unwrap_or(false);

                            if should_prestat {
                                let store = create_store_for_uri(&uri)?;
                                let start = std::time::Instant::now();
                                match store.pre_stat_and_cache(&full_uris, 100).await {
                                    Ok(cached_count) => {
                                        info!("Pre-statted {} objects in {:?} (size cache populated for RangeEngine)",
                                          cached_count, start.elapsed());
                                    }
                                    Err(e) => {
                                        // Non-fatal: pre-stat optimization failed, but workload can continue
                                        warn!("Pre-stat failed (workload will continue): {:#}", e);
                                    }
                                }
                            }

                            pre.get_lists.push(UriSource {
                                full_uris: Arc::new(RwLock::new(full_uris.clone())),
                                uri: uri.clone(),
                            });
                        }
                        Ok(_) => {
                            return Err(anyhow!("No URIs found for GET pattern: {}", uri));
                        }
                        Err(e) => {
                            return Err(anyhow!("Failed to resolve GET pattern {}: {:#}", uri, e));
                        }
                    }
                }
                OpSpec::Delete { .. } => {
                    let original_uri = cfg.get_meta_uri(&wo.spec);
                    let uri = rewrite_pattern_for_pool(&original_uri, true, needs_separate_pools);

                    if needs_separate_pools && uri != original_uri {
                        info!(
                            "Rewriting DELETE pattern for deletable pool: {} -> {}",
                            original_uri, uri
                        );
                    }
                    info!("Resolving DELETE pattern: {}", uri);

                    // Use multi-endpoint resolution whenever a multi_endpoint block is present.
                    let prefetch_result = if cfg.multi_endpoint.is_some() {
                        if let Some(ref multi_store) = multi_store_for_resolution {
                            prefetch_uris_multi_endpoint(&uri, multi_store.as_ref()).await
                        } else {
                            prefetch_uris_multi_backend(&uri).await
                        }
                    } else {
                        prefetch_uris_multi_backend(&uri).await
                    };

                    match prefetch_result {
                        Ok(full_uris) if !full_uris.is_empty() => {
                            info!(
                                "Found {} objects for DELETE pattern: {}",
                                full_uris.len(),
                                uri
                            );
                            pre.delete_lists.push(UriSource {
                                full_uris: Arc::new(RwLock::new(full_uris.clone())),
                                uri: uri.clone(),
                            });
                        }
                        Ok(_) => {
                            return Err(anyhow!("No URIs found for DELETE pattern: {}", uri));
                        }
                        Err(e) => {
                            return Err(anyhow!(
                                "Failed to resolve DELETE pattern {}: {:#}",
                                uri,
                                e
                            ));
                        }
                    }
                }
                OpSpec::Stat { .. } => {
                    let original_uri = cfg.get_meta_uri(&wo.spec);
                    let uri = rewrite_pattern_for_pool(&original_uri, false, needs_separate_pools);

                    if needs_separate_pools && uri != original_uri {
                        info!(
                            "Rewriting STAT pattern for readonly pool: {} -> {}",
                            original_uri, uri
                        );
                    }
                    info!("Resolving STAT pattern: {}", uri);

                    // Use multi-endpoint resolution whenever a multi_endpoint block is present.
                    let prefetch_result = if cfg.multi_endpoint.is_some() {
                        if let Some(ref multi_store) = multi_store_for_resolution {
                            prefetch_uris_multi_endpoint(&uri, multi_store.as_ref()).await
                        } else {
                            prefetch_uris_multi_backend(&uri).await
                        }
                    } else {
                        prefetch_uris_multi_backend(&uri).await
                    };

                    match prefetch_result {
                        Ok(full_uris) if !full_uris.is_empty() => {
                            info!(
                                "Found {} objects for STAT pattern: {}",
                                full_uris.len(),
                                uri
                            );
                            pre.stat_lists.push(UriSource {
                                full_uris: Arc::new(RwLock::new(full_uris.clone())),
                                uri: uri.clone(),
                            });
                        }
                        Ok(_) => {
                            return Err(anyhow!("No URIs found for STAT pattern: {}", uri));
                        }
                        Err(e) => {
                            return Err(anyhow!("Failed to resolve STAT pattern {}: {:#}", uri, e));
                        }
                    }
                }
                _ => {} // PUT and LIST don't need pre-resolution
            }
        }
    } else if tree_manifest.is_some() {
        // Directory tree mode: No pre-resolution needed
        // PathSelector will dynamically select files from the tree at runtime
        println!("Directory tree mode: Using PathSelector for dynamic file selection");
        info!(
            "Skipping URI pre-resolution (tree mode with {} patterns)",
            total_patterns
        );
    }

    // Weighted chooser
    let weights: Vec<u32> = cfg.workload.iter().map(|w| w.weight).collect();
    let chooser = WeightedIndex::new(weights).context("invalid weights")?;

    // v0.8.71: Per-op concurrency limiting — only when an operation has an
    // explicit concurrency override LOWER than the global concurrency.
    // The common case (no override) uses None to skip semaphore overhead entirely.
    // Previously every operation acquired a semaphore permit even when permits
    // could never be exhausted — pure overhead on the hot path.
    let mut op_semaphores: Vec<Option<Arc<Semaphore>>> = Vec::new();
    for wo in &cfg.workload {
        if let Some(conc) = wo.concurrency {
            if conc < cfg.concurrency {
                info!(
                    "Operation has custom concurrency limit: {} (global: {})",
                    conc, cfg.concurrency
                );
                op_semaphores.push(Some(Arc::new(Semaphore::new(conc))));
            } else {
                info!(
                    "Operation concurrency {} >= global {} — no semaphore needed",
                    conc, cfg.concurrency
                );
                op_semaphores.push(None);
            }
        } else {
            op_semaphores.push(None);
        }
    }

    // Create rate controller (v0.7.1)
    use crate::rate_controller::OptionalRateController;
    let rate_controller = Arc::new(OptionalRateController::new(
        cfg.io_rate.clone(),
        cfg.concurrency,
    ));

    if rate_controller.is_enabled() {
        if let Some(ref rate_cfg) = cfg.io_rate {
            info!(
                "Rate control enabled: target {:?} IOPS, distribution {:?}",
                rate_cfg.iops, rate_cfg.distribution
            );
        }
    }

    // Spawn workers
    info!("Spawning {} worker tasks", cfg.concurrency);
    println!(
        "Starting execution ({}s duration, {} concurrent workers)...",
        cfg.duration.as_secs(),
        cfg.concurrency
    );

    // Create shared atomic counters for live progress stats
    let live_ops = Arc::new(AtomicU64::new(0));
    let live_bytes = Arc::new(AtomicU64::new(0));

    // Create progress bar for time-based execution
    let pb = ProgressBar::new(cfg.duration.as_secs());
    pb.set_style(ProgressStyle::with_template(
        "{spinner:.green} [{elapsed_precise}] [{wide_bar:.cyan/blue}] {pos}/{len}s ({eta_precise}) {msg}"
    )?);
    pb.set_message(format!("running with {} workers", cfg.concurrency));

    // Spawn progress monitoring task with live stats
    let pb_clone = pb.clone();
    let duration = cfg.duration;
    let concurrency = cfg.concurrency; // Copy value for closure
    let ops_clone = live_ops.clone();
    let bytes_clone = live_bytes.clone();

    // v0.7.13: Add cancellation channel for progress task
    let (tx_cancel_progress, mut rx_cancel_progress) = tokio::sync::oneshot::channel::<()>();

    let progress_handle = crate::job_gate::spawn(async move {
        let progress_start = Instant::now();
        let update_interval = Duration::from_millis(100); // Update every 100ms
        let mut last_ops = 0u64;
        let mut last_bytes = 0u64;
        let mut last_update = progress_start;

        loop {
            let elapsed = progress_start.elapsed();
            if elapsed >= duration {
                pb_clone.set_position(duration.as_secs());
                break;
            }

            pb_clone.set_position(elapsed.as_secs());

            // Calculate live stats
            let now = Instant::now();
            let current_ops = ops_clone.load(Ordering::Relaxed);
            let current_bytes = bytes_clone.load(Ordering::Relaxed);
            let time_delta = now.duration_since(last_update).as_secs_f64();

            if time_delta >= 0.5 {
                // Update stats display every 0.5s
                let ops_delta = current_ops.saturating_sub(last_ops);
                let bytes_delta = current_bytes.saturating_sub(last_bytes);

                let ops_per_sec = ops_delta as f64 / time_delta;
                let mib_per_sec = (bytes_delta as f64 / 1_048_576.0) / time_delta;

                // Calculate average latency (very rough estimate)
                let avg_latency_ms = if ops_per_sec > 0.0 {
                    (time_delta * 1000.0 * concurrency as f64) / ops_delta as f64
                } else {
                    0.0
                };

                pb_clone.set_message(format!(
                    "{} workers | {:.0} ops/s | {:.1} MiB/s | avg {:.2}ms",
                    concurrency, ops_per_sec, mib_per_sec, avg_latency_ms
                ));

                last_ops = current_ops;
                last_bytes = current_bytes;
                last_update = now;
            }

            // v0.7.13: Check for cancellation signal (workload error or completion)
            tokio::select! {
                _ = tokio::time::sleep(update_interval) => {}
                _ = &mut rx_cancel_progress => {
                    info!("Progress task cancelled - workload ending early");
                    break;
                }
            }
        }
    });

    // Create PathSelector for directory-based operations (v0.7.0)
    // MKDIR/RMDIR operations REQUIRE a TreeManifest - they only make sense with directory structure
    // If user wants to test mkdir/rmdir, they MUST configure directory_structure in prepare phase
    let path_selector: Option<Arc<PathSelector>> = if let Some(ref manifest) = tree_manifest {
        // Extract agent_id, num_agents, and path_selection strategy from distributed config
        // Default to single-agent mode with Random strategy if not configured
        let (agent_id, num_agents, strategy, partition_overlap) =
            if let Some(ref dist) = cfg.distributed {
                let num_agents = dist.agents.len();
                // TODO: Need mechanism to identify which agent this is (env var? command line flag?)
                // For now, default to agent 0 (coordinator) for single-process testing
                let agent_id = 0;
                let strategy = dist.path_selection.clone();
                let overlap = dist.partition_overlap;
                (agent_id, num_agents, strategy, overlap)
            } else {
                // Single-agent mode: use Random strategy (all directories available)
                (0, 1, PathSelectionStrategy::Random, 0.3)
            };

        info!(
            "Creating PathSelector: strategy={:?}, agent_id={}, num_agents={}, {} total dirs",
            strategy,
            agent_id,
            num_agents,
            manifest.all_directories.len()
        );

        Some(Arc::new(PathSelector::new(
            manifest.clone(),
            agent_id,
            num_agents,
            strategy,
            partition_overlap,
        )))
    } else {
        None
    };

    // PRE-CREATE all ObjectStores BEFORE workers start (ZERO mutex in hot path!)
    // Extract all unique base URIs from pre-resolved lists and tree manifest
    // Create stores ONCE and store in read-only HashMap (workers access without locking)
    info!("Pre-creating ObjectStore instances to eliminate hot-path locking");
    let mut unique_base_uris = std::collections::HashSet::new();

    // Collect base URIs from pre-resolved GET/DELETE/STAT patterns
    for source in &pre.get_lists {
        for uri in source.full_uris.read().unwrap().iter() {
            unique_base_uris.insert(extract_base_uri(uri));
        }
    }
    for source in &pre.delete_lists {
        for uri in source.full_uris.read().unwrap().iter() {
            unique_base_uris.insert(extract_base_uri(uri));
        }
    }
    for source in &pre.stat_lists {
        for uri in source.full_uris.read().unwrap().iter() {
            unique_base_uris.insert(extract_base_uri(uri));
        }
    }

    // Add base URIs from tree manifest (if used)
    if let Some(ref _manifest) = tree_manifest {
        if let Some(ref target_uri) = cfg.target {
            unique_base_uris.insert(extract_base_uri(target_uri));
        }
        // Multi-endpoint tree mode
        if let Some(ref multi_ep) = cfg.multi_endpoint {
            for endpoint in &multi_ep.endpoints {
                unique_base_uris.insert(extract_base_uri(endpoint));
            }
        }
    }

    // Pre-creation: skip PUT ops that will be served by the MultiEndpointStore;
    // we still need individual stores for explicit-path PUT ops (no multi_endpoint block).
    for wo in &cfg.workload {
        if let OpSpec::Put { .. } = &wo.spec {
            if cfg.multi_endpoint.is_some() {
                continue; // MultiEndpointStore handles routing; no per-URI store needed
            }
            let (uri, _spec) = cfg.get_put_size_spec(&wo.spec);
            unique_base_uris.insert(extract_base_uri(&uri));
        }
    }

    info!(
        "Creating {} unique ObjectStore instances",
        unique_base_uris.len()
    );
    let mut store_map = HashMap::new();
    for base_uri in unique_base_uris {
        let store = create_store_with_logger_and_config(
            &base_uri,
            cfg.range_engine.as_ref(),
            cfg.page_cache_mode,
        )?;
        store_map.insert(base_uri.clone(), Arc::new(store));
        debug!("Pre-created store for: {}", base_uri);
    }

    // Pre-create ONE MultiEndpointStore for ALL operation types (put, get, list, stat, delete)
    // when a multi_endpoint: block is present. It handles endpoint selection and URI rewriting
    // internally, so the hot path needs no per-endpoint logic.
    let mut multi_ep_put_store: Option<Arc<s3dlio::MultiEndpointStore>> = None;
    if let Some(ref me_cfg) = cfg.multi_endpoint {
        info!(
            "Pre-creating MultiEndpointStore ({} endpoints, strategy: {})",
            me_cfg.endpoints.len(),
            me_cfg.strategy
        );
        let multi_store =
            create_multi_endpoint_store(me_cfg, cfg.range_engine.as_ref(), cfg.page_cache_mode)?;
        let multi_store_for_stats = multi_store.clone();
        store_map.insert(
            MULTI_EP_STORE_KEY.to_string(),
            Arc::new(crate::job_gate::gated_remote(Box::new(
                ArcMultiEndpointWrapper(multi_store),
            ))),
        );
        multi_ep_put_store = Some(multi_store_for_stats);
    }

    let store_cache: PreCreatedStores = Arc::new(store_map);
    info!(
        "Store pool ready: {} instances, NO MUTEX, direct HashMap access",
        store_cache.len()
    );

    // v0.8.22: Create parallel cache for MultiEndpointStore instances (for stats collection)
    let multi_ep_cache: MultiEndpointCache = Arc::new(std::sync::Mutex::new(HashMap::new()));

    // Register the multi-endpoint PUT store in the stats cache so per-endpoint
    // stats are collected and reported alongside other endpoint stats.
    if let Some(store) = multi_ep_put_store {
        multi_ep_cache
            .lock()
            .unwrap()
            .insert(MULTI_EP_STORE_KEY.to_string(), store);
    }

    // v0.7.13: Create error tracker for resilient error handling
    let error_tracker = ErrorTracker::new(cfg.error_handling.clone());

    // v0.8.19: Early error detection for skip_verification issues
    // Monitor error rate in first 5-10 seconds and warn if very high (indicates config problem)
    if let Some(ref prepare) = cfg.prepare {
        if prepare.skip_verification {
            let has_get_ops = cfg
                .workload
                .iter()
                .any(|op| matches!(op.spec, OpSpec::Get { .. }));

            if has_get_ops {
                let error_tracker_clone = error_tracker.clone();
                let ops_clone_for_early = live_ops.clone();

                crate::job_gate::spawn(async move {
                    // Wait 5 seconds for workload warmup
                    tokio::time::sleep(Duration::from_secs(5)).await;

                    let (errors, _rate) = error_tracker_clone.get_stats();
                    let ops = ops_clone_for_early.load(Ordering::Relaxed);

                    // Check if error rate > 90% (very high, likely config issue)
                    if ops > 10 && errors > 0 {
                        let error_rate_pct = (errors as f64 / ops as f64) * 100.0;

                        if error_rate_pct > 90.0 {
                            eprintln!("\n{}", "=".repeat(80));
                            eprintln!("⚠️  WARNING: Very high error rate detected!");
                            eprintln!("{}", "=".repeat(80));
                            eprintln!("After 5 seconds: {} errors out of {} operations ({:.1}% error rate)",
                                errors, ops, error_rate_pct);
                            eprintln!();
                            eprintln!("This usually means:");
                            eprintln!("  • skip_verification=true is set, but objects don't exist");
                            eprintln!("  • GET operations are trying to read non-existent objects");
                            eprintln!();
                            eprintln!("Recommended action:");
                            eprintln!("  1. Stop this workload (Ctrl-C)");
                            eprintln!("  2. Set skip_verification=false in your config");
                            eprintln!("  3. Re-run to create objects during prepare phase");
                            eprintln!("{}", "=".repeat(80));
                            eprintln!();
                        }
                    }
                });
            }
        }
    }

    // v0.8.71: Wrap Config in Arc to eliminate expensive deep clones in the
    // worker hot path.  Every operation previously did cfg.clone() to satisfy
    // the retry closure's ownership requirement — now it's a cheap Arc bump.
    let cfg = Arc::new(cfg.clone());

    let own_threads = workers_want_threads(&cfg) && room_for(cfg.concurrency, 0);
    // The workers make the transfers of the measured run: what is counted from here to their end.
    let direct_at_start = DirectTransfers::now();
    let mut handles = Vec::with_capacity(cfg.concurrency);
    for _ in 0..cfg.concurrency {
        let op_sems = op_semaphores.clone();
        let workload = cfg.workload.clone();
        let chooser = chooser.clone();
        let pre = pre.clone();
        let cfg = Arc::clone(&cfg);
        let separate_pools = needs_separate_pools; // Clone flag for workers
        let path_selector = path_selector.clone(); // Clone PathSelector for this worker
        let rate_controller = rate_controller.clone(); // Clone rate controller for this worker
        let ops_counter = live_ops.clone(); // Clone atomic counter for live stats
        let bytes_counter = live_bytes.clone(); // Clone atomic counter for live stats
        let store_cache = store_cache.clone(); // Clone store cache for this worker
        let multi_ep_cache = multi_ep_cache.clone(); // Clone multi-endpoint cache for this worker
        let error_tracker = error_tracker.clone(); // Clone error tracker for this worker

        let worker = async move {
            //let mut ws = WorkerStats::new();
            let mut ws: WorkerStats = Default::default();

            // v0.8.71 P3: Per-worker local counters to reduce cache-line bouncing
            // on the shared AtomicU64 progress counters.  Flushed every 64 ops.
            let mut local_ops: u64 = 0;
            let mut local_bytes: u64 = 0;
            const FLUSH_INTERVAL: u64 = 64;

            loop {
                if Instant::now() >= deadline {
                    break;
                }

                // Sample op index FIRST (before acquiring permit)
                let idx = {
                    let mut r = rng();
                    chooser.sample(&mut r)
                };

                // Apply rate control throttling (v0.7.1)
                // This should happen BEFORE acquiring the operation-specific permit
                // to ensure we're controlling the rate of operation STARTS, not queued operations
                rate_controller.wait().await;

                // Acquire permit only if this operation has a per-op concurrency limit.
                // v0.8.71: Common case (None) skips semaphore entirely — zero overhead.
                let _p = if let Some(ref sem) = op_sems[idx] {
                    Some(sem.acquire().await.unwrap())
                } else {
                    None
                };

                let op = &workload[idx].spec;

                match op {
                    OpSpec::Get { .. } => {
                        // Multi-endpoint routing is automatic when a multi_endpoint block is present.
                        let use_multi_ep = cfg.multi_endpoint.is_some();

                        // v0.7.13: Wrap GET operation with error handling
                        // URI resolution needs to happen outside the retry closure
                        let full_uri = if let Some(ref selector) = path_selector {
                            let file_path = selector.select_file();
                            // v0.8.53: Multi-endpoint support for tree mode with round-robin mapping
                            // Extract file index and calculate correct endpoint (same logic as prepare phase)
                            let base_uri = if use_multi_ep {
                                if let Some(ref me_cfg) = cfg.multi_endpoint {
                                    // Extract file index from path (e.g., "file_00000009.dat" → 9)
                                    let file_idx =
                                        extract_file_index_from_path(&file_path).unwrap_or(0); // Fallback to endpoint 0
                                    let endpoint_idx = file_idx % me_cfg.endpoints.len();
                                    &me_cfg.endpoints[endpoint_idx]
                                } else {
                                    cfg.target.as_ref().ok_or_else(|| {
                                        anyhow!("target or multi_endpoint required in tree mode")
                                    })?
                                }
                            } else {
                                cfg.target
                                    .as_ref()
                                    .ok_or_else(|| anyhow!("target required in tree mode"))?
                            };
                            if base_uri.ends_with('/') {
                                format!("{}{}", base_uri, file_path)
                            } else {
                                format!("{}/{}", base_uri, file_path)
                            }
                        } else {
                            let original_uri = cfg.get_uri(op);
                            let uri =
                                rewrite_pattern_for_pool(&original_uri, false, separate_pools);
                            let src = pre.get_for_uri(&uri).unwrap();
                            let mut r = rng();
                            let uris_guard = src.full_uris.read().unwrap();
                            let uri_idx = r.random_range(0..uris_guard.len());
                            uris_guard[uri_idx].clone()
                        };

                        let store_cache_get = store_cache.clone();
                        let multi_ep_cache_get = multi_ep_cache.clone();
                        let cfg_for_get = cfg.clone();
                        let uri_for_closure = full_uri.clone();

                        let result = execute_with_error_handling("GET", &error_tracker, || async {
                            let t0 = Instant::now();
                            let bytes = get_object_cached(
                                &uri_for_closure,
                                &store_cache_get,
                                &multi_ep_cache_get,
                                &cfg_for_get,
                                None, // agent_config: None for standalone mode
                                use_multi_ep,
                            )
                            .await?;
                            let duration = t0.elapsed();
                            Ok((bytes, duration))
                        })
                        .await;

                        match result {
                            Ok(Some((bytes, duration))) => {
                                let bucket = crate::metrics::bucket_index(bytes.len());
                                ws.hist_get.record(bucket, duration);
                                ws.get_ops += 1;
                                ws.get_bytes += bytes.len() as u64;
                                ws.get_bins.add(bytes.len() as u64);

                                if let Some(ref tracker) = cfg.live_stats_tracker {
                                    tracker.record_get(bytes.len(), duration);
                                }

                                local_ops += 1;
                                local_bytes += bytes.len() as u64;
                                if local_ops.is_multiple_of(FLUSH_INTERVAL) {
                                    ops_counter.fetch_add(local_ops, Ordering::Relaxed);
                                    bytes_counter.fetch_add(local_bytes, Ordering::Relaxed);
                                    local_ops = 0;
                                    local_bytes = 0;
                                }
                            }
                            Ok(None) => {
                                // Operation skipped due to error - continue to next operation
                            }
                            Err(e) => {
                                // Error threshold exceeded - abort workload
                                return Err(e);
                            }
                        }
                    }
                    OpSpec::Put {
                        dedup_factor,
                        compress_factor,
                        ..
                    } => {
                        // Multi-endpoint routing is automatic when a multi_endpoint block is present.
                        let use_multi_ep = cfg.multi_endpoint.is_some();

                        // Capture start-of-handler time to measure internal (setup) latency:
                        // everything from here through data-gen / URI construction / Arc clones,
                        // up until store.put() is actually called.
                        let t_pre = Instant::now();

                        // v0.7.13: Wrap PUT operation with error handling
                        let (full_uri, sz) = if let Some(ref selector) = path_selector {
                            let file_path = selector.select_file();
                            let (_base_uri, size_spec) = cfg.get_put_size_spec(op);
                            let sz = if let Some(fixed) = size_spec.as_fixed() {
                                fixed
                            } else {
                                use crate::size_generator::SizeGenerator;
                                SizeGenerator::new(&size_spec)?.generate()
                            };
                            // v0.8.53: Multi-endpoint support for tree mode with round-robin mapping
                            let base_uri = if use_multi_ep {
                                if let Some(ref me_cfg) = cfg.multi_endpoint {
                                    let file_idx =
                                        extract_file_index_from_path(&file_path).unwrap_or(0);
                                    let endpoint_idx = file_idx % me_cfg.endpoints.len();
                                    &me_cfg.endpoints[endpoint_idx]
                                } else {
                                    cfg.target.as_ref().ok_or_else(|| {
                                        anyhow!("target or multi_endpoint required in tree mode")
                                    })?
                                }
                            } else {
                                cfg.target
                                    .as_ref()
                                    .ok_or_else(|| anyhow!("target required in tree mode"))?
                            };
                            let full_uri = if base_uri.ends_with('/') {
                                format!("{}{}", base_uri, file_path)
                            } else {
                                format!("{}/{}", base_uri, file_path)
                            };
                            (full_uri, sz)
                        } else {
                            let (base_uri, size_spec) = cfg.get_put_size_spec(op);
                            let sz = if let Some(fixed) = size_spec.as_fixed() {
                                fixed
                            } else {
                                use crate::size_generator::SizeGenerator;
                                SizeGenerator::new(&size_spec)?.generate()
                            };
                            let key = {
                                let mut r = rng();
                                let rand_val = r.random::<u64>();
                                let shards = cfg
                                    .prepare
                                    .as_ref()
                                    .map(|p| p.key_prefix_shards)
                                    .unwrap_or(0);
                                if shards > 0 {
                                    format!("{:02x}/obj_{}", rand_val % shards as u64, rand_val)
                                } else {
                                    format!("obj_{}", rand_val)
                                }
                            };
                            let full_uri = if base_uri.ends_with('/') {
                                format!("{}{}", base_uri, key)
                            } else {
                                format!("{}/{}", base_uri, key)
                            };
                            (full_uri, sz)
                        };

                        // This thread makes the data it writes, in a reused buffer (see data_gen_pool)
                        let buf = crate::data_gen_pool::generate_data_optimized(
                            sz as usize,
                            *dedup_factor,
                            *compress_factor,
                        );

                        let store_cache_put = store_cache.clone();
                        let multi_ep_cache_put = multi_ep_cache.clone();
                        let cfg_for_put = cfg.clone();
                        let uri_for_closure = full_uri.clone();

                        let result = execute_with_error_handling("PUT", &error_tracker, || async {
                            // Internal (setup) latency: everything from the start of the Put
                            // handler (t_pre, set before data-gen) to this point where we are
                            // about to issue the I/O.  Includes data-gen, URI construction,
                            // Arc clones, and the Tokio task-scheduling delay.
                            // Note: t_pre is Copy (Instant), captured cheaply into this Fn closure.
                            let setup_dur = t_pre.elapsed();

                            let t_call = Instant::now();
                            // External (I/O) latency: returned directly from put_object_cached.
                            let io_dur = put_object_cached(
                                &uri_for_closure,
                                buf.clone(), // Clone is cheap: Bytes is Arc-like
                                &store_cache_put,
                                &multi_ep_cache_put,
                                &cfg_for_put,
                                None, // agent_config: None for standalone mode
                                use_multi_ep,
                            )
                            .await?;
                            let total_dur = t_call.elapsed(); // includes get_cached_store + io
                            Ok((setup_dur, io_dur, total_dur))
                        })
                        .await;

                        match result {
                            Ok(Some((setup_dur, io_dur, total_dur))) => {
                                let bucket = crate::metrics::bucket_index(buf.len());
                                ws.hist_put.record(bucket, total_dur);
                                ws.hist_put_setup.record_nanos(bucket, setup_dur); // sub-µs: use ns resolution
                                ws.hist_put_io.record(bucket, io_dur);
                                ws.put_ops += 1;
                                ws.put_bytes += sz;
                                ws.put_bins.add(sz);

                                if let Some(ref tracker) = cfg.live_stats_tracker {
                                    tracker.record_put(sz as usize, total_dur);
                                }

                                // Issue #82: dynamic PUT pool — add newly PUT objects to GET
                                // selection so GET workers see them immediately (warp parity).
                                // Only in flat mode (tree mode paths are already in the manifest).
                                if cfg.dynamic_put_pool && path_selector.is_none() {
                                    for get_src in &pre.get_lists {
                                        let src_base = get_src.uri.trim_end_matches('/');
                                        if full_uri.starts_with(&format!("{}/", src_base))
                                            || full_uri.starts_with(src_base)
                                        {
                                            get_src
                                                .full_uris
                                                .write()
                                                .unwrap()
                                                .push(full_uri.clone());
                                            break;
                                        }
                                    }
                                }

                                local_ops += 1;
                                local_bytes += sz;
                                if local_ops.is_multiple_of(FLUSH_INTERVAL) {
                                    ops_counter.fetch_add(local_ops, Ordering::Relaxed);
                                    bytes_counter.fetch_add(local_bytes, Ordering::Relaxed);
                                    local_ops = 0;
                                    local_bytes = 0;
                                }
                            }
                            Ok(None) => {
                                // Operation skipped due to error
                            }
                            Err(e) => {
                                return Err(e);
                            }
                        }
                    }
                    OpSpec::List { .. } => {
                        // Multi-endpoint routing is automatic when a multi_endpoint block is present.
                        let use_multi_ep = cfg.multi_endpoint.is_some();

                        // v0.7.13: Wrap LIST operation with error handling
                        let uri = cfg.get_meta_uri(op);
                        let store_cache_list = store_cache.clone();
                        let multi_ep_cache_list = multi_ep_cache.clone();
                        let cfg_for_list = cfg.clone();

                        let result =
                            execute_with_error_handling("LIST", &error_tracker, || async {
                                let t0 = Instant::now();
                                let _keys = list_objects_cached(
                                    &uri,
                                    &store_cache_list,
                                    &multi_ep_cache_list,
                                    &cfg_for_list,
                                    None, // agent_config: None for standalone mode
                                    use_multi_ep,
                                )
                                .await?;
                                let duration = t0.elapsed();
                                Ok(duration)
                            })
                            .await;

                        match result {
                            Ok(Some(duration)) => {
                                ws.hist_meta.record(0, duration);
                                ws.meta_ops += 1;
                                ws.meta_bins.add(0);

                                if let Some(ref tracker) = cfg.live_stats_tracker {
                                    tracker.record_meta(duration);
                                }

                                local_ops += 1;
                                if local_ops.is_multiple_of(FLUSH_INTERVAL) {
                                    ops_counter.fetch_add(local_ops, Ordering::Relaxed);
                                    bytes_counter.fetch_add(local_bytes, Ordering::Relaxed);
                                    local_ops = 0;
                                    local_bytes = 0;
                                }
                            }
                            Ok(None) => {
                                // Operation skipped due to error
                            }
                            Err(e) => {
                                return Err(e);
                            }
                        }
                    }
                    OpSpec::Stat { .. } => {
                        // Multi-endpoint routing is automatic when a multi_endpoint block is present.
                        let use_multi_ep = cfg.multi_endpoint.is_some();

                        // v0.7.13: Wrap STAT operation with error handling
                        let full_uri = if let Some(ref selector) = path_selector {
                            let file_path = selector.select_file();
                            // v0.8.53: Multi-endpoint support for tree mode with round-robin mapping
                            let base_uri = if use_multi_ep {
                                if let Some(ref me_cfg) = cfg.multi_endpoint {
                                    let file_idx =
                                        extract_file_index_from_path(&file_path).unwrap_or(0);
                                    let endpoint_idx = file_idx % me_cfg.endpoints.len();
                                    &me_cfg.endpoints[endpoint_idx]
                                } else {
                                    cfg.target.as_ref().ok_or_else(|| {
                                        anyhow!("target or multi_endpoint required in tree mode")
                                    })?
                                }
                            } else {
                                cfg.target
                                    .as_ref()
                                    .ok_or_else(|| anyhow!("target required in tree mode"))?
                            };
                            if base_uri.ends_with('/') {
                                format!("{}{}", base_uri, file_path)
                            } else {
                                format!("{}/{}", base_uri, file_path)
                            }
                        } else {
                            let original_pattern = cfg.get_meta_uri(op);
                            let pattern =
                                rewrite_pattern_for_pool(&original_pattern, false, separate_pools);
                            let src = pre.stat_for_uri(&pattern).ok_or_else(|| {
                                anyhow!("No pre-resolved URIs for STAT pattern: {}", pattern)
                            })?;
                            let mut r = rng();
                            let uris_guard = src.full_uris.read().unwrap();
                            let uri_idx = r.random_range(0..uris_guard.len());
                            uris_guard[uri_idx].clone()
                        };

                        let store_cache_stat = store_cache.clone();
                        let multi_ep_cache_stat = multi_ep_cache.clone();
                        let cfg_for_stat = cfg.clone();
                        let uri_for_closure = full_uri.clone();

                        let result =
                            execute_with_error_handling("STAT", &error_tracker, || async {
                                let t0 = Instant::now();
                                let _size = stat_object_cached(
                                    &uri_for_closure,
                                    &store_cache_stat,
                                    &multi_ep_cache_stat,
                                    &cfg_for_stat,
                                    None, // agent_config: None for standalone mode
                                    use_multi_ep,
                                )
                                .await?;
                                let duration = t0.elapsed();
                                Ok(duration)
                            })
                            .await;

                        match result {
                            Ok(Some(duration)) => {
                                ws.hist_meta.record(0, duration);
                                ws.meta_ops += 1;
                                ws.meta_bins.add(0);

                                if let Some(ref tracker) = cfg.live_stats_tracker {
                                    tracker.record_meta(duration);
                                }

                                local_ops += 1;
                                if local_ops.is_multiple_of(FLUSH_INTERVAL) {
                                    ops_counter.fetch_add(local_ops, Ordering::Relaxed);
                                    bytes_counter.fetch_add(local_bytes, Ordering::Relaxed);
                                    local_ops = 0;
                                    local_bytes = 0;
                                }
                            }
                            Ok(None) => {
                                // Operation skipped due to error
                            }
                            Err(e) => {
                                return Err(e);
                            }
                        }
                    }
                    OpSpec::Delete { .. } => {
                        // Multi-endpoint routing is automatic when a multi_endpoint block is present.
                        let use_multi_ep = cfg.multi_endpoint.is_some();

                        // v0.7.13: Wrap DELETE operation with error handling
                        let full_uri = if let Some(ref selector) = path_selector {
                            let file_path = selector.select_file();
                            // v0.8.53: Multi-endpoint support for tree mode with round-robin mapping
                            let base_uri = if use_multi_ep {
                                if let Some(ref me_cfg) = cfg.multi_endpoint {
                                    let file_idx =
                                        extract_file_index_from_path(&file_path).unwrap_or(0);
                                    let endpoint_idx = file_idx % me_cfg.endpoints.len();
                                    &me_cfg.endpoints[endpoint_idx]
                                } else {
                                    cfg.target.as_ref().ok_or_else(|| {
                                        anyhow!("target or multi_endpoint required in tree mode")
                                    })?
                                }
                            } else {
                                cfg.target
                                    .as_ref()
                                    .ok_or_else(|| anyhow!("target required in tree mode"))?
                            };
                            if base_uri.ends_with('/') {
                                format!("{}{}", base_uri, file_path)
                            } else {
                                format!("{}/{}", base_uri, file_path)
                            }
                        } else {
                            let original_pattern = cfg.get_meta_uri(op);
                            let pattern =
                                rewrite_pattern_for_pool(&original_pattern, true, separate_pools);
                            let src = pre.delete_for_uri(&pattern).ok_or_else(|| {
                                anyhow!("No pre-resolved URIs for DELETE pattern: {}", pattern)
                            })?;
                            let mut r = rng();
                            let uris_guard = src.full_uris.read().unwrap();
                            let uri_idx = r.random_range(0..uris_guard.len());
                            uris_guard[uri_idx].clone()
                        };

                        let store_cache_delete = store_cache.clone();
                        let multi_ep_cache_delete = multi_ep_cache.clone();
                        let cfg_for_delete = cfg.clone();
                        let uri_for_closure = full_uri.clone();

                        let result =
                            execute_with_error_handling("DELETE", &error_tracker, || async {
                                let t0 = Instant::now();
                                delete_object_cached(
                                    &uri_for_closure,
                                    &store_cache_delete,
                                    &multi_ep_cache_delete,
                                    &cfg_for_delete,
                                    None, // agent_config: None for standalone mode
                                    use_multi_ep,
                                )
                                .await?;
                                let duration = t0.elapsed();
                                Ok(duration)
                            })
                            .await;

                        match result {
                            Ok(Some(duration)) => {
                                ws.hist_meta.record(0, duration);
                                ws.meta_ops += 1;
                                ws.meta_bins.add(0);

                                if let Some(ref tracker) = cfg.live_stats_tracker {
                                    tracker.record_meta(duration);
                                }

                                local_ops += 1;
                                if local_ops.is_multiple_of(FLUSH_INTERVAL) {
                                    ops_counter.fetch_add(local_ops, Ordering::Relaxed);
                                    bytes_counter.fetch_add(local_bytes, Ordering::Relaxed);
                                    local_ops = 0;
                                    local_bytes = 0;
                                }
                            }
                            Ok(None) => {
                                // Operation skipped due to error
                            }
                            Err(e) => {
                                return Err(e);
                            }
                        }
                    }
                    OpSpec::Mkdir { .. } => {
                        // v0.7.13: Wrap MKDIR operation with error handling
                        let dir_name = if let Some(ref selector) = path_selector {
                            selector.select_directory()
                        } else {
                            return Err(anyhow!(
                                "MKDIR operation requires directory_structure in prepare config. \
                                 MKDIR/RMDIR are only for testing structured directory trees. \
                                 Configure prepare.directory_structure with width/depth/files_per_dir."
                            ));
                        };

                        let base_uri = cfg
                            .target
                            .as_ref()
                            .ok_or_else(|| anyhow!("target required in tree mode"))?;
                        let full_uri = if base_uri.ends_with('/') {
                            format!("{}{}", base_uri, dir_name)
                        } else {
                            format!("{}/{}", base_uri, dir_name)
                        };

                        let range_engine = cfg.range_engine.clone();
                        let page_cache = cfg.page_cache_mode;
                        let uri_for_closure = full_uri.clone();

                        let result =
                            execute_with_error_handling("MKDIR", &error_tracker, || async {
                                let t0 = Instant::now();
                                mkdir_with_config(
                                    &uri_for_closure,
                                    range_engine.as_ref(),
                                    page_cache,
                                )
                                .await?;
                                let duration = t0.elapsed();
                                Ok(duration)
                            })
                            .await;

                        match result {
                            Ok(Some(duration)) => {
                                ws.hist_meta.record(0, duration);
                                ws.meta_ops += 1;
                                ws.meta_bins.add(0);

                                if let Some(ref tracker) = cfg.live_stats_tracker {
                                    tracker.record_meta(duration);
                                }

                                local_ops += 1;
                                if local_ops.is_multiple_of(FLUSH_INTERVAL) {
                                    ops_counter.fetch_add(local_ops, Ordering::Relaxed);
                                    bytes_counter.fetch_add(local_bytes, Ordering::Relaxed);
                                    local_ops = 0;
                                    local_bytes = 0;
                                }
                            }
                            Ok(None) => {
                                // Operation skipped due to error
                            }
                            Err(e) => {
                                return Err(e);
                            }
                        }
                    }
                    OpSpec::Rmdir { recursive, .. } => {
                        // v0.7.13: Wrap RMDIR operation with error handling
                        let dir_name = if let Some(ref selector) = path_selector {
                            selector.select_directory()
                        } else {
                            return Err(anyhow!(
                                "RMDIR operation requires directory_structure in prepare config. \
                                 MKDIR/RMDIR are only for testing structured directory trees. \
                                 Configure prepare.directory_structure with width/depth/files_per_dir."
                            ));
                        };

                        let base_uri = cfg
                            .target
                            .as_ref()
                            .ok_or_else(|| anyhow!("target required in tree mode"))?;
                        let full_uri = if base_uri.ends_with('/') {
                            format!("{}{}", base_uri, dir_name)
                        } else {
                            format!("{}/{}", base_uri, dir_name)
                        };

                        let range_engine = cfg.range_engine.clone();
                        let page_cache = cfg.page_cache_mode;
                        let uri_for_closure = full_uri.clone();
                        let is_recursive = *recursive;

                        let result =
                            execute_with_error_handling("RMDIR", &error_tracker, || async {
                                let t0 = Instant::now();
                                rmdir_with_config(
                                    &uri_for_closure,
                                    is_recursive,
                                    range_engine.as_ref(),
                                    page_cache,
                                )
                                .await?;
                                let duration = t0.elapsed();
                                Ok(duration)
                            })
                            .await;

                        match result {
                            Ok(Some(duration)) => {
                                ws.hist_meta.record(0, duration);
                                ws.meta_ops += 1;
                                ws.meta_bins.add(0);

                                if let Some(ref tracker) = cfg.live_stats_tracker {
                                    tracker.record_meta(duration);
                                }

                                local_ops += 1;
                                if local_ops.is_multiple_of(FLUSH_INTERVAL) {
                                    ops_counter.fetch_add(local_ops, Ordering::Relaxed);
                                    bytes_counter.fetch_add(local_bytes, Ordering::Relaxed);
                                    local_ops = 0;
                                    local_bytes = 0;
                                }
                            }
                            Ok(None) => {
                                // Operation skipped due to error
                            }
                            Err(e) => {
                                return Err(e);
                            }
                        }
                    }
                }
            }

            // Flush remaining local counters before worker exits
            if local_ops > 0 {
                ops_counter.fetch_add(local_ops, Ordering::Relaxed);
                bytes_counter.fetch_add(local_bytes, Ordering::Relaxed);
            }

            Ok::<WorkerStats, anyhow::Error>(ws)
        };
        handles.push(if own_threads {
            crate::job_gate::spawn_on_own_thread(worker)
        } else {
            crate::job_gate::spawn(worker)
        });
    }

    // v0.7.13: Merge results from all workers with error handling
    // If any worker hit error threshold, cancel progress bar and return error
    let mut merged_get = crate::metrics::OpHists::new();
    let mut merged_put = crate::metrics::OpHists::new();
    let mut merged_put_setup = crate::metrics::OpHists::new();
    let mut merged_put_io = crate::metrics::OpHists::new();
    let mut merged_meta = crate::metrics::OpHists::new();
    let mut get_bytes = 0u64;
    let mut get_ops = 0u64;
    let mut put_bytes = 0u64;
    let mut put_ops = 0u64;
    let mut meta_bytes = 0u64;
    let mut meta_ops = 0u64;
    let mut get_bins = SizeBins::default();
    let mut put_bins = SizeBins::default();
    let mut meta_bins = SizeBins::default();

    let mut workload_error: Option<anyhow::Error> = None;

    // v0.8.71: Bounded drain — don't wait forever for workers that are stuck
    // inside a store.get/put that didn't respect the per-op timeout.
    // After DEFAULT_WORKER_DRAIN_TIMEOUT_SECS past the workload deadline, abort remaining.
    // Workers still in-flight will be detached; their per-op timeouts (120s) will
    // eventually unblock them so Tokio won't leak them indefinitely.
    //
    // IMPORTANT: drain_deadline is anchored to the workers' deadline (start + duration),
    // NOT to Instant::now() at join time.  The drain is a grace window AFTER the workload
    // duration expires, not a wall-clock limit from spawn.  Using Instant::now() here
    // caused the drain to fire while workers were still doing legitimate work (bug fix).
    let drain_budget = crate::job_gate::op_limit()
        + Duration::from_secs(crate::constants::WORKER_DRAIN_MARGIN_SECS);
    let drain_deadline = tokio::time::Instant::from_std(deadline) + drain_budget;
    info!(
        "⏱  Worker drain: deadline anchored to workload end + {}s drain window \
           (workers had {:.1}s to run, drain fires at most {}s after that)",
        drain_budget.as_secs(),
        cfg.duration.as_secs_f64(),
        drain_budget.as_secs()
    );
    let mut drained = 0usize;
    let total_handles = handles.len();
    info!(
        "⏱  Entering worker join phase: {} workers spawned, drain deadline = workload_end + {}s",
        total_handles,
        drain_budget.as_secs()
    );

    for mut h in handles {
        // Use &mut h so we retain ownership on timeout and can call h.abort().
        // timeout_at returns:  Result<Result<anyhow::Result<WorkerStats>, JoinError>, Elapsed>
        match tokio::time::timeout_at(drain_deadline, &mut h).await {
            Ok(join_result) => {
                drained += 1;
                match join_result {
                    Ok(Ok(ws)) => {
                        // Worker completed successfully — merge stats
                        merged_get.merge(&ws.hist_get);
                        merged_put.merge(&ws.hist_put);
                        merged_put_setup.merge(&ws.hist_put_setup);
                        merged_put_io.merge(&ws.hist_put_io);
                        merged_meta.merge(&ws.hist_meta);
                        get_bytes += ws.get_bytes;
                        get_ops += ws.get_ops;
                        put_bytes += ws.put_bytes;
                        put_ops += ws.put_ops;
                        meta_bytes += ws.meta_bytes;
                        meta_ops += ws.meta_ops;
                        get_bins.merge_from(&ws.get_bins);
                        put_bins.merge_from(&ws.put_bins);
                        meta_bins.merge_from(&ws.meta_bins);
                    }
                    Ok(Err(e)) => {
                        // Worker returned Err (error threshold exceeded)
                        error!("Worker task failed: {:#}", e);
                        workload_error = Some(e);
                        break;
                    }
                    Err(e) => {
                        // Worker task panicked
                        error!("Worker task panicked: {:#}", e);
                        workload_error = Some(anyhow!("Worker task panicked: {}", e));
                        break;
                    }
                }
            }
            Err(_elapsed) => {
                // Drain budget exhausted — abort this worker, skip the rest.
                // Remaining handles from the for-loop iterator will be detached
                // (Drop on JoinHandle does NOT cancel the task) but their in-flight
                // store.get/put calls will time out within the operation time limit (op_timeout_secs).
                h.abort();
                let stuck = total_handles - drained;
                let elapsed_since_start = start.elapsed();
                warn!(
                    "⚠️  Worker drain timed out after {}s ({}/{} workers completed); \
                     {} stuck worker(s) aborted. Their partial stats are discarded. \
                     [workload elapsed: {:.1}s of {:.1}s configured duration]",
                    drain_budget.as_secs(),
                    drained,
                    total_handles,
                    stuck,
                    elapsed_since_start.as_secs_f64(),
                    cfg.duration.as_secs_f64(),
                );
                workload_error = Some(anyhow!(
                    "Worker drain timeout: {} of {} worker(s) did not finish within {}s \
                     (total elapsed: {:.1}s)",
                    stuck,
                    total_handles,
                    drain_budget.as_secs(),
                    elapsed_since_start.as_secs_f64(),
                ));
                break;
            }
        }
    }

    // v0.7.13: If error occurred, cancel progress bar before returning
    if let Some(err) = workload_error {
        let _ = tx_cancel_progress.send(());
        let _ = progress_handle.await; // Wait for progress to exit

        let (total_errors, error_rate) = error_tracker.get_stats();
        error!(
            "❌ Workload aborted: {} total errors, {:.2} errors/sec",
            total_errors, error_rate
        );

        return Err(err);
    }

    // Complete progress bar and wait for progress task
    let _ = tx_cancel_progress.send(()); // Signal normal completion
    progress_handle.await?;

    let wall = start.elapsed().as_secs_f64();
    pb.finish_with_message(format!("completed in {:.2}s", wall));

    // Always show completion status
    println!("Execution completed in {:.2}s", wall);

    // Get combined percentiles for OpAgg structures
    let get_combined = merged_get.combined_histogram();
    let put_combined = merged_put.combined_histogram();
    let meta_combined = merged_meta.combined_histogram();

    let get = OpAgg {
        bytes: get_bytes,
        ops: get_ops,
        mean_us: get_combined.mean() as u64,
        p50_us: get_combined.value_at_quantile(0.50),
        p95_us: get_combined.value_at_quantile(0.95),
        p99_us: get_combined.value_at_quantile(0.99),
    };
    let put = OpAgg {
        bytes: put_bytes,
        ops: put_ops,
        mean_us: put_combined.mean() as u64,
        p50_us: put_combined.value_at_quantile(0.50),
        p95_us: put_combined.value_at_quantile(0.95),
        p99_us: put_combined.value_at_quantile(0.99),
    };
    let meta = OpAgg {
        bytes: meta_bytes,
        ops: meta_ops,
        mean_us: meta_combined.mean() as u64,
        p50_us: meta_combined.value_at_quantile(0.50),
        p95_us: meta_combined.value_at_quantile(0.95),
        p99_us: meta_combined.value_at_quantile(0.99),
    };

    // Preserve combined line for compatibility
    let total_bytes = get_bytes + put_bytes + meta_bytes;
    let total_ops = get_ops + put_ops + meta_ops;

    // Build a combined histogram across all operations for overall p50/95/99
    let mut combined = Histogram::<u64>::new_with_bounds(1, 60_000_000, 3).unwrap();
    combined.add(&get_combined).ok();
    combined.add(&put_combined).ok();
    combined.add(&meta_combined).ok();

    info!("Workload execution completed: {:.2}s wall time, {} total ops ({} GET, {} PUT, {} META), {:.2} MB total ({:.2} MB GET, {:.2} MB PUT, {:.2} MB META)",
          wall,
          total_ops, get_ops, put_ops, meta_ops,
          total_bytes as f64 / 1_048_576.0,
          get_bytes as f64 / 1_048_576.0,
          put_bytes as f64 / 1_048_576.0,
          meta_bytes as f64 / 1_048_576.0);

    // Detailed size-bucketed histograms are now shown in the consolidated Results section
    // (removed duplicate output here - was confusing to show latency stats twice)

    // v0.7.13: Get final error statistics
    let (final_total_errors, final_error_rate) = error_tracker.get_stats();
    if final_total_errors > 0 {
        warn!(
            "Workload completed with {} errors ({:.2} errors/sec)",
            final_total_errors, final_error_rate
        );
    }

    // v0.8.22: Collect per-endpoint statistics from MultiEndpointStore(s)
    let endpoint_stats = collect_endpoint_stats(&multi_ep_cache);
    if let Some(ref stats) = endpoint_stats {
        info!(
            "Collected endpoint statistics from {} endpoint(s)",
            stats.len()
        );
    }

    Ok(Summary {
        wall_seconds: wall,
        total_bytes,
        total_ops,
        p50_us: combined.value_at_quantile(0.50),
        p95_us: combined.value_at_quantile(0.95),
        p99_us: combined.value_at_quantile(0.99),
        get,
        put,
        meta,
        get_bins,
        put_bins,
        meta_bins,
        get_hists: merged_get,
        put_hists: merged_put,
        put_hists_setup: merged_put_setup,
        put_hists_io: merged_put_io,
        meta_hists: merged_meta,
        total_errors: final_total_errors,
        error_rate: final_error_rate,
        endpoint_stats,
        direct_transfers: DirectTransfers::now().since(direct_at_start),
        last_error: error_tracker.last_error(),
    })
}

/// Pre-resolved URI lists so workers can sample keys cheaply.
/// Handles GET, DELETE, and STAT operations with glob patterns.
#[derive(Default, Clone)]
struct PreResolved {
    get_lists: Vec<UriSource>,
    delete_lists: Vec<UriSource>,
    stat_lists: Vec<UriSource>,
}
#[derive(Clone)]
struct UriSource {
    /// Shared across all worker clones via Arc. New PUTs may append when
    /// `dynamic_put_pool: true` is set (issue #82).
    full_uris: Arc<RwLock<Vec<String>>>,
    uri: String, // Original pattern for lookup compatibility
}
impl PreResolved {
    fn get_for_uri(&self, uri: &str) -> Option<&UriSource> {
        self.get_lists.iter().find(|g| g.uri == uri)
    }
    fn delete_for_uri(&self, uri: &str) -> Option<&UriSource> {
        self.delete_lists.iter().find(|d| d.uri == uri)
    }
    fn stat_for_uri(&self, uri: &str) -> Option<&UriSource> {
        self.stat_lists.iter().find(|s| s.uri == uri)
    }
}

/// Expand keys for a GET uri: supports exact key, prefix, or glob '*'.
///
/// NOTE: s3dlio's ObjectStore trait does not provide pattern matching in list().
/// We implement glob pattern matching at the sai3-bench level by:
/// 1. Listing all objects in the directory
/// 2. Applying regex-based filtering to match the pattern
///
/// This is consistent with how object stores work - they don't have native glob support.
/// For local file operations, s3dlio has generic_upload_files() with glob crate support,
/// but ObjectStore operations work with URIs, not file paths.
async fn prefetch_uris_multi_backend(base_uri: &str) -> Result<Vec<String>> {
    let store = create_store_with_logger(base_uri)?;

    if base_uri.contains('*') {
        let (list_prefix, recursive) = glob_list_params(base_uri);
        info!(
            "Resolving glob '{}': list_prefix='{}', recursive={}",
            base_uri, list_prefix, recursive
        );
        let uris = store.list(list_prefix, recursive).await?;

        // Handle URI scheme normalization: s3dlio may return different schemes than input
        // For pattern matching, normalize both pattern and results to the same scheme
        let normalized_pattern = normalize_scheme_for_matching(base_uri);
        let re = glob_to_regex(&normalized_pattern)?;

        let matched_uris: Vec<String> = uris
            .into_iter()
            .filter(|uri| {
                let normalized_uri = normalize_scheme_for_matching(uri);
                re.is_match(&normalized_uri)
            })
            .collect();

        Ok(matched_uris)
    } else if base_uri.ends_with('/') {
        // Directory listing
        store.list(base_uri, false).await
    } else {
        // Exact URI
        Ok(vec![base_uri.to_string()])
    }
}

/// Prefetch URIs using a MultiEndpointStore (v0.8.24+).
///
/// When using multi-endpoint configuration with relative paths, objects are distributed
/// across multiple endpoints. This function queries ALL endpoints and merges results.
///
/// # Arguments
/// * `base_uri` - The URI pattern (can contain * for glob matching, or be relative path)
/// * `multi_store` - The MultiEndpointStore to use for listing all endpoints
async fn prefetch_uris_multi_endpoint(
    base_uri: &str,
    multi_store: &dyn ObjectStore,
) -> Result<Vec<String>> {
    // For shared storage (on-premises S3/NAS with multiple endpoints for load balancing),
    // all endpoints see the same files. We just need to list from any one endpoint.
    // The MultiEndpointStore.list() handles URI rewriting for relative paths.
    if base_uri.contains('*') {
        let (list_prefix, recursive) = glob_list_params(base_uri);
        debug!(
            "Multi-endpoint list: prefix='{}' (recursive={}) from base_uri='{}'",
            list_prefix, recursive, base_uri
        );

        // Use regular list() - storage is shared, so any endpoint sees all files
        let uris = multi_store.list(list_prefix, recursive).await?;

        debug!("Multi-endpoint list returned {} URIs", uris.len());
        if !uris.is_empty() {
            debug!(
                "First few URIs: {:?}",
                uris.iter().take(3).collect::<Vec<_>>()
            );
        }

        // For multi-endpoint with relative paths, the returned URIs will be full URIs
        // (e.g., "file:///tmp/ep1/data/prepared-00000000.dat")
        // We need to match the filename portion against the glob pattern
        let glob_pattern = base_uri
            .rfind('/')
            .map(|i| &base_uri[i + 1..])
            .unwrap_or(base_uri);

        // Build regex: escape the glob pattern, then replace escaped \* with .*
        // Prefix with .* to match any path prefix (full URIs have endpoint prefix)
        let escaped = regex::escape(glob_pattern).replace(r"\*", ".*");
        let re = regex::Regex::new(&format!(".*{}", escaped))?;

        debug!("Glob pattern: '{}', regex: '{}'", glob_pattern, re.as_str());

        let matched_uris: Vec<String> = uris.into_iter().filter(|uri| re.is_match(uri)).collect();

        info!(
            "Multi-endpoint pattern resolution: {} matched {} URIs",
            base_uri,
            matched_uris.len()
        );
        Ok(matched_uris)
    } else if base_uri.ends_with('/') {
        // Directory listing
        multi_store.list(base_uri, false).await
    } else {
        // Exact URI - no special handling needed
        Ok(vec![base_uri.to_string()])
    }
}

/// Compute the safe listing prefix and recursion flag for a glob URI pattern.
///
/// Object-storage backends (GCS, S3, Azure) treat prefix bytes literally — a prefix
/// that contains `*` returns 0 results immediately.  This function finds the last `/`
/// *before* the first `*`, giving a clean wildcard-free prefix.  It also determines
/// whether a recursive listing is required (when `*` appears inside a directory
/// component, not just in the final filename segment).
///
/// # Returns
/// `(list_prefix, recursive)` where `list_prefix` is a sub-slice of `uri`.
///
/// # Examples
/// ```ignore
/// // Deep glob — star is inside a directory component
/// let (prefix, rec) = glob_list_params("gs://b/unet3d/scan.d*_w*.dir/**/*");
/// assert_eq!(prefix, "gs://b/unet3d/");
/// assert!(rec);
///
/// // Simple filename glob — star is only in the final filename
/// let (prefix, rec) = glob_list_params("s3://b/data/*.dat");
/// assert_eq!(prefix, "s3://b/data/");
/// assert!(!rec);
/// ```
pub(crate) fn glob_list_params(uri: &str) -> (&str, bool) {
    debug_assert!(
        uri.contains('*'),
        "glob_list_params called on non-glob URI: {}",
        uri
    );
    let star_pos = uri.find('*').unwrap_or(uri.len());
    let safe_end = uri[..star_pos].rfind('/').map(|i| i + 1).unwrap_or(0);
    // recursive=true only when a '/' exists AND the first '*' is at or before it
    // (meaning the wildcard spans a directory component, not just the filename).
    // Using rfind as an Option avoids the star_pos==0 / last_slash==0 collision
    // that occurs when the pattern has no '/' at all (e.g. "*.dat").
    let recursive = uri.rfind('/').map(|last| star_pos <= last).unwrap_or(false);
    (&uri[..safe_end], recursive)
}

/// Convert glob pattern to regex
/// Escapes all special regex chars except *, which becomes .*
fn glob_to_regex(glob: &str) -> Result<regex::Regex> {
    let s = regex::escape(glob).replace(r"\*", ".*");
    let re = format!("^{}$", s);
    Ok(regex::Regex::new(&re)?)
}

/// Normalize URI scheme for glob pattern matching
/// s3dlio may return different schemes than input (e.g., direct:// -> file://)
/// This function normalizes URIs to a consistent scheme for pattern matching
fn normalize_scheme_for_matching(uri: &str) -> String {
    if let Some(scheme_end) = uri.find("://") {
        let path_part = &uri[scheme_end + 3..];
        // Normalize to file:// scheme for consistent pattern matching
        format!("file://{}", path_part)
    } else {
        // No scheme, treat as file path
        format!("file://{}", uri)
    }
}

#[cfg(test)]
mod error_handling_tests {
    use super::*;
    use std::sync::atomic::AtomicU32;

    // =========================================================================
    // RetryConfig Tests
    // =========================================================================

    #[test]
    fn test_retry_config_default() {
        let config = RetryConfig::default();

        assert_eq!(config.max_retries, crate::constants::DEFAULT_MAX_RETRIES);
        assert_eq!(
            config.initial_delay_ms,
            crate::constants::DEFAULT_INITIAL_RETRY_DELAY_MS
        );
        assert_eq!(
            config.max_delay_ms,
            crate::constants::DEFAULT_MAX_RETRY_DELAY_MS
        );
        assert!(
            (config.backoff_multiplier - crate::constants::DEFAULT_RETRY_BACKOFF_MULTIPLIER).abs()
                < 0.001
        );
        assert!(
            (config.jitter_factor - crate::constants::DEFAULT_RETRY_JITTER_FACTOR).abs() < 0.001
        );
    }

    #[test]
    fn test_retry_config_from_error_handling_config() {
        let error_cfg = crate::config::ErrorHandlingConfig {
            max_retries: 5,
            initial_retry_delay_ms: 200,
            max_retry_delay_ms: 10000,
            retry_backoff_multiplier: 3.0,
            retry_jitter_factor: 0.5,
            ..Default::default()
        };

        let retry_config = RetryConfig::from(&error_cfg);

        assert_eq!(retry_config.max_retries, 5);
        assert_eq!(retry_config.initial_delay_ms, 200);
        assert_eq!(retry_config.max_delay_ms, 10000);
        assert!((retry_config.backoff_multiplier - 3.0).abs() < 0.001);
        assert!((retry_config.jitter_factor - 0.5).abs() < 0.001);
    }

    // =========================================================================
    // retry_with_backoff Tests
    // =========================================================================

    #[tokio::test]
    async fn test_retry_success_on_first_attempt() {
        let config = RetryConfig::default();
        let attempt_count = Arc::new(AtomicU32::new(0));
        let attempt_count_clone = attempt_count.clone();

        let result = retry_with_backoff("test_op", &config, || {
            let count = attempt_count_clone.clone();
            async move {
                count.fetch_add(1, Ordering::Relaxed);
                Ok::<i32, anyhow::Error>(42)
            }
        })
        .await;

        match result {
            RetryResult::Success(val) => assert_eq!(val, 42),
            RetryResult::Failed(_) => panic!("Expected success"),
        }

        // Should only attempt once on success
        assert_eq!(attempt_count.load(Ordering::Relaxed), 1);
    }

    #[tokio::test]
    async fn test_retry_success_after_failures() {
        let config = RetryConfig {
            max_retries: 3,
            initial_delay_ms: 1, // Very short for testing
            max_delay_ms: 10,
            backoff_multiplier: 2.0,
            jitter_factor: 0.0, // No jitter for predictable testing
        };

        let attempt_count = Arc::new(AtomicU32::new(0));
        let attempt_count_clone = attempt_count.clone();

        // Fail first 2 times, succeed on 3rd
        let result = retry_with_backoff("test_op", &config, || {
            let count = attempt_count_clone.clone();
            async move {
                let attempt = count.fetch_add(1, Ordering::Relaxed) + 1;
                if attempt < 3 {
                    Err(anyhow::anyhow!("Simulated failure {}", attempt))
                } else {
                    Ok::<i32, anyhow::Error>(42)
                }
            }
        })
        .await;

        match result {
            RetryResult::Success(val) => assert_eq!(val, 42),
            RetryResult::Failed(_) => panic!("Expected success after retries"),
        }

        // Should have attempted 3 times
        assert_eq!(attempt_count.load(Ordering::Relaxed), 3);
    }

    #[tokio::test]
    async fn test_retry_all_attempts_fail() {
        let config = RetryConfig {
            max_retries: 2, // Initial + 2 retries = 3 attempts
            initial_delay_ms: 1,
            max_delay_ms: 10,
            backoff_multiplier: 2.0,
            jitter_factor: 0.0,
        };

        let attempt_count = Arc::new(AtomicU32::new(0));
        let attempt_count_clone = attempt_count.clone();

        let result = retry_with_backoff("test_op", &config, || {
            let count = attempt_count_clone.clone();
            async move {
                count.fetch_add(1, Ordering::Relaxed);
                Err::<i32, anyhow::Error>(anyhow::anyhow!("Always fails"))
            }
        })
        .await;

        match result {
            RetryResult::Success(_) => panic!("Expected failure"),
            RetryResult::Failed(e) => {
                assert!(e.to_string().contains("Always fails"));
            }
        }

        // max_retries=2 means 3 total attempts (initial + 2 retries)
        assert_eq!(attempt_count.load(Ordering::Relaxed), 3);
    }

    #[tokio::test]
    async fn test_retry_delay_increases_exponentially() {
        let config = RetryConfig {
            max_retries: 4,
            initial_delay_ms: 10,
            max_delay_ms: 1000,
            backoff_multiplier: 2.0,
            jitter_factor: 0.0, // No jitter for predictable timing
        };

        let timestamps = Arc::new(std::sync::Mutex::new(Vec::new()));
        let timestamps_clone = timestamps.clone();

        let result = retry_with_backoff("test_op", &config, || {
            let ts = timestamps_clone.clone();
            async move {
                ts.lock().unwrap().push(Instant::now());
                Err::<i32, anyhow::Error>(anyhow::anyhow!("Always fails"))
            }
        })
        .await;

        assert!(matches!(result, RetryResult::Failed(_)));

        let times = timestamps.lock().unwrap();
        assert_eq!(times.len(), 5); // Initial + 4 retries

        // Verify delays are approximately doubling (with some tolerance for execution time)
        // Delay 1: ~10ms, Delay 2: ~20ms, Delay 3: ~40ms, Delay 4: ~80ms
        let delays: Vec<u128> = times
            .windows(2)
            .map(|w| w[1].duration_since(w[0]).as_millis())
            .collect();

        // Each delay should be roughly double the previous (within 50% tolerance for test stability)
        for i in 1..delays.len() {
            let ratio = delays[i] as f64 / delays[i - 1] as f64;
            assert!(
                ratio > 1.5 && ratio < 2.5,
                "Delay ratio {} at index {} not within expected range (delays: {:?})",
                ratio,
                i,
                delays
            );
        }
    }

    #[tokio::test]
    async fn test_retry_delay_capped_at_max() {
        let config = RetryConfig {
            max_retries: 5,
            initial_delay_ms: 100,
            max_delay_ms: 150, // Cap at 150ms - should be hit after first retry
            backoff_multiplier: 2.0,
            jitter_factor: 0.0,
        };

        let timestamps = Arc::new(std::sync::Mutex::new(Vec::new()));
        let timestamps_clone = timestamps.clone();

        let _ = retry_with_backoff("test_op", &config, || {
            let ts = timestamps_clone.clone();
            async move {
                ts.lock().unwrap().push(Instant::now());
                Err::<i32, anyhow::Error>(anyhow::anyhow!("Always fails"))
            }
        })
        .await;

        let times = timestamps.lock().unwrap();
        let delays: Vec<u128> = times
            .windows(2)
            .map(|w| w[1].duration_since(w[0]).as_millis())
            .collect();

        // After first delay (100ms), subsequent should be capped at 150ms
        for delay in delays.iter().skip(1) {
            assert!(*delay <= 200, "Delay {} exceeded max", delay); // Some tolerance for timing
        }
    }

    #[tokio::test]
    async fn test_retry_with_jitter() {
        let config = RetryConfig {
            max_retries: 10,
            initial_delay_ms: 50,
            max_delay_ms: 1000,
            backoff_multiplier: 1.0, // No growth, just jitter
            jitter_factor: 0.5,      // 50% jitter
        };

        let timestamps = Arc::new(std::sync::Mutex::new(Vec::new()));
        let timestamps_clone = timestamps.clone();

        let _ = retry_with_backoff("test_op", &config, || {
            let ts = timestamps_clone.clone();
            async move {
                ts.lock().unwrap().push(Instant::now());
                Err::<i32, anyhow::Error>(anyhow::anyhow!("Always fails"))
            }
        })
        .await;

        let times = timestamps.lock().unwrap();
        let delays: Vec<u128> = times
            .windows(2)
            .map(|w| w[1].duration_since(w[0]).as_millis())
            .collect();

        // With 50% jitter on 50ms base, delays should be in range [25ms, 75ms]
        // Allow some tolerance for test stability
        for delay in &delays {
            assert!(
                *delay >= 15 && *delay <= 100,
                "Delay {} outside jitter range",
                delay
            );
        }

        // With jitter, delays should vary (not all identical)
        let unique_delays: std::collections::HashSet<u128> = delays.iter().cloned().collect();
        assert!(
            unique_delays.len() > 1,
            "Jitter should produce varying delays"
        );
    }

    // =========================================================================
    // ErrorTracker Tests
    // =========================================================================

    #[test]
    fn test_error_tracker_record_error() {
        let config = crate::config::ErrorHandlingConfig::default();
        let tracker = ErrorTracker::new(config);

        let (should_backoff, should_abort, total, rate) = tracker.record_error();

        assert!(!should_backoff); // Single error shouldn't trigger backoff
        assert!(!should_abort); // Far below threshold
        assert_eq!(total, 1);
        assert!(rate > 0.0);
    }

    #[test]
    fn test_error_tracker_abort_threshold() {
        let config = crate::config::ErrorHandlingConfig {
            max_total_errors: 5, // Low threshold for testing
            ..Default::default()
        };
        let tracker = ErrorTracker::new(config);

        // Record 4 errors - should not abort
        for _ in 0..4 {
            let (_, should_abort, _, _) = tracker.record_error();
            assert!(!should_abort);
        }

        // 5th error should trigger abort
        let (_, should_abort, total, _) = tracker.record_error();
        assert!(should_abort);
        assert_eq!(total, 5);
    }

    #[test]
    fn test_error_tracker_get_stats() {
        let config = crate::config::ErrorHandlingConfig::default();
        let tracker = ErrorTracker::new(config);

        // Record some errors
        for _ in 0..3 {
            tracker.record_error();
        }

        let (total, rate) = tracker.get_stats();
        assert_eq!(total, 3);
        assert!(rate > 0.0);
    }

    #[test]
    fn test_error_tracker_time_window_clears() {
        let config = crate::config::ErrorHandlingConfig {
            error_rate_window: 0.01, // 10ms window for fast test
            ..Default::default()
        };
        let tracker = ErrorTracker::new(config);

        // Record error
        tracker.record_error();
        let (_, rate1) = tracker.get_stats();
        assert!(rate1 > 0.0);

        // Wait for window to expire
        std::thread::sleep(Duration::from_millis(20));

        // Rate should have dropped (errors aged out)
        let (total, rate2) = tracker.get_stats();
        assert_eq!(total, 1); // Total is cumulative
        assert!(
            rate2 < rate1,
            "Rate should decrease as errors age out of window"
        );
    }

    // =========================================================================
    // Backoff State Recovery Tests
    // =========================================================================

    #[test]
    fn test_error_rate_recovers_after_time() {
        let config = crate::config::ErrorHandlingConfig {
            error_rate_window: 0.05,    // 50ms window
            error_rate_threshold: 10.0, // 10 errors/sec to trigger backoff
            ..Default::default()
        };
        let tracker = ErrorTracker::new(config);

        // Rapid errors to trigger backoff state
        for _ in 0..5 {
            tracker.record_error();
        }

        // Should be in high error rate state
        let (_, rate_before) = tracker.get_stats();
        assert!(rate_before > 10.0, "Should have high error rate");

        // Wait for window to expire
        std::thread::sleep(Duration::from_millis(100));

        // Error rate should have recovered
        let (_, rate_after) = tracker.get_stats();
        assert!(
            rate_after < rate_before,
            "Error rate should decrease over time"
        );
    }
}

// =============================================================================
// glob_list_params Tests
//
// These tests document the bug that existed prior to the fix and prove that the
// new helper produces correct (list_prefix, recursive) pairs for every pattern
// shape encountered in real workloads.
//
// BUG (before fix):
//   prefetch_uris_multi_backend used `rfind('/')` to compute list_prefix.
//   For a deep-glob URI such as:
//       "gs://bucket/unet3d/scan.d*_w*.dir/**/*"
//   rfind('/') returns the position just before the trailing *, giving:
//       list_prefix = "gs://bucket/unet3d/scan.d*_w*.dir/**/"  ← contains '*'!
//   GCS/S3/Azure treat prefix bytes literally, so this returns 0 results in
//   < 100 ms and the workload fails with "No URIs found for GET pattern".
//   The same bug existed in prefetch_uris_multi_endpoint.
//
// FIX:
//   glob_list_params finds the FIRST '*' in the URI, then strips back to the
//   last '/' before that position, guaranteeing a wildcard-free prefix.
//   It also sets recursive=true when '*' appears inside a directory component,
//   which is required for backends that don't recurse by default.
// =============================================================================
#[cfg(test)]
mod glob_list_params_tests {
    use super::*;
    use crate::directory_tree::{DirectoryStructureConfig, DirectoryTree, TreeManifest};

    // -------------------------------------------------------------------------
    // Helpers
    // -------------------------------------------------------------------------

    /// Demonstrate what the OLD (broken) code produced for a given URI.
    /// rfind('/') + 1 gives the "last-slash" prefix — broken for deep globs.
    fn old_list_prefix(uri: &str) -> &str {
        let base_end = uri.rfind('/').map(|i| i + 1).unwrap_or(0);
        &uri[..base_end]
    }

    // -------------------------------------------------------------------------
    // 1.  The exact URI from the failing GCS RAPID workload
    // -------------------------------------------------------------------------

    /// Proves the old code produced a wildcard-contaminated prefix.
    #[test]
    fn old_code_produces_wildcard_prefix_for_deep_glob() {
        let uri = "gs://sig65-rapid1/unet3d/scan.d*_w*.dir/**/*";
        let prefix = old_list_prefix(uri);
        // Old behaviour: prefix ends at the last slash, just before the trailing *
        assert_eq!(
            prefix, "gs://sig65-rapid1/unet3d/scan.d*_w*.dir/**/",
            "OLD CODE regression: prefix contains '*' — object-storage listing \
             returns 0 results immediately"
        );
        assert!(
            prefix.contains('*'),
            "OLD prefix still has '*' in it — this is the bug"
        );
    }

    /// Proves the new code produces the correct (wildcard-free) prefix.
    #[test]
    fn new_code_produces_clean_prefix_for_deep_glob() {
        let uri = "gs://sig65-rapid1/unet3d/scan.d*_w*.dir/**/*";
        let (prefix, recursive) = glob_list_params(uri);
        assert_eq!(
            prefix, "gs://sig65-rapid1/unet3d/",
            "NEW CODE: prefix is safe (no '*') so GCS will return all objects under unet3d/"
        );
        assert!(
            recursive,
            "Deep glob ('*' inside directory component) requires recursive listing"
        );
        assert!(!prefix.contains('*'), "Prefix must be wildcard-free");
    }

    // -------------------------------------------------------------------------
    // 2.  Simple filename glob — behaviour must NOT change
    // -------------------------------------------------------------------------

    /// For a simple filename-only wildcard the old and new code should agree.
    #[test]
    fn simple_filename_glob_unchanged() {
        let uri = "s3://my-bucket/data/prepared-*.dat";
        let old_prefix = old_list_prefix(uri);
        let (new_prefix, recursive) = glob_list_params(uri);
        // Both should strip to the directory
        assert_eq!(
            old_prefix, "s3://my-bucket/data/",
            "OLD: simple filename glob prefix"
        );
        assert_eq!(
            new_prefix, "s3://my-bucket/data/",
            "NEW: simple filename glob prefix — must match old behaviour"
        );
        assert!(
            !recursive,
            "Simple filename glob does NOT need recursive listing"
        );
    }

    // -------------------------------------------------------------------------
    // 3.  Additional pattern shapes
    // -------------------------------------------------------------------------

    #[test]
    fn wildcard_only_in_first_dir_component() {
        // The first '*' is in the first directory level after the bucket
        let uri = "s3://bucket/dir*/subdir/file.dat";
        let (prefix, recursive) = glob_list_params(uri);
        assert_eq!(
            prefix, "s3://bucket/",
            "Wildcard in first dir component — prefix must be just the bucket root"
        );
        assert!(recursive, "Wildcard before last slash → recursive");
    }

    #[test]
    fn double_star_glob_unet3d_variant() {
        // Pattern with both dir-level globs and trailing **/*
        let uri = "gs://bucket/prefix/scan.d1_w1.dir/**/*";
        let (prefix, recursive) = glob_list_params(uri);
        // No '*' in "scan.d1_w1.dir/" — first '*' is inside "**"
        assert_eq!(prefix, "gs://bucket/prefix/scan.d1_w1.dir/");
        assert!(recursive);
        assert!(!prefix.contains('*'));
    }

    #[test]
    fn file_uri_flat_glob() {
        let uri = "file:///tmp/bench/prepared-*.dat";
        let (prefix, recursive) = glob_list_params(uri);
        assert_eq!(prefix, "file:///tmp/bench/");
        assert!(!recursive);
    }

    #[test]
    fn relative_path_glob() {
        // No scheme — relative paths used with multi-endpoint local storage
        let uri = "data/prepared-*.dat";
        let (prefix, recursive) = glob_list_params(uri);
        assert_eq!(prefix, "data/");
        assert!(!recursive);
    }

    #[test]
    fn star_at_root_no_slash_before_it() {
        // Pathological: glob starts with '*' (no safe parent directory)
        let uri = "*.dat";
        let (prefix, recursive) = glob_list_params(uri);
        assert_eq!(
            prefix, "",
            "No '/' before '*' → empty prefix (list everything)"
        );
        assert!(!recursive);
    }

    // -------------------------------------------------------------------------
    // 4.  glob_to_regex: returned objects match the glob after listing
    // -------------------------------------------------------------------------
    //
    // Even with the correct prefix the filter regex must match what the storage
    // backend actually returns.  These tests verify that objects with the exact
    // naming produced by DirectoryTree are matched by the normalized regex.

    #[test]
    fn regex_matches_objects_returned_by_deep_listing() {
        // Simulated objects as returned by GCS list("gs://bucket/unet3d/", recursive=true)
        // after our fix — one object per leaf directory.
        let listed = vec![
            "gs://sig65-rapid1/unet3d/scan.d1_w1.dir/scan.d2_w1.dir/file_00000000.dat",
            "gs://sig65-rapid1/unet3d/scan.d1_w1.dir/scan.d2_w2.dir/file_00000001.dat",
            "gs://sig65-rapid1/unet3d/scan.d1_w28.dir/scan.d2_w28.dir/file_00050175.dat",
        ];

        let pattern = "gs://sig65-rapid1/unet3d/scan.d*_w*.dir/**/*";
        let normalized_pattern = normalize_scheme_for_matching(pattern);
        let re = glob_to_regex(&normalized_pattern).expect("valid regex");

        for uri in &listed {
            let normalized = normalize_scheme_for_matching(uri);
            assert!(
                re.is_match(&normalized),
                "Regex should match '{}' (normalized: '{}')",
                uri,
                normalized
            );
        }
    }

    #[test]
    fn regex_does_not_match_wrong_prefix() {
        // Objects under a different bucket should NOT match
        let listed =
            vec!["gs://other-bucket/unet3d/scan.d1_w1.dir/scan.d2_w1.dir/file_00000000.dat"];

        let pattern = "gs://sig65-rapid1/unet3d/scan.d*_w*.dir/**/*";
        let normalized_pattern = normalize_scheme_for_matching(pattern);
        let re = glob_to_regex(&normalized_pattern).expect("valid regex");

        for uri in &listed {
            let normalized = normalize_scheme_for_matching(uri);
            assert!(
                !re.is_match(&normalized),
                "Regex must NOT match object from different bucket: '{}'",
                uri
            );
        }
    }

    // -------------------------------------------------------------------------
    // 5.  TreeManifest paths match the GET glob pattern
    // -------------------------------------------------------------------------
    //
    // This proves the end-to-end chain for the "GET-only, no listing" fix:
    //   a. DirectoryTree generates paths deterministically from config.
    //   b. Each generated path matches the glob in the YAML workload section.
    //   c. Therefore the PathSelector will select valid objects without any
    //      GCS listing call.

    #[test]
    fn tree_manifest_paths_match_get_glob() {
        // Mirror the unet3d_1-host_gcs-rapid.yaml directory_structure config
        let dir_config = DirectoryStructureConfig {
            width: 2, // Small for test speed; shape identical to width=28
            depth: 2,
            files_per_dir: 3,
            distribution: "bottom".to_string(),
            dir_mask: "scan.d%d_w%d.dir".to_string(),
        };

        let tree = DirectoryTree::new(dir_config).expect("tree generation failed");
        let manifest = TreeManifest::from_tree(&tree);

        // Every file path from the manifest must match the workload GET pattern
        let glob_pattern_suffix = "scan.d*_w*.dir/**/*";
        // Build a regex that matches the relative path portion (no URI prefix)
        let escaped = regex::escape(glob_pattern_suffix).replace(r"\*", ".*");
        let re = regex::Regex::new(&format!("^{}$", escaped)).expect("valid regex");

        assert!(manifest.total_files > 0, "Manifest must have files");

        for idx in 0..manifest.total_files {
            let path = manifest
                .get_file_path(idx)
                .unwrap_or_else(|| panic!("get_file_path({}) returned None", idx));
            assert!(
                re.is_match(&path),
                "Manifest file path '{}' (index {}) does not match glob '{}'",
                path,
                idx,
                glob_pattern_suffix
            );
        }
    }

    #[test]
    fn tree_manifest_synthesised_without_io_matches_expected_count() {
        // Reproduces the exact config from the failing YAML (scaled down for test speed)
        // to prove that manifest synthesis is pure arithmetic with the correct total.
        let dir_config = DirectoryStructureConfig {
            width: 28,
            depth: 2,
            files_per_dir: 64,
            distribution: "bottom".to_string(),
            dir_mask: "scan.d%d_w%d.dir".to_string(),
        };

        let tree = DirectoryTree::new(dir_config)
            .expect("tree generation is pure computation, never fails");
        let manifest = TreeManifest::from_tree(&tree);

        // 28×28 = 784 leaf directories, 784×64 = 50,176 files — no GCS listing needed
        assert_eq!(
            manifest.total_dirs,
            784 + 28, // leaf dirs + level-1 dirs
            "Total directory count (width=28, depth=2)"
        );
        assert_eq!(
            manifest.total_files, 50_176,
            "Total file count must be 784 leaf dirs × 64 files"
        );
        assert_eq!(manifest.files_per_dir, 64);
    }
}

#[cfg(test)]
mod arc_multi_endpoint_wrapper_tests {
    use super::*;

    #[tokio::test]
    async fn put_with_report_reaches_the_store() {
        // A store says something about a write only for direct I/O, which not every temporary directory has.
        let dir = tempfile::tempdir_in(concat!(env!("CARGO_MANIFEST_DIR"), "/target")).unwrap();
        let store = s3dlio::MultiEndpointStore::new(
            vec![format!("direct://{}/", dir.path().display())],
            s3dlio::LoadBalanceStrategy::RoundRobin,
            None,
        )
        .unwrap();
        let wrapper = ArcMultiEndpointWrapper(Arc::new(store));
        let uri = format!("direct://{}/a", dir.path().display());
        let report = wrapper
            .put_with_report(&uri, bytes::Bytes::from_static(b"x"))
            .await
            .unwrap();
        assert!(
            report.copied_because_unaligned.is_some(),
            "the trait's default says nothing"
        );
    }
}
