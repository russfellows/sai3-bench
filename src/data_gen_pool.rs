// src/data_gen_pool.rs
//
// High-performance data generation pool for sai3-bench
//
// ROLLING-POINTER DESIGN (v0.8.91):
// Generates a single POOL_BLOCK_SIZE (1 MB) buffer via dgen-data, then hands out
// zero-copy Bytes::slice() windows as successive PUT operations consume it.  Only
// when the remaining bytes in the pool are insufficient for the next request (or the
// dedup/compress/seed config changes) is a new buffer generated.
//
// This means:
//  - Generator setup cost paid once per 1 MB of data produced (not once per PUT)
//  - No data copying for any object size ≤ POOL_BLOCK_SIZE
//  - Each returned Bytes holds its own Arc reference into the 1 MB allocation; the
//    allocation stays alive until the last in-flight PUT drops its Bytes handle
//  - Objects larger than POOL_BLOCK_SIZE get a page-aligned buffer of their own, which the thread that writes the object
//    overwrites with new random data and which is used again after the PUT. No other thread takes part: on fast storage,
//    threads that share the work cost many times what the data costs.

use bytes::Bytes;
use std::cell::RefCell;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::LazyLock;

// Hardware detection from s3dlio (always available at runtime)
use s3dlio::hardware;

// dgen-data: high-performance data generation
pub use dgen_data::constants::BLOCK_SIZE as POOL_BLOCK_SIZE;
use dgen_data::{DataGenerator, GeneratorConfig, NumaMode, RollingPool};

use crate::constants::PUT_BUFFERS_MAX_IDLE_BYTES;
use crate::engine_replay::buffers::BufferPool;

// ============================================================================
// Global RNG Seed (Per-Agent, Per-Run Uniqueness)
// ============================================================================

static GLOBAL_RNG_SEED: AtomicU64 = AtomicU64::new(0);

/// Set the global RNG seed for this process.
///
/// Combines process ID + optional agent ID + nanosecond timestamp so that each
/// agent instance and each successive run generates distinct data patterns,
/// preventing accidental storage-level deduplication.
pub fn set_global_rng_seed(agent_id: Option<&str>) {
    use std::collections::hash_map::DefaultHasher;
    use std::hash::{Hash, Hasher};
    use std::time::{SystemTime, UNIX_EPOCH};

    let mut hasher = DefaultHasher::new();
    std::process::id().hash(&mut hasher);
    rand::random::<u64>().hash(&mut hasher); // hosts may have the same process number and time
    if let Some(id) = agent_id {
        id.hash(&mut hasher);
    }
    let timestamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos() as u64;
    timestamp.hash(&mut hasher);

    let seed = hasher.finish();
    GLOBAL_RNG_SEED.store(seed, Ordering::Relaxed);

    tracing::info!(
        "Data generation RNG seed: {} (agent_id: {:?}, pid: {}, timestamp: {}ns)",
        seed,
        agent_id,
        std::process::id(),
        timestamp
    );
}

fn get_rng_seed() -> u64 {
    let seed = GLOBAL_RNG_SEED.load(Ordering::Relaxed);
    if seed == 0 {
        set_global_rng_seed(None);
        GLOBAL_RNG_SEED.load(Ordering::Relaxed)
    } else {
        seed
    }
}

// ============================================================================
// Rolling Pool — Thread-Local (backed by dgen_data::RollingPool)
// ============================================================================
//
// One pool per OS thread.  The pool tuple holds (RollingPool, last_seed) so
// that a change in the global RNG seed (new agent run) forces a full refill,
// preventing successive runs from reusing the same data pattern.

thread_local! {
    static ROLLING_POOL: RefCell<Option<(RollingPool, u64)>> = const { RefCell::new(None) };
}

/// Generate exactly `size` bytes of synthetic data (the main entry point).
///
/// For `size` ≤ POOL_BLOCK_SIZE (1 MB):
///   Returns a zero-copy `Bytes::slice()` window into the shared 1 MB pool.
///   The backing 1 MB allocation is Arc-shared; each returned slice holds its
///   own Arc reference and keeps the allocation alive until dropped.
///
/// For `size` > POOL_BLOCK_SIZE:
///   Overwrites a reused, page-aligned buffer with new data, on the calling thread. The buffer goes back when the last
///   `Bytes` of it is dropped. Aligned, so that direct I/O takes it as it is, without a copy.
pub fn generate_data_cached(size: usize, dedup: usize, compress: usize) -> Bytes {
    let seed = get_rng_seed();

    // ── Large object fast path ────────────────────────────────────────────
    if size > POOL_BLOCK_SIZE {
        return generate_large(size, dedup, compress, seed);
    }

    // ── Small/medium object rolling pool path ─────────────────────────────
    ROLLING_POOL.with(|cell| {
        let mut pool_opt = cell.borrow_mut();

        // Replace the pool entirely when the global seed changes (new agent run).
        let seed_changed = pool_opt.as_ref().is_none_or(|(_, s)| *s != seed);
        if seed_changed {
            *pool_opt = Some((RollingPool::new(dedup, compress), seed));
        }

        let (pool, _) = pool_opt.as_mut().unwrap();
        // reconfigure() is a no-op if dedup/compress are unchanged; otherwise
        // it regenerates the 1 MB block before serving the next slice.
        pool.reconfigure(dedup, compress);
        pool.next_slice(size)
    })
}

