//! Data buffers of engine replay.
//!
//! * [`BufferPool`]: reusable page-aligned buffers, for reads (`ObjectStore::get_into` fills a
//!   buffer of exactly the object's size) and for write data.
//! * [`WritePrep`]: one pool of threads for all engines that fills write buffers before the writes are due. A
//!   prepared buffer goes to `put()` as `Bytes` without a copy ([`Bytes::from_owner`] with an owner that gives the
//!   buffer back when the last reference is dropped).
//!
//! # Writes come in bursts
//!
//! An engine stores what it has computed in one go: dozens of writes that are due within milliseconds, then nothing for
//! a while. Memory bandwidth alone does not fill buffers as fast as that, so each engine has a whole burst of them ready
//! (`--writes-ahead`), all filled before the clock starts, and they are filled again between the bursts. All engines
//! share the threads, and the write that is due first is served first. [`writes_needed_ahead`] works out from the trace how
//! many an engine needs.
//!
//! # Memory
//!
//! Both bounds grow with the number of engines, so that one engine never waits for a buffer that
//! another one holds. [`Memory`] computes them.
//!
//! * Reads: `engines x reads-per-engine` buffers of the largest object read (rounded up to a power
//!   of two). All are allocated, and every page touched, before the clock starts
//!   ([`BufferPool::with_buffers`]), so no read pays for fresh memory.
//! * Writes: a buffer is being filled, filled and waiting, or being written. There are
//!   `engines x (writes-ahead + writes-per-engine)` buffers of the largest object written.
//!
//! # Generated data
//!
//! Each buffer is overwritten whole for every write, with random bytes of its own seed (`dgen_data::fill_random`): nothing
//! of an earlier write is left in it, so storage that finds equal or similar data gains nothing. It is not zeroed in
//! between. One thread makes one buffer, alone: threads that share a buffer spend far more time on finding each other
//! than on the data, and those that have nothing to do here sleep.

use crate::constants::{
    BUFFER_SIZE_STEPS, ENGINE_BUFFER_ALIGN, ENGINE_FREE_MEMORY_MARGIN_BYTES,
    ENGINE_REFILL_SLOWDOWN, ENGINE_WRITE_PREP_CPU_DIVISOR, ENGINE_WRITE_PREP_MAX_THREADS,
};
use anyhow::{anyhow, bail, Result};
use bytes::Bytes;
use std::alloc::{alloc_zeroed, dealloc, Layout};
use std::collections::{BTreeMap, HashMap};
use std::ptr::NonNull;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};

/// Capacity of the buffer for an object of `len` bytes.
fn size_class(len: usize) -> usize {
    let len = len.max(ENGINE_BUFFER_ALIGN);
    let step = (len.next_power_of_two() / BUFFER_SIZE_STEPS).max(ENGINE_BUFFER_ALIGN);
    len.next_multiple_of(step)
}

/// Threads that generate write data, for all engines together: as many as `DGEN_THREADS` says, or a share of the CPUs. More
/// than ENGINE_WRITE_PREP_MAX_THREADS add nothing on a large machine, because the memory is the limit by then.
pub fn generator_threads() -> usize {
    let cpus = std::thread::available_parallelism().map_or(1, |n| n.get());
    let asked = std::env::var("DGEN_THREADS").ok();
    threads_for(cpus, asked.as_deref())
}

fn threads_for(cpus: usize, asked: Option<&str>) -> usize {
    match asked.and_then(|v| v.trim().parse().ok()) {
        Some(n) if n > 0 => n,
        _ => (cpus / ENGINE_WRITE_PREP_CPU_DIVISOR).clamp(1, ENGINE_WRITE_PREP_MAX_THREADS),
    }
}

/// The buffers of a replay. See "Memory" in the module documentation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Memory {
    pub read_buffers: usize,
    pub read_buffer_bytes: usize,
    pub write_buffers: usize,
    pub write_buffer_bytes: usize,
}

impl Memory {
    /// For writing `writes` objects at once, the largest of `largest_write` bytes, and no reads.
    pub fn for_writes(writes: usize, largest_write: usize) -> Self {
        Self::new(1, 0, writes, writes, 0, largest_write)
    }

