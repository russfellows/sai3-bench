//! Data buffers of engine replay.
//!
//! * [`BufferPool`]: reusable page-aligned buffers, for reads (`ObjectStore::get_into` fills a
//!   buffer of exactly the object's size) and for write data.
//! * [`WritePrep`]: background threads that fill write buffers before the writes are due. A
//!   prepared buffer goes to `put()` as `Bytes` without a copy ([`Bytes::from_owner`] with an owner
//!   that gives the buffer back to the pool when the last reference is dropped).
//!
//! # Memory
//!
//! Both bounds grow with the number of engines, so that one engine never waits for a buffer that
//! another one holds. [`Memory`] computes them.
//!
//! * Reads: `engines x reads-per-engine` buffers of the largest object read (rounded up to a power
//!   of two). All are allocated, and every page touched, before the clock starts
//!   ([`BufferPool::with_buffers`]), so no read pays for fresh memory.
//! * Writes: a buffer is being filled, filled and waiting, or being written. At most
//!   `engines x (ENGINE_WRITE_PREP_AHEAD + writes-per-engine)` buffers of the largest object written
//!   exist at once. This is enforced as a byte budget: a request that does not fit waits in a
//!   preparation thread (a single write larger than the budget is allowed alone).
//!
//! # Generated data
//!
//! Each buffer is generated whole, from its first byte, by one `DataGenerator` with its own seed
//! (a multi-threaded fill that starts partway through a generator block leaves bytes unwritten,
//! dgen-rs issue 11). Different writes get different seeds, so different data.

use crate::constants::{
    ENGINE_BUFFER_ALIGN, ENGINE_WRITE_PREP_AHEAD, ENGINE_WRITE_PREP_CPU_DIVISOR,
    ENGINE_WRITE_PREP_THREADS_PER_ENGINE,
};
use anyhow::{anyhow, Result};
use bytes::Bytes;
use dgen_data::{DataGenerator, GeneratorConfig, NumaMode};
use std::alloc::{alloc_zeroed, dealloc, Layout};
use std::ptr::NonNull;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};

/// Capacity of the buffer for an object of `len` bytes.
fn size_class(len: usize) -> usize {
    len.max(ENGINE_BUFFER_ALIGN).next_power_of_two()
}

/// `wanted` threads that fill write buffers, or as many as this machine has CPUs to give.
fn prep_threads(wanted: usize) -> usize {
    let cpus = std::thread::available_parallelism().map_or(1, |n| n.get());
    wanted.min(cpus / ENGINE_WRITE_PREP_CPU_DIVISOR).max(1)
}

/// The buffers of a replay. See "Memory" in the module documentation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Memory {
    pub read_buffers: usize,
    pub read_buffer_bytes: usize,
    pub write_buffers: usize,
    pub write_buffer_bytes: usize,
    pub prep_threads: usize,
}

impl Memory {
    /// For writing `writes` objects at once, the largest of `largest_write` bytes, and no reads.
    pub fn for_writes(writes: usize, largest_write: usize) -> Self {
        Self {
            prep_threads: prep_threads(writes),
            ..Self::new(1, 0, writes, 0, largest_write)
        }
    }

    /// For `engines` engines with `reads` reads and `writes` writes at once, and the largest
    /// objects read and written (0: none).
    pub fn new(
        engines: usize,
        reads: usize,
        writes: usize,
        largest_read: usize,
        largest_write: usize,
    ) -> Self {
        let class = |largest: usize| if largest == 0 { 0 } else { size_class(largest) };
        Self {
            read_buffers: if largest_read == 0 {
                0
            } else {
                engines * reads
            },
            read_buffer_bytes: class(largest_read),
            write_buffers: if largest_write == 0 {
                0
            } else {
                engines * (ENGINE_WRITE_PREP_AHEAD + writes)
            },
            write_buffer_bytes: class(largest_write),
            prep_threads: prep_threads(engines * ENGINE_WRITE_PREP_THREADS_PER_ENGINE),
        }
    }

