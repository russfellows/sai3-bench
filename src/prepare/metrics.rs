//! Prepare phase metrics and data structures

use crate::config::PrepareStrategy;

/// Information about a prepared object
#[derive(Debug, Clone)]
pub struct PreparedObject {
    pub uri: String,
    pub size: u64,
    pub created: bool, // True if we created it, false if it already existed
}

/// Metrics collected during prepare phase
///
/// Tracks PUT operations and directory creation with full HDR histogram support.
/// Follows same structure as workload metrics (OpAgg + OpHists + SizeBins).
#[derive(Debug, Clone)]
pub struct PrepareMetrics {
    /// Wall clock time for entire prepare phase (seconds)
    pub wall_seconds: f64,

    /// PUT operation aggregate metrics
    pub put: crate::workload::OpAgg,

    /// PUT operation size bins
    pub put_bins: crate::workload::SizeBins,

    /// PUT operation HDR histograms (9 size buckets)
    pub put_hists: crate::metrics::OpHists,

    /// Directory operations (mkdir) - treated as metadata ops
    pub mkdir: crate::workload::OpAgg,

    /// Number of directories created (not tracked per-size, always zero-byte ops)
    pub mkdir_count: u64,

    /// Total objects created (excludes pre-existing objects)
    pub objects_created: u64,

    /// Total objects that already existed (skipped)
    pub objects_existed: u64,

    /// Objects found before anything was created; `objects_existed` holds them only if nothing was missing
    pub objects_found: u64,

    /// Objects whose write failed
    pub errors: u64,

    /// The last such failure, with its object and its whole chain of causes
    pub last_error: Option<String>,

    /// Prepare strategy used
    pub strategy: PrepareStrategy,

    /// v0.8.23: Per-endpoint statistics (if multi-endpoint was used)
    pub endpoint_stats: Option<Vec<crate::workload::EndpointStatsSnapshot>>,
}

impl PrepareMetrics {
    /// A prepare that had errors and neither created nor found an object is a failed prepare.
    pub fn check_some_success(&self) -> anyhow::Result<()> {
        if self.errors > 0 && self.put.ops == 0 && self.objects_found == 0 {
            anyhow::bail!(
                "No object was prepared: {} errors, the last: {}",
                self.errors,
                self.last_error.as_deref().unwrap_or("not kept")
            );
        }
        Ok(())
    }

    /// Before a prepare is declared failed: the listing may not have seen objects that are there and could not be
    /// written again. Look up some of those whose write failed; one with the expected size means it has not failed.
    pub(crate) async fn find_existing(
        &mut self,
        stores: &std::collections::HashMap<String, std::sync::Arc<Box<dyn s3dlio::ObjectStore>>>,
        failures: &[super::PrepareFailure],
    ) {
        if self.check_some_success().is_ok() {
            return;
        }
        for f in failures
            .iter()
            .take(crate::constants::PREPARE_EXISTING_PROBE_LIMIT)
        {
            let Some((_, store)) = stores.iter().find(|(uri, _)| f.uri.starts_with(*uri)) else {
                continue;
            };
            // An empty object may be what is left of a failed write.
            match store.stat(&f.uri).await {
                Ok(m) if m.size > 0 && m.size == f.size => {
                    self.objects_found += 1;
                    return;
                }
                _ => {}
            }
        }
    }

    /// Add the failed writes of one part of the prepare.
    pub(crate) fn add_failures(&mut self, errors: u64, failures: &[super::PrepareFailure]) {
        self.errors += errors;
        if let Some(f) = failures.last() {
            self.last_error = Some(format!("{}: {}", f.uri, f.error));
        }
    }
}

impl Default for PrepareMetrics {
    fn default() -> Self {
        Self {
            wall_seconds: 0.0,
            put: crate::workload::OpAgg::default(),
            put_bins: crate::workload::SizeBins::default(),
            put_hists: crate::metrics::OpHists::new(),
            mkdir: crate::workload::OpAgg::default(),
            mkdir_count: 0,
            objects_created: 0,
            objects_existed: 0,
            objects_found: 0,
            errors: 0,
            last_error: None,
            strategy: PrepareStrategy::Sequential,
            endpoint_stats: None,
        }
    }
}

/// Helper to compute OpAgg from histogram data
pub(crate) fn compute_op_agg(
    hists: &crate::metrics::OpHists,
    total_bytes: u64,
    total_ops: u64,
) -> crate::workload::OpAgg {
    if total_ops == 0 {
        return crate::workload::OpAgg::default();
    }

    // Merge all size bucket histograms into one combined histogram
    let combined = hists.combined_histogram();

    crate::workload::OpAgg {
        bytes: total_bytes,
        ops: total_ops,
        mean_us: combined.mean() as u64,
        p50_us: combined.value_at_quantile(0.50),
        p95_us: combined.value_at_quantile(0.95),
        p99_us: combined.value_at_quantile(0.99),
    }
}