    /// For `engines` engines with `reads` reads and `writes` writes at once and the data of `ahead` writes prepared, and the
    /// largest objects read and written (0: none).
    pub fn new(
        engines: usize,
        reads: usize,
        writes: usize,
        ahead: usize,
        largest_read: usize,
        largest_write: usize,
    ) -> Self {
        let class = |largest: usize| if largest == 0 { 0 } else { size_class(largest) };
        let count = |n: usize, largest: usize| if largest == 0 { 0 } else { engines * n };
        Self {
            read_buffers: count(reads, largest_read),
            read_buffer_bytes: class(largest_read),
            write_buffers: count(ahead + writes, largest_write),
            write_buffer_bytes: class(largest_write),
        }
    }

    /// Bytes of all read buffers.
    pub fn read_bytes(&self) -> usize {
        self.read_buffers.saturating_mul(self.read_buffer_bytes)
    }

    /// Bytes of all write buffers.
    pub fn write_bytes(&self) -> usize {
        self.write_buffers.saturating_mul(self.write_buffer_bytes)
    }

    /// An error if the buffers do not fit in `available` bytes of free memory. They are used all the time, so a machine that
    /// swaps would measure its own swapping.
    pub fn check_fits(&self, available: u64) -> Result<()> {
        let gib = |b: u64| b as f64 / (1u64 << 30) as f64;
        let needed = (self.read_bytes() as u64).saturating_add(self.write_bytes() as u64);
        if needed.saturating_add(ENGINE_FREE_MEMORY_MARGIN_BYTES) > available {
            bail!(
                "the buffers need {:.1} GiB ({:.1} for reads, {:.1} for writes) and {:.1} GiB to spare, but only {:.1} GiB of memory are free: use fewer engines, or prepare the data of fewer writes ahead (--writes-ahead)",
                gib(needed),
                gib(self.read_bytes() as u64),
                gib(self.write_bytes() as u64),
                gib(ENGINE_FREE_MEMORY_MARGIN_BYTES),
                gib(available)
            );
        }
        Ok(())
    }
}

/// Memory that can be used without swapping, if the system says so.
pub fn free_memory() -> Option<u64> {
    let text = std::fs::read_to_string("/proc/meminfo").ok()?;
    let line = text.lines().find(|l| l.starts_with("MemAvailable:"))?;
    let kib: u64 = line.split_whitespace().nth(1)?.parse().ok()?;
    Some(kib * 1024)
}

/// How many writes an engine must have ready so that none waits, for writes recorded at `times` (ns, in order).
///
/// Every write takes one buffer, and the engine's share of the threads fills one every `refill_ns`. The answer is the largest
/// number of buffers that are missing at any time.
pub fn writes_needed_ahead(times: impl Iterator<Item = i64>, refill_ns: f64) -> usize {
    let mut missing = 0f64;
    let mut most = 0f64;
    let mut last = None;
    for t in times {
        let passed = last.map_or(0, |l| t - l) as f64;
        last = Some(t);
        missing = (missing - passed / refill_ns.max(1.0)).max(0.0) + 1.0;
        most = most.max(missing);
    }
    most.ceil() as usize
}

/// Time in which an engine's share of the threads fills one buffer, judged by the first filling of all buffers: `buffers` of them in
/// `took`. More threads do not help beyond what the memory can take, so this is measured and not worked out from their number.
pub fn refill_ns(took: std::time::Duration, buffers: usize, engines: usize) -> f64 {
    took.as_nanos() as f64 / buffers.max(1) as f64 * engines as f64 * ENGINE_REFILL_SLOWDOWN
}

/// The NUMA node of the CPU that runs this thread; 0 where the system does not say.
fn current_node() -> u32 {
    #[cfg(target_os = "linux")]
    {
        let mut node: libc::c_uint = 0;
        let nothing = std::ptr::null_mut::<libc::c_uint>();
        // SAFETY: the kernel writes the node to a c_uint of ours, and nothing where the pointer is null.
        if unsafe { libc::syscall(libc::SYS_getcpu, nothing, &mut node, nothing) } == 0 {
            return node;
        }
    }
    0
}