    /// Bytes of all read buffers.
    pub fn read_bytes(&self) -> usize {
        self.read_buffers * self.read_buffer_bytes
    }

    /// Largest number of bytes of write buffers at once.
    pub fn write_bytes(&self) -> usize {
        self.write_buffers * self.write_buffer_bytes
    }
}

/// A page-aligned, zero-initialised allocation.
pub struct AlignedBuf {
    ptr: NonNull<u8>,
    cap: usize,
}

// SAFETY: AlignedBuf owns its allocation exclusively, like a Vec<u8>.
unsafe impl Send for AlignedBuf {}
// SAFETY: shared references only read the bytes.
unsafe impl Sync for AlignedBuf {}

impl AlignedBuf {
    fn new(cap: usize) -> Self {
        let layout = Layout::from_size_align(cap.max(1), ENGINE_BUFFER_ALIGN).expect("layout");
        // SAFETY: the layout has a non-zero size.
        let ptr = unsafe { alloc_zeroed(layout) };
        let ptr = NonNull::new(ptr).unwrap_or_else(|| std::alloc::handle_alloc_error(layout));
        Self { ptr, cap }
    }

    /// Capacity in bytes.
    pub fn capacity(&self) -> usize {
        self.cap
    }

    /// Address of the first byte.
    pub fn addr(&self) -> usize {
        self.ptr.as_ptr() as usize
    }

    /// Write to every page, so that the kernel provides the memory now and not during an operation.
    fn touch(&mut self) {
        for at in (0..self.cap).step_by(ENGINE_BUFFER_ALIGN) {
            // SAFETY: `at` is inside the allocation. Volatile, so that the write is not removed.
            unsafe { self.ptr.as_ptr().add(at).write_volatile(0) };
        }
    }

    fn slice(&self, len: usize) -> &[u8] {
        assert!(len <= self.cap);
        // SAFETY: the allocation has `cap` initialised bytes.
        unsafe { std::slice::from_raw_parts(self.ptr.as_ptr(), len) }
    }

    fn slice_mut(&mut self, len: usize) -> &mut [u8] {
        assert!(len <= self.cap);
        // SAFETY: as above, and `&mut self` is exclusive.
        unsafe { std::slice::from_raw_parts_mut(self.ptr.as_ptr(), len) }
    }
}

impl Drop for AlignedBuf {
    fn drop(&mut self) {
        let layout = Layout::from_size_align(self.cap.max(1), ENGINE_BUFFER_ALIGN).expect("layout");
        // SAFETY: allocated in `new` with this layout.
        unsafe { dealloc(self.ptr.as_ptr(), layout) }
    }
}

struct PoolInner {
    free: Mutex<Vec<AlignedBuf>>,
    idle_bytes: Mutex<usize>,
    max_idle_bytes: usize,
    allocated: AtomicU64,
    reused: AtomicU64,
}

/// A pool of reusable page-aligned buffers.
#[derive(Clone)]
pub struct BufferPool {
    inner: Arc<PoolInner>,
}

impl BufferPool {
    /// A pool that keeps at most `max_idle_bytes` of idle buffers.
    pub fn new(max_idle_bytes: usize) -> Self {
        Self {
            inner: Arc::new(PoolInner {
                free: Mutex::new(Vec::new()),
                idle_bytes: Mutex::new(0),
                max_idle_bytes,
                allocated: AtomicU64::new(0),
                reused: AtomicU64::new(0),
            }),
        }
    }

    /// A pool that holds `count` buffers of `bytes` bytes from the start, with every page touched, and
    /// never keeps more than that.
    pub fn with_buffers(count: usize, bytes: usize) -> Self {
        let class = size_class(bytes);
        let pool = Self::new(count * class);
        for _ in 0..count {
            let mut buf = AlignedBuf::new(class);
            buf.touch();
            pool.inner.allocated.fetch_add(1, Ordering::Relaxed);
            *pool
                .inner
                .idle_bytes
                .lock()
                .unwrap_or_else(|e| e.into_inner()) += class;
            pool.inner
                .free
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(buf);
        }
        pool
    }