/// The buffers of all large PUTs of the process.
static PUT_BUFFERS: LazyLock<BufferPool> =
    LazyLock::new(|| BufferPool::new(PUT_BUFFERS_MAX_IDLE_BYTES));

/// Free the buffers that no PUT is using.
pub(crate) fn drop_idle_buffers() {
    PUT_BUFFERS.drop_idle();
}

/// Large objects generated so far: each has a seed of its own.
static LARGE_OBJECTS: AtomicU64 = AtomicU64::new(0);

fn generate_large(size: usize, dedup: usize, compress: usize, seed: u64) -> Bytes {
    let object = LARGE_OBJECTS.fetch_add(1, Ordering::Relaxed);
    let mut buf = PUT_BUFFERS.acquire(size);
    let written = DataGenerator::new(GeneratorConfig {
        size,
        dedup_factor: dedup.max(1),
        compress_factor: compress.max(1),
        numa_mode: NumaMode::Disabled,
        max_threads: Some(1),
        numa_node: None,
        block_size: None,
        seed: Some(seed.wrapping_add(object)),
    })
    .fill_chunk(buf.as_mut_slice());
    assert_eq!(written, size, "the generator was made for this size");
    Bytes::from_owner(buf)
}

/// Generate data with optimal settings.
///
/// This is the public API called by workload.rs, prepare/sequential.rs,
/// prepare/parallel.rs, and replay.rs.  Signature is unchanged from v0.8.90;
/// all callers continue to work without modification.
pub fn generate_data_optimized(size: usize, dedup: usize, compress: usize) -> Bytes {
    generate_data_cached(size, dedup, compress)
}

/// Print hardware detection info at startup.
pub fn print_hardware_info() {
    let affinity_cpus = hardware::get_affinity_cpu_count();
    let total_cpus = hardware::total_cpus();
    let numa_available = hardware::is_numa_available();

    tracing::info!("=== Hardware Detection ===");
    tracing::info!("  CPUs available to this process: {}", affinity_cpus);
    tracing::info!("  Total system CPUs: {}", total_cpus);
    if numa_available {
        tracing::info!("  NUMA: Detected (multi-socket system)");
    } else {
        tracing::info!("  NUMA: Not available (UMA/single-socket system)");
    }
    tracing::info!(
        "  Data generation: {} threads (dgen-data rolling pool, {} MB blocks)",
        hardware::recommended_data_gen_threads(None, None),
        POOL_BLOCK_SIZE / (1024 * 1024)
    );
    tracing::info!("========================");
}