/// A page-aligned, zero-initialised allocation.
pub struct AlignedBuf {
    ptr: NonNull<u8>,
    cap: usize,
    /// NUMA node of the thread that made it. New memory comes from there, since that thread is the first to use it (memory that
    /// the allocator had before may be elsewhere). A wrong node costs a little speed, nothing else.
    node: u32,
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
        Self {
            ptr,
            cap,
            node: current_node(),
        }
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
            // The smallest that is large enough; of those one near this thread; of those the one used last.
            let node = current_node();
            let best = free
                .iter()
                .enumerate()
                .rev()
                .filter(|(_, b)| b.cap >= len)
                .min_by_key(|(_, b)| (b.cap, b.node != node))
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
        }
    }

    /// Free the idle buffers.
    pub fn drop_idle(&self) {
        // In the order in which a returning buffer takes the locks.
        let mut idle = self
            .inner
            .idle_bytes
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut free = self.inner.free.lock().unwrap_or_else(|e| e.into_inner());
        // Not simply 0: a buffer that is being taken has left `free` but is still counted.
        *idle -= free.drain(..).map(|b| b.cap).sum::<usize>();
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
// Generated data
// ---------------------------------------------------------------------------------------

/// Overwrite `buf` whole with random bytes of `seed` (the same seed gives the same bytes), on the calling thread.
pub fn fill_buffer(buf: &mut [u8], seed: u64) -> Result<()> {
    dgen_data::fill_random(buf, seed);
    Ok(())
}

/// Fills a buffer from a seed. [`fill_buffer`], or something slower in tests.
pub type Fill = dyn Fn(&mut [u8], u64) -> Result<()> + Send + Sync;

struct Job {
    len: usize,
    seed: u64,
    reply: tokio::sync::oneshot::Sender<Result<Bytes>>,
}

struct PrepState {
    /// By the time at which the data is needed, then in order of asking
    jobs: BTreeMap<(i64, u64), Job>,
    /// The time under which a job that has not begun is filed
    due_of: HashMap<u64, i64>,
    free: Vec<AlignedBuf>,
    allocated: usize,
    /// Jobs being filled now
    active: usize,
    next_id: u64,
    shutdown: bool,
    /// Why data could not be generated, the first time
    failed: Option<String>,
}

struct PrepInner {
    state: Mutex<PrepState>,
    /// A job or a buffer has come
    work: Condvar,
    /// A job is done
    done: Condvar,
    buffers: usize,
    buffer_bytes: usize,
}

impl PrepInner {
    fn lock(&self) -> std::sync::MutexGuard<'_, PrepState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// A filled buffer on its way to the store; comes back when the store has let go of it.
struct WriteBuf {
    buf: Option<AlignedBuf>,
    len: usize,
    home: Arc<PrepInner>,
}

impl AsRef<[u8]> for WriteBuf {
    fn as_ref(&self) -> &[u8] {
        self.buf.as_ref().expect("buffer").slice(self.len)
    }
}

impl Drop for WriteBuf {
    fn drop(&mut self) {
        if let Some(buf) = self.buf.take() {
            self.home.lock().free.push(buf);
            self.home.work.notify_one();
        }
    }
}

/// Prepares write data in background threads, for all engines together. See the module documentation.
pub struct WritePrep {
    inner: Arc<PrepInner>,
    threads: Mutex<Vec<std::thread::JoinHandle<()>>>,
    next_seed: AtomicU64,
}

/// A write's data being prepared.
pub struct Prepared {
    id: u64,
    data: tokio::sync::oneshot::Receiver<Result<Bytes>>,
}

impl Prepared {
    /// The data, when it is ready.
    pub async fn data(self) -> Result<Bytes> {
        self.data
            .await
            .map_err(|_| anyhow!("write data was not prepared"))?
    }
}

impl WritePrep {
    /// Start the preparation for a replay with this memory.
    pub fn for_memory(memory: &Memory) -> Arc<Self> {
        Self::start(
            generator_threads(),
            memory.write_buffers,
            memory.write_buffer_bytes,
            Arc::new(fill_buffer),
        )
    }

    /// With `at_once` threads, each filling one buffer at a time, out of `buffers` of `buffer_bytes` bytes.
    pub fn start(
        at_once: usize,
        buffers: usize,
        buffer_bytes: usize,
        fill: Arc<Fill>,
    ) -> Arc<Self> {
        let inner = Arc::new(PrepInner {
            state: Mutex::new(PrepState {
                jobs: BTreeMap::new(),
                due_of: HashMap::new(),
                free: Vec::new(),
                allocated: 0,
                active: 0,
                next_id: 0,
                shutdown: false,
                failed: None,
            }),
            work: Condvar::new(),
            done: Condvar::new(),
            buffers: buffers.max(1),
            buffer_bytes: size_class(buffer_bytes),
        });
        // Random, so that no two runs and no two hosts write the same data.
        let base = rand::random::<u64>();
        let threads = (0..at_once.max(1))
            .map(|n| {
                let inner = Arc::clone(&inner);
                let fill = Arc::clone(&fill);
                std::thread::Builder::new()
                    .name(format!("sai3-write-prep-{n}"))
                    .spawn(move || prepare(&inner, fill.as_ref()))
                    .expect("cannot start a write preparation thread")
            })
            .collect();
        Arc::new(Self {
            inner,
            threads: Mutex::new(threads),
            next_seed: AtomicU64::new(base),
        })
    }

    /// Ask for `len` bytes of fresh data, needed at `due` (ns since the start of the replay; an estimate will do).
    pub fn request(&self, len: usize, due: i64) -> Prepared {
        let (reply, data) = tokio::sync::oneshot::channel();
        let seed = self.next_seed.fetch_add(1, Ordering::Relaxed);
        let mut s = self.inner.lock();
        let id = s.next_id;
        s.next_id += 1;
        if len > self.inner.buffer_bytes {
            let _ = reply.send(Err(anyhow!(
                "a write of {len} bytes is larger than expected"
            )));
        } else if !s.shutdown {
            s.jobs.insert((due, id), Job { len, seed, reply });
            s.due_of.insert(id, due);
            self.inner.work.notify_one();
        }
        Prepared { id, data }
    }

    /// The data is needed at `due` after all, or now: serve it in that order if it is not being filled yet.
    pub fn needed_at(&self, prepared: &Prepared, due: i64) {
        let mut s = self.inner.lock();
        let Some(filed) = s.due_of.get(&prepared.id).copied() else {
            return;
        };
        if filed != due {
            let job = s.jobs.remove(&(filed, prepared.id)).expect("a filed job");
            s.jobs.insert((due, prepared.id), job);
            s.due_of.insert(prepared.id, due);
        }
    }

    /// Wait until everything asked for so far is ready. An error if any data could not be generated.
    pub fn wait_until_ready(&self) -> Result<()> {
        let mut s = self.inner.lock();
        while s.active > 0 || (!s.jobs.is_empty() && !s.shutdown) {
            s = self.inner.done.wait(s).unwrap_or_else(|e| e.into_inner());
        }
        match &s.failed {
            Some(why) => bail!("write data could not be generated: {why}"),
            None => Ok(()),
        }
    }

    /// Requests that are not being filled yet (for tests and diagnostics).
    pub fn waiting(&self) -> usize {
        self.inner.lock().jobs.len()
    }

    /// Buffers allocated so far (for tests and diagnostics).
    pub fn allocated(&self) -> usize {
        self.inner.lock().allocated
    }

    /// Stop the threads. What has not been filled yet is not filled any more.
    pub fn shutdown(&self) {
        {
            let mut s = self.inner.lock();
            s.shutdown = true;
            s.jobs.clear();
            s.due_of.clear();
        }
        self.inner.work.notify_all();
        self.inner.done.notify_all();
        let threads = std::mem::take(&mut *self.threads.lock().unwrap_or_else(|e| e.into_inner()));
        for h in threads {
            let _ = h.join();
        }
    }
}

impl Drop for WritePrep {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// One preparation thread: again and again the job that is needed first, in a free buffer.
fn prepare(inner: &Arc<PrepInner>, fill: &Fill) {
    loop {
        let (job, old) = {
            let mut s = inner.lock();
            loop {
                if s.shutdown {
                    return;
                }
                if !s.jobs.is_empty() && (!s.free.is_empty() || s.allocated < inner.buffers) {
                    break;
                }
                s = inner.work.wait(s).unwrap_or_else(|e| e.into_inner());
            }
            let ((_, id), job) = s.jobs.pop_first().expect("checked non-empty");
            s.due_of.remove(&id);
            s.active += 1;
            let old = s.free.pop();
            s.allocated += usize::from(old.is_none());
            (job, old)
        };
        let buf = old.unwrap_or_else(|| AlignedBuf::new(inner.buffer_bytes));
        let mut owner = WriteBuf {
            buf: Some(buf),
            len: job.len,
            home: Arc::clone(inner),
        };
        let slice = owner.buf.as_mut().expect("buffer").slice_mut(job.len);
        // A panic must not end this thread with the job counted as under way: everyone would wait for it for ever. The buffer is
        // filled anew for its next write, so it does not matter in which state this leaves it.
        let filled =
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| fill(slice, job.seed)))
                .unwrap_or_else(|_| Err(anyhow!("the data generator crashed")));
        let failure = filled.as_ref().err().map(|e| format!("{e:#}"));
        // If nobody waits any more, the data is dropped here, and the buffer goes back.
        let _ = job.reply.send(filled.map(|()| Bytes::from_owner(owner)));
        let mut s = inner.lock();
        s.active -= 1;
        s.failed = s.failed.take().or(failure);
        drop(s);
        inner.done.notify_all();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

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
    fn little_of_a_buffer_is_unused_and_the_usual_sizes_fit_exactly() {
        for power in [4096, 1 << 20, 4 << 20, 32 << 20] {
            assert_eq!(size_class(power), power);
        }
        for len in [1, 4097, 5_000_000, 65 << 20, 9 << 30] {
            let class = size_class(len);
            assert!(class >= len && class.is_multiple_of(ENGINE_BUFFER_ALIGN));
            assert!(
                class <= len + len / 4 + ENGINE_BUFFER_ALIGN,
                "{len}: {class}"
            );
        }
    }

    #[test]
    fn the_number_of_generator_threads_suits_machines_of_any_size() {
        for (cpus, threads) in [(1, 1), (2, 1), (8, 4), (64, 32), (576, 32)] {
            assert_eq!(threads_for(cpus, None), threads, "{cpus} CPUs");
        }
        assert_eq!(threads_for(576, Some("100")), 100);
        for nonsense in ["0", "", "many"] {
            assert_eq!(threads_for(8, Some(nonsense)), 4, "{nonsense:?}");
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
        let in_use = pool.acquire(4096);
        pool.drop_idle();
        assert_eq!(pool.idle_bytes(), 0);
        drop(in_use);
        assert_eq!(pool.idle_bytes(), 4096);
    }

    fn runtime() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap()
    }

    fn data(p: Prepared) -> Bytes {
        runtime()
            .block_on(async { tokio::time::timeout(Duration::from_secs(20), p.data()).await })
            .expect("the data never came")
            .unwrap()
    }

    /// Is the data there now, without any waiting?
    fn is_ready(p: &mut Prepared) -> bool {
        !matches!(
            p.data.try_recv(),
            Err(tokio::sync::oneshot::error::TryRecvError::Empty)
        )
    }

    #[test]
    fn prepared_writes_have_their_size_are_aligned_and_reuse_buffers_but_never_their_content() {
        let prep = WritePrep::start(2, 2, 3 << 20, Arc::new(fill_buffer));
        let (a, b) = (
            data(prep.request(3_000_000, 0)),
            data(prep.request(3_000_000, 0)),
        );
        assert_eq!((a.len(), b.len()), (3_000_000, 3_000_000));
        for x in [&a, &b] {
            assert_eq!(
                x.as_ptr() as usize % ENGINE_BUFFER_ALIGN,
                0,
                "no copy: still aligned"
            );
        }
        assert_ne!(a, b, "different writes get different data");
        let before = [a.to_vec(), b.to_vec()];
        let at = [a.as_ptr() as usize, b.as_ptr() as usize];
        drop((a, b));
        // The buffers came back and are used again, for data that has nothing to do with what was in them: random bytes are equal
        // in one place of 256.
        let c = data(prep.request(3_000_000, 0));
        assert_eq!(prep.allocated(), 2);
        assert!(at.contains(&(c.as_ptr() as usize)));
        for old in &before {
            let same = c.iter().zip(old).filter(|(x, y)| x == y).count();
            assert!(
                same < c.len() / 100,
                "{same} bytes are those of an earlier write"
            );
        }
    }

    /// A generator that needs 5 ms for each buffer, and a burst of 64 writes at one moment: all were ready before it.
    #[test]
    fn a_whole_burst_is_ready_even_with_a_slow_generator() {
        let slow = |b: &mut [u8], seed: u64| {
            std::thread::sleep(Duration::from_millis(5));
            b.fill(seed as u8);
            Ok(())
        };
        let m = Memory::new(1, 0, 4, 64, 0, 4096);
        assert_eq!(m.write_buffers, 68);
        let prep = WritePrep::start(2, m.write_buffers, m.write_buffer_bytes, Arc::new(slow));
        for _burst in 0..2 {
            let mut burst: Vec<Prepared> = (0..64).map(|i| prep.request(4096, i)).collect();
            prep.wait_until_ready().unwrap();
            let ready = burst
                .iter_mut()
                .filter_map(|p| is_ready(p).then_some(()))
                .count();
            assert_eq!(ready, 64);
        }
    }

    /// The order in which `jobs` (due, length) are filled by one thread that is kept busy until all have been asked for.
    fn order_of(jobs: &[(i64, usize)], then: impl Fn(&WritePrep, &[Prepared])) -> Vec<usize> {
        let order = Arc::new(Mutex::new(Vec::new()));
        let gate = Arc::new(Mutex::new(()));
        let closed = gate.lock().unwrap();
        let (o, g) = (Arc::clone(&order), Arc::clone(&gate));
        let fill = move |b: &mut [u8], _: u64| {
            drop(g.lock().unwrap());
            o.lock().unwrap().push(b.len());
            Ok(())
        };
        let prep = WritePrep::start(1, jobs.len() + 1, 4096, Arc::new(fill));
        let first = prep.request(1, i64::MIN);
        while prep.waiting() > 0 {
            std::thread::yield_now(); // until the thread has begun with it
        }
        let asked: Vec<Prepared> = jobs
            .iter()
            .map(|(due, len)| prep.request(*len, *due))
            .collect();
        then(&prep, &asked);
        drop(closed);
        prep.wait_until_ready().unwrap();
        drop((first, asked));
        let order = order.lock().unwrap()[1..].to_vec();
        order
    }

    /// Forty engines ask, each for its next writes, in the order of the engines. They are served in the order of need.
    #[test]
    fn the_write_that_is_due_first_is_served_first_whichever_engine_it_belongs_to() {
        let mut jobs = Vec::new();
        for engine in 0..40i64 {
            for k in 0..3i64 {
                let due = k * 1000 + (engine * 17) % 40;
                jobs.push((due, 10 + jobs.len()));
            }
        }
        let mut expected = jobs.clone();
        expected.sort();
        let expected: Vec<usize> = expected.iter().map(|j| j.1).collect();
        assert_eq!(order_of(&jobs, |_, _| {}), expected);
    }

    #[test]
    fn a_write_that_is_needed_sooner_than_thought_moves_up() {
        let jobs = [(10, 100), (20, 200), (30, 300)];
        assert_eq!(
            order_of(&jobs, |p, a| p.needed_at(&a[2], 0)),
            vec![300, 100, 200]
        );
        assert_eq!(
            order_of(&jobs, |p, a| p.needed_at(&a[0], 25)),
            vec![200, 100, 300]
        );
    }

    /// The buffers are enough for every engine to hold all it may hold, and there are no more than that.
    #[test]
    fn there_are_buffers_for_every_engine_and_no_more() {
        for engines in [1, 9, 40] {
            let m = Memory::new(engines, 4, 2, 8, 5000, 5000);
            assert_eq!(m.write_buffer_bytes, 8192);
            assert_eq!(m.write_buffers, engines * (8 + 2));
            let prep = WritePrep::for_memory(&m);
            let held: Vec<Bytes> = (0..m.write_buffers)
                .map(|_| data(prep.request(5000, 0)))
                .collect();
            assert_eq!(prep.allocated(), m.write_buffers);
            let mut more = prep.request(5000, 0);
            std::thread::sleep(Duration::from_millis(50));
            assert!(!is_ready(&mut more), "one more than there are buffers");
            drop(held);
            assert_eq!(data(more).len(), 5000);
            assert_eq!(prep.allocated(), m.write_buffers);
        }
    }

    /// Read buffers exist before the first read, and using all of them at once again and again
    /// allocates nothing more.
    #[test]
    fn read_buffers_are_allocated_before_and_never_again() {
        let m = Memory::new(12, 4, 4, 8, 5000, 0);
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

    #[test]
    fn a_replay_whose_buffers_do_not_fit_is_refused_with_what_to_do() {
        const GIB: u64 = 1 << 30;
        // 128 engines with 4 reads, 4 writes and 64 writes ahead of 32 MiB: 16 GiB and 272 GiB.
        let m = Memory::new(128, 4, 4, 64, 32 << 20, 32 << 20);
        assert_eq!(
            (m.read_bytes() as u64, m.write_bytes() as u64),
            (16 * GIB, 272 * GIB)
        );
        let needed = 288 * GIB + ENGINE_FREE_MEMORY_MARGIN_BYTES;
        assert!(m.check_fits(needed).is_ok());
        let e = m.check_fits(needed - 1).unwrap_err().to_string();
        for part in ["288.0 GiB", "272.0 for writes", "--writes-ahead"] {
            assert!(e.contains(part), "{e}");
        }
        assert!(free_memory().is_none_or(|b| b > 0));
    }

    #[test]
    fn the_number_needed_ahead_is_what_a_burst_takes_before_it_can_be_filled_again() {
        let needed =
            |times: &[i64], refill: f64| writes_needed_ahead(times.iter().copied(), refill);
        assert_eq!(needed(&[], 10.0), 0);
        // 32 at one moment need 32, however fast the threads are.
        assert_eq!(needed(&[0; 32], 1.0), 32);
        // One every 10 ns, filled again in 10 ns: one is enough. In 20 ns: every other one is missing.
        let even: Vec<i64> = (0..100).map(|i| i * 10).collect();
        assert_eq!(needed(&even, 10.0), 1);
        assert_eq!(needed(&even, 20.0), 51);
        // Two bursts of 10, far enough apart or not.
        let two = |gap: i64| [vec![0; 10], vec![gap; 10]].concat();
        assert_eq!(needed(&two(1000), 100.0), 10);
        assert_eq!(needed(&two(500), 100.0), 15);
        // 640 buffers in 1.28 s are 2 ms each. Ten engines share that, and it is twice as slow later: 40 ms for each engine.
        let refill = refill_ns(Duration::from_millis(1280), 640, 10);
        assert_eq!(refill, 40e6);
    }

    /// A generator that crashes or fails is an error where the replay waits for its first data, and for the write itself.
    #[test]
    fn a_generator_that_crashes_is_an_error_and_not_an_endless_wait() {
        for crash in [true, false] {
            let fill = move |_: &mut [u8], _: u64| {
                assert!(!crash, "made-up crash");
                Err(anyhow!("made-up failure"))
            };
            let prep = WritePrep::start(1, 2, 4096, Arc::new(fill));
            let asked: Vec<Prepared> = (0..5).map(|i| prep.request(10, i)).collect();
            let (done, told) = std::sync::mpsc::channel();
            let waiter = Arc::clone(&prep);
            std::thread::spawn(move || {
                done.send(waiter.wait_until_ready().map_err(|e| e.to_string()))
            });
            let answer = told
                .recv_timeout(Duration::from_secs(20))
                .expect("it waits for ever");
            let why = if crash { "crashed" } else { "made-up failure" };
            assert!(answer.unwrap_err().contains(why));
            for p in asked {
                let e = runtime().block_on(p.data()).unwrap_err();
                assert!(format!("{e:#}").contains(why));
            }
        }
    }
}