    /// A buffer with `len` usable bytes: a reused one if a large enough one is idle.
    pub fn acquire(&self, len: usize) -> PooledBuf {
        let class = size_class(len);
        let found = {
            let mut free = self.inner.free.lock().unwrap_or_else(|e| e.into_inner());
            let best = free
                .iter()
                .enumerate()
                .filter(|(_, b)| b.cap >= len)
                .min_by_key(|(_, b)| b.cap)
                .map(|(i, _)| i);
            best.map(|i| free.swap_remove(i))
        };
        let buf = match found {
            Some(b) => {
                *self
                    .inner
                    .idle_bytes
                    .lock()
                    .unwrap_or_else(|e| e.into_inner()) -= b.cap;
                self.inner.reused.fetch_add(1, Ordering::Relaxed);
                b
            }
            None => {
                self.inner.allocated.fetch_add(1, Ordering::Relaxed);
                AlignedBuf::new(class)
            }
        };
        PooledBuf {
            buf: Some(buf),
            len,
            pool: Arc::clone(&self.inner),
            _budget: None,
        }
    }

    /// Buffers allocated so far.
    pub fn allocated(&self) -> u64 {
        self.inner.allocated.load(Ordering::Relaxed)
    }

    /// Times an idle buffer was reused.
    pub fn reused(&self) -> u64 {
        self.inner.reused.load(Ordering::Relaxed)
    }

    /// Bytes of idle buffers.
    pub fn idle_bytes(&self) -> usize {
        *self
            .inner
            .idle_bytes
            .lock()
            .unwrap_or_else(|e| e.into_inner())
    }
}

/// A buffer on loan from a pool; goes back to it when dropped.
pub struct PooledBuf {
    buf: Option<AlignedBuf>,
    len: usize,
    pool: Arc<PoolInner>,
    _budget: Option<BudgetGuard>,
}

impl PooledBuf {
    /// The usable bytes.
    pub fn as_mut_slice(&mut self) -> &mut [u8] {
        let len = self.len;
        self.buf.as_mut().expect("buffer").slice_mut(len)
    }

    /// Address of the first byte.
    pub fn addr(&self) -> usize {
        self.buf.as_ref().expect("buffer").addr()
    }

    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }
}

impl AsRef<[u8]> for PooledBuf {
    fn as_ref(&self) -> &[u8] {
        self.buf.as_ref().expect("buffer").slice(self.len)
    }
}

impl Drop for PooledBuf {
    fn drop(&mut self) {
        if let Some(buf) = self.buf.take() {
            let mut idle = self
                .pool
                .idle_bytes
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if *idle + buf.cap <= self.pool.max_idle_bytes {
                *idle += buf.cap;
                self.pool
                    .free
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push(buf);
            }
        }
    }
}

// ---------------------------------------------------------------------------------------
// Byte budget
// ---------------------------------------------------------------------------------------

struct Budget {
    used: Mutex<usize>,
    released: Condvar,
    limit: usize,
}

struct BudgetGuard {
    budget: Arc<Budget>,
    bytes: usize,
}

impl Drop for BudgetGuard {
    fn drop(&mut self) {
        *self.budget.used.lock().unwrap_or_else(|e| e.into_inner()) -= self.bytes;
        self.budget.released.notify_all();
    }
}

impl Budget {
    /// Wait until `bytes` fit (or nothing is in use), then take them.
    fn take(self: &Arc<Self>, bytes: usize) -> BudgetGuard {
        let mut used = self.used.lock().unwrap_or_else(|e| e.into_inner());
        while *used != 0 && *used + bytes > self.limit {
            used = self.released.wait(used).unwrap_or_else(|e| e.into_inner());
        }
        *used += bytes;
        BudgetGuard {
            budget: Arc::clone(self),
            bytes,
        }
    }
}