// ============================================================================
// Unit Tests
// ============================================================================

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    // Helper: reset thread-local pool so each test starts clean.
    fn reset_pool() {
        ROLLING_POOL.with(|cell| *cell.borrow_mut() = None);
        // Non-deterministic seed ensures successive tests don't share pools
        // across the reset boundary.
        set_global_rng_seed(None);
    }

    // ── Exact-size correctness ────────────────────────────────────────────

    #[test]
    fn test_small_object_1_byte() {
        reset_pool();
        let data = generate_data_optimized(1, 1, 1);
        assert_eq!(data.len(), 1, "1-byte object must be exactly 1 byte");
    }

    #[test]
    fn test_small_object_64_bytes() {
        reset_pool();
        let data = generate_data_optimized(64, 1, 1);
        assert_eq!(data.len(), 64, "64-byte object must be exactly 64 bytes");
        // Verify the buffer isn't all zeros (data was actually generated)
        assert!(
            data.iter().any(|&b| b != 0),
            "Generated data should not be all zeros"
        );
    }

    #[test]
    fn test_small_object_512_bytes() {
        reset_pool();
        let data = generate_data_optimized(512, 1, 1);
        assert_eq!(data.len(), 512);
    }

    #[test]
    fn test_small_object_4096_bytes() {
        reset_pool();
        let data = generate_data_optimized(4096, 1, 1);
        assert_eq!(data.len(), 4096);
    }

    // ── Zero-copy: pool slices share backing allocation ───────────────────

    #[test]
    fn test_rolling_pool_advances_without_copy() {
        use dgen_data::RollingPool;
        // Test RollingPool directly rather than through generate_data_optimized().
        //
        // Reason: cargo test runs tests on multiple OS threads in parallel.
        // reset_pool() mutates the global GLOBAL_RNG_SEED atomic.  If a parallel
        // test calls reset_pool() between our two generate_data_optimized() calls,
        // the stored seed changes and generate_data_cached() rebuilds the pool,
        // serving slices from a completely different 1 MB allocation.  That breaks
        // the pointer-arithmetic assertion even though the pool itself is correct.
        //
        // Testing RollingPool directly is the right level: we're verifying that
        // dgen-data's zero-copy slicing contract holds, which is the invariant the
        // generate_data_cached() wrapper relies on.
        let mut pool = RollingPool::new(1, 1);
        let a = pool.next_slice(64);
        let b = pool.next_slice(64);

        assert_eq!(a.len(), 64);
        assert_eq!(b.len(), 64);

        // b starts immediately after a in the pool → ptr_b == ptr_a + 64
        let ptr_a = a.as_ptr() as usize;
        let ptr_b = b.as_ptr() as usize;
        assert_eq!(
            ptr_b,
            ptr_a + 64,
            "Second slice must start exactly 64 bytes after the first (zero-copy rolling pointer)"
        );

        // Both slices must lie within one POOL_BLOCK_SIZE window
        assert!(
            ptr_b + 64 <= ptr_a + POOL_BLOCK_SIZE,
            "Both slices must be within the same 1 MB pool block"
        );
    }

    #[test]
    fn test_slices_are_distinct_data() {
        // After rolling, the two 64-byte windows must contain different bytes
        // (because dgen-data generates unique content per block position).
        reset_pool();
        let a = generate_data_optimized(64, 1, 1);
        let b = generate_data_optimized(64, 1, 1);
        assert_ne!(
            a, b,
            "Consecutive pool slices should contain different data"
        );
    }

    // ── Pool exhaustion + refill ──────────────────────────────────────────

    #[test]
    fn test_pool_refill_on_exhaustion() {
        reset_pool();
        // 1 KB chunks, 2 × POOL_BLOCK_SIZE total → forces at least one refill
        let chunk = 1024;
        let count = (2 * POOL_BLOCK_SIZE) / chunk;
        for i in 0..count {
            let data = generate_data_optimized(chunk, 1, 1);
            assert_eq!(
                data.len(),
                chunk,
                "Chunk {} must be exactly {} bytes after pool refill",
                i,
                chunk
            );
        }
    }

    #[test]
    fn test_pool_refill_boundary_alignment() {
        // Request sizes that don't evenly divide POOL_BLOCK_SIZE to exercise
        // the boundary condition where the pool runs out mid-way.
        reset_pool();
        let chunk = 65537; // 64 KiB + 1; doesn't divide 1 MiB evenly
        let count = (3 * POOL_BLOCK_SIZE) / chunk + 1;
        for i in 0..count {
            let data = generate_data_optimized(chunk, 1, 1);
            assert_eq!(
                data.len(),
                chunk,
                "Chunk {} must be exact size at refill boundary",
                i
            );
        }
    }

    // ── Large objects (> POOL_BLOCK_SIZE) ────────────────────────────────

    #[test]
    fn test_large_object_exact_size() {
        reset_pool();
        let size = POOL_BLOCK_SIZE + 1; // 1 byte over the pool threshold
        let data = generate_data_optimized(size, 1, 1);
        assert_eq!(
            data.len(),
            size,
            "Large object must be exactly the requested size (truncate path)"
        );
    }

    #[test]
    fn test_large_object_multi_mb() {
        reset_pool();
        let size = 8 * POOL_BLOCK_SIZE; // 8 MB
        let data = generate_data_optimized(size, 1, 1);
        assert_eq!(data.len(), size);
    }

    /// Large objects reuse buffers, never content, and are aligned for direct I/O. No two blocks of 4 KiB are equal, within an
    /// object or between objects.
    #[test]
    fn large_objects_are_aligned_and_never_repeat_a_block() {
        let mut seen = std::collections::HashSet::new();
        for size in [2 * POOL_BLOCK_SIZE, 3 * POOL_BLOCK_SIZE + 4097] {
            for object in 0..12 {
                let data = generate_data_optimized(size, 1, 1);
                assert_eq!(data.len(), size);
                assert_eq!(data.as_ptr() as usize % 4096, 0, "not aligned");
                for block in data.as_chunks::<4096>().0 {
                    let start: [u8; 16] = block[..16].try_into().unwrap();
                    assert!(seen.insert(start), "a block of object {object} came twice");
                }
            }
        }
        assert!(PUT_BUFFERS.reused() > 0, "no buffer was reused");
    }

    /// Objects from a page to a block start on a page, and share no data with each other.
    #[test]
    fn small_objects_are_aligned_and_never_repeat_a_page() {
        let mut seen = std::collections::HashSet::new();
        for size in [4096, 5000, 128 << 10, 700_000, POOL_BLOCK_SIZE] {
            for object in 0..40 {
                let data = generate_data_optimized(size, 1, 1);
                assert_eq!(data.len(), size);
                assert_eq!(data.as_ptr() as usize % 4096, 0, "{size} bytes");
                for page in data.as_chunks::<4096>().0 {
                    let start: [u8; 16] = page[..16].try_into().unwrap();
                    assert!(seen.insert(start), "{size} bytes, object {object}");
                }
            }
        }
        // Tiny ones follow each other without a gap.
        let (a, b) = (
            generate_data_optimized(100, 1, 1),
            generate_data_optimized(100, 1, 1),
        );
        assert_ne!(a, b);
    }

    /// Each small object has the share of zeros that was asked, and is not all zeros or all random.
    #[test]
    fn small_objects_compress_one_by_one() {
        for size in [4096, 64 << 10, 600_000] {
            for _ in 0..8 {
                let data = generate_data_optimized(size, 1, 4);
                let zeros = data.iter().filter(|b| **b == 0).count() as f64 / size as f64;
                assert!((zeros - 0.751).abs() < 0.03, "{size} bytes: {zeros:.2}");
            }
        }
    }

    #[test]
    fn large_objects_have_the_compressible_and_repeated_share_that_was_asked() {
        let size = 8 * POOL_BLOCK_SIZE;
        // Buffers full of other data first, so that zeros must really be written.
        drop(generate_data_optimized(size, 1, 1));
        let half = generate_data_optimized(size, 1, 2);
        let zeros = half.iter().filter(|b| **b == 0).count() as f64 / size as f64;
        assert!((zeros - 0.502).abs() < 0.01, "{zeros:.3} zeros at 2:1");
        let twice = generate_data_optimized(size, 2, 1);
        let blocks: std::collections::HashSet<&[u8]> = twice.chunks(POOL_BLOCK_SIZE).collect();
        assert_eq!(blocks.len(), 4, "different blocks of 8 at a ratio of 2");
    }

    // ── Performance smoke tests (run with --release --ignored) ───────────

    #[test]
    #[ignore] // cargo test --release test_small_object_throughput -- --ignored --nocapture
    fn test_small_object_throughput() {
        println!("\n=== Small Object (64-byte) Rolling Pool Throughput ===\n");
        reset_pool();

        let size = 64;
        let count = 10_000_000usize; // 10 million × 64 bytes = ~640 MB
        let total_bytes = count * size;

        let start = Instant::now();
        for _ in 0..count {
            let _data = generate_data_optimized(size, 1, 1);
        }
        let elapsed = start.elapsed();

        println!("  Objects:    {}", count);
        println!("  Total data: {} MB", total_bytes / (1024 * 1024));
        println!("  Time:       {:.3}s", elapsed.as_secs_f64());
        println!(
            "  Rate:       {:.0} ops/s",
            count as f64 / elapsed.as_secs_f64()
        );
        println!(
            "  Throughput: {:.2} GB/s (data volume)",
            total_bytes as f64 / elapsed.as_secs_f64() / (1024.0 * 1024.0 * 1024.0)
        );
        println!("  Note: Most ops are Arc clone + slice (no generation)");
    }

    #[test]
    #[ignore] // cargo test --release test_large_object_throughput -- --ignored --nocapture
    fn test_large_object_throughput() {
        println!("\n=== Large Object (100 MB) Throughput ===\n");
        reset_pool();

        let size = 100 * 1024 * 1024;
        let count = 10usize;

        let start = Instant::now();
        for _ in 0..count {
            let _data = generate_data_optimized(size, 1, 1);
        }
        let elapsed = start.elapsed();
        let total_bytes = count * size;

        println!("  Objects:    {}", count);
        println!("  Total data: {} MB", total_bytes / (1024 * 1024));
        println!("  Time:       {:.3}s", elapsed.as_secs_f64());
        println!(
            "  Throughput: {:.2} GB/s",
            total_bytes as f64 / elapsed.as_secs_f64() / (1024.0 * 1024.0 * 1024.0)
        );
    }
}