// ---------------------------------------------------------------------------------------
// Generated data
// ---------------------------------------------------------------------------------------

/// Fill `buf` whole, from its first byte, with data from `seed` (the same seed gives the same
/// data). Every byte is written. One thread does it: the buffers are what is filled in parallel, and
/// a generator with a thread for every CPU would take the CPUs from the operations under way.
pub fn fill_buffer(buf: &mut [u8], seed: u64) -> Result<()> {
    if buf.is_empty() {
        return Ok(());
    }
    let mut generator = DataGenerator::new(GeneratorConfig {
        size: buf.len(),
        dedup_factor: 1,
        compress_factor: 1,
        numa_mode: NumaMode::Disabled,
        max_threads: Some(1),
        numa_node: None,
        block_size: None,
        seed: Some(seed),
    });
    let written = generator.fill_chunk(buf);
    if written != buf.len() {
        return Err(anyhow!(
            "the data generator wrote {written} of {} bytes",
            buf.len()
        ));
    }
    Ok(())
}

struct Job {
    len: usize,
    seed: u64,
    reply: tokio::sync::oneshot::Sender<Result<Bytes>>,
}

/// Prepares write data in background threads. See the module documentation.
pub struct WritePrep {
    pool: BufferPool,
    budget: Arc<Budget>,
    tx: Mutex<Option<std::sync::mpsc::Sender<Job>>>,
    threads: Mutex<Vec<std::thread::JoinHandle<()>>>,
    next_seed: AtomicU64,
}

/// A write's data being prepared.
pub type Prepared = tokio::sync::oneshot::Receiver<Result<Bytes>>;

impl WritePrep {
    /// Start the preparation threads for a replay with this memory.
    pub fn for_memory(memory: &Memory) -> Arc<Self> {
        Self::with_limits(
            memory.prep_threads,
            memory.write_bytes(),
            memory.write_bytes(),
        )
    }

    /// Start `threads` threads; at most `budget_bytes` of write buffers exist at once and at
    /// most `max_idle_bytes` are kept idle for reuse.
    pub fn with_limits(threads: usize, budget_bytes: usize, max_idle_bytes: usize) -> Arc<Self> {
        let (tx, rx) = std::sync::mpsc::channel::<Job>();
        let rx = Arc::new(Mutex::new(rx));
        // Mix the clock into the seeds so that two runs do not write the same data.
        let base = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos() as u64);
        let this = Arc::new(Self {
            pool: BufferPool::new(max_idle_bytes),
            budget: Arc::new(Budget {
                used: Mutex::new(0),
                released: Condvar::new(),
                limit: budget_bytes,
            }),
            tx: Mutex::new(Some(tx)),
            threads: Mutex::new(Vec::new()),
            next_seed: AtomicU64::new(base | 1),
        });
        let mut handles = Vec::new();
        for n in 0..threads.max(1) {
            let rx = Arc::clone(&rx);
            let pool = this.pool.clone();
            let budget = Arc::clone(&this.budget);
            handles.push(
                std::thread::Builder::new()
                    .name(format!("sai3-write-prep-{n}"))
                    .spawn(move || loop {
                        let job = match rx.lock().unwrap_or_else(|e| e.into_inner()).recv() {
                            Ok(j) => j,
                            Err(_) => return,
                        };
                        let guard = budget.take(size_class(job.len));
                        let mut buf = pool.acquire(job.len);
                        buf._budget = Some(guard);
                        let result = fill_buffer(buf.as_mut_slice(), job.seed)
                            .map(|()| Bytes::from_owner(buf));
                        let _ = job.reply.send(result);
                    })
                    .expect("cannot start a write preparation thread"),
            );
        }
        *this.threads.lock().unwrap_or_else(|e| e.into_inner()) = handles;
        this
    }

    /// Ask for `len` bytes of fresh data; the answer arrives on the returned receiver.
    pub fn request(&self, len: usize) -> Prepared {
        let (reply, rx) = tokio::sync::oneshot::channel();
        // Seeds are spread with an odd multiplier so that nearby seeds are unrelated.
        let seed = self
            .next_seed
            .fetch_add(1, Ordering::Relaxed)
            .wrapping_mul(0x9E37_79B9_7F4A_7C15);
        let sent = self
            .tx
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .map(|tx| tx.send(Job { len, seed, reply }));
        if !matches!(sent, Some(Ok(()))) {
            // the service is shut down: the receiver sees a closed channel
        }
        rx
    }

    /// The pool the buffers come from (for tests and diagnostics).
    pub fn pool(&self) -> &BufferPool {
        &self.pool
    }

    /// Stop the threads (after the jobs already queued).
    pub fn shutdown(&self) {
        self.tx.lock().unwrap_or_else(|e| e.into_inner()).take();
        for h in self
            .threads
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .drain(..)
        {
            let _ = h.join();
        }
    }
}

impl Drop for WritePrep {
    fn drop(&mut self) {
        self.shutdown();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Sizes around the generator's block size and thread thresholds.
    fn sizes() -> Vec<usize> {
        let mb = 1024 * 1024;
        vec![
            1,
            100,
            4096,
            mb - 1,
            mb,
            mb + 1,
            3 * mb + 12_345,
            8 * mb,
            9 * mb + 7,
            33 * mb + 1,
        ]
    }

    /// A byte the generator did not write keeps the value the buffer had. Fill the same seed into
    /// buffers that start as all 0x00 and all 0xFF: any position where the two differ was not
    /// written.
    #[test]
    fn every_byte_of_a_filled_buffer_is_written() {
        for len in sizes() {
            let mut a = vec![0x00u8; len];
            let mut b = vec![0xFFu8; len];
            fill_buffer(&mut a, 42).unwrap();
            fill_buffer(&mut b, 42).unwrap();
            let unwritten = a.iter().zip(&b).filter(|(x, y)| x != y).count();
            assert_eq!(unwritten, 0, "{unwritten} of {len} bytes left unwritten");
        }
    }

    #[test]
    fn different_seeds_give_different_data_and_the_same_seed_the_same() {
        let mut a = vec![0u8; 3 << 20];
        let mut b = vec![0u8; 3 << 20];
        let mut c = vec![0u8; 3 << 20];
        fill_buffer(&mut a, 1).unwrap();
        fill_buffer(&mut b, 2).unwrap();
        fill_buffer(&mut c, 1).unwrap();
        assert_ne!(a, b);
        assert_eq!(a, c);
        // no large part is equal either
        let same = a.iter().zip(&b).filter(|(x, y)| x == y).count();
        assert!(same < a.len() / 100, "{same} equal bytes");
    }

    #[test]
    fn buffers_are_page_aligned_and_reused() {
        let pool = BufferPool::new(1 << 30);
        let first = pool.acquire(10_000);
        let addr = first.addr();
        assert_eq!(addr % ENGINE_BUFFER_ALIGN, 0);
        drop(first);
        // a smaller request reuses the idle buffer
        let second = pool.acquire(5_000);
        assert_eq!(second.addr(), addr);
        assert_eq!(pool.allocated(), 1);
        assert_eq!(pool.reused(), 1);
        // while one is in use, another request allocates
        let third = pool.acquire(5_000);
        assert_ne!(third.addr(), addr);
        assert_eq!(third.addr() % ENGINE_BUFFER_ALIGN, 0);
        assert_eq!(pool.allocated(), 2);
    }

    #[test]
    fn the_pool_keeps_idle_buffers_only_up_to_its_limit() {
        let pool = BufferPool::new(8192);
        let a = pool.acquire(4096);
        let b = pool.acquire(4096);
        let c = pool.acquire(4096);
        drop((a, b, c));
        assert_eq!(pool.idle_bytes(), 8192);
    }

    fn runtime() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap()
    }

    #[test]
    fn prepared_writes_have_their_size_are_aligned_differ_and_return_their_buffer() {
        let prep = WritePrep::with_limits(2, 64 << 20, 64 << 20);
        let rt = runtime();
        let (a, b) = rt.block_on(async {
            let a = prep.request(1_000_000);
            let b = prep.request(1_000_000);
            (a.await.unwrap().unwrap(), b.await.unwrap().unwrap())
        });
        assert_eq!(a.len(), 1_000_000);
        assert_eq!(
            a.as_ptr() as usize % ENGINE_BUFFER_ALIGN,
            0,
            "no copy: still aligned"
        );
        assert_ne!(a, b, "different writes get different data");
        let addresses = [a.as_ptr() as usize, b.as_ptr() as usize];
        drop(a);
        drop(b);
        // the buffer came back and is reused
        let c = rt.block_on(async { prep.request(900_000).await.unwrap().unwrap() });
        assert_eq!(prep.pool().allocated(), 2);
        assert_eq!(prep.pool().reused(), 1);
        assert!(addresses.contains(&(c.as_ptr() as usize)));
    }

    /// All engines can hold all the buffers they may have, and no request waits for another engine.
    #[test]
    fn the_write_budget_holds_the_buffers_of_every_engine() {
        for engines in [1, 9, 40] {
            let m = Memory::new(engines, 4, 2, 5000, 5000);
            assert_eq!(m.write_buffer_bytes, 8192);
            assert_eq!(m.write_buffers, engines * (ENGINE_WRITE_PREP_AHEAD + 2));
            let prep = WritePrep::for_memory(&m);
            let rt = runtime();
            let held: Vec<Bytes> = rt.block_on(async {
                let mut v = Vec::new();
                for _ in 0..m.write_buffers {
                    v.push(prep.request(5000));
                }
                let mut held = Vec::new();
                for r in v {
                    let got = tokio::time::timeout(std::time::Duration::from_secs(20), r).await;
                    held.push(got.expect("a request waited for memory").unwrap().unwrap());
                }
                held
            });
            assert_eq!(held.len(), m.write_buffers);
        }
    }

    /// Read buffers exist before the first read, and using all of them at once again and again
    /// allocates nothing more.
    #[test]
    fn read_buffers_are_allocated_before_and_never_again() {
        let m = Memory::new(12, 4, 4, 5000, 0);
        assert_eq!((m.read_buffers, m.read_bytes()), (48, 48 * 8192));
        assert_eq!(m.write_bytes(), 0);
        let pool = BufferPool::with_buffers(m.read_buffers, m.read_buffer_bytes);
        assert_eq!(pool.allocated(), 48);
        assert_eq!(pool.idle_bytes(), 48 * 8192);
        for _ in 0..3 {
            let all: Vec<PooledBuf> = (0..48).map(|_| pool.acquire(5000)).collect();
            assert!(all.iter().all(|b| b.addr() % ENGINE_BUFFER_ALIGN == 0));
        }
        assert_eq!(pool.allocated(), 48);
        assert_eq!(pool.reused(), 3 * 48);
    }

    /// With a budget of one buffer, a second request waits until the first is dropped.
    #[test]
    fn the_write_buffer_budget_bounds_memory() {
        let prep = WritePrep::with_limits(2, 1 << 20, 1 << 20);
        let rt = runtime();
        let first = rt.block_on(async { prep.request(1 << 20).await.unwrap().unwrap() });
        let mut second = prep.request(1 << 20);
        std::thread::sleep(std::time::Duration::from_millis(200));
        assert!(
            second.try_recv().is_err(),
            "the second buffer exceeds the budget"
        );
        drop(first);
        let got = rt.block_on(async { second.await.unwrap().unwrap() });
        assert_eq!(got.len(), 1 << 20);
        assert_eq!(prep.pool().allocated(), 1, "the first buffer was reused");
    }
}
