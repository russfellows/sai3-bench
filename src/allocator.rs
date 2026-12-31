//! The memory allocator of the programs that use this library: jemalloc, set up so that large buffers are reused.
//!
//! A GET of a large object gets its data in a new buffer from the I/O library, and drops it when the operation ends. By
//! default jemalloc gives buffers of 8 MiB and more back to the kernel at once. So every such GET had the kernel map, zero
//! and unmap its whole buffer, and on a large machine the threads then queued for the kernel's memory locks: 16 MiB
//! reads took 60 CPUs and ran at half the speed of the storage.
//!
//! With a decay time of -1 jemalloc keeps what is freed, for the next buffer. The process then holds as much as it once needed
//! at the same time. [`give_back_idle_memory`] ends that when an agent's job is over. (`oversize_threshold:0` is as fast, but holds
//! several times as much, because each arena then keeps large buffers of its own.)
//!
//! Memory of 2 MiB and more is aligned to the kernel's large pages, and the kernel is asked to use them (it does with its
//! setting `madvise`, the usual one, or `always`). Direct I/O looks up every page of a buffer: with 512 times fewer of them,
//! 16 MiB reads take a third of the CPU time. Smaller memory is left alone. (jemalloc's own `thp:always` is for all memory: a
//! small program on a machine with many CPUs then has the kernel zero 2 MiB for each little thing.)
//!
//! The user's `_RJEM_MALLOC_CONF` still has the last word.

use crate::constants::{HUGE_PAGES_REMEMBERED, HUGE_PAGE_BYTES};
use std::alloc::{GlobalAlloc, Layout};
use std::ffi::c_char;
use std::sync::atomic::{AtomicUsize, Ordering};
use tikv_jemallocator::Jemalloc;

#[global_allocator]
static ALLOCATOR: LargePages = LargePages;

/// jemalloc, with large pages for large memory
struct LargePages;

fn is_large(size: usize) -> bool {
    size >= HUGE_PAGE_BYTES
}

/// The layout that jemalloc sees. It depends on `layout` alone, so that memory is freed with the one it was made with.
fn placed(layout: Layout) -> Layout {
    if is_large(layout.size()) {
        // Too large to be rounded up to the alignment: it fails as it would without it.
        layout.align_to(HUGE_PAGE_BYTES).unwrap_or(layout)
    } else {
        layout
    }
}

/// Numbers of large pages that the kernel was asked for. It remembers that for an address, so once is enough, and asking takes
/// a lock on the memory of the whole process. A number that another one has pushed out is asked for again.
static ASKED: [AtomicUsize; HUGE_PAGES_REMEMBERED] =
    [const { AtomicUsize::new(0) }; HUGE_PAGES_REMEMBERED];

/// Ask for large pages for all that lie whole in this memory.
fn ask_for_large_pages(ptr: *mut u8, size: usize) {
    #[cfg(target_os = "linux")]
    if is_large(size) && !ptr.is_null() {
        let first = ptr as usize / HUGE_PAGE_BYTES;
        let pages = first..first + size / HUGE_PAGE_BYTES;
        let slot = |page: usize| &ASKED[page % HUGE_PAGES_REMEMBERED];
        if pages
            .clone()
            .all(|page| slot(page).load(Ordering::Relaxed) == page)
        {
            return;
        }
        // SAFETY: the range is ours, and the advice does not change what is in it. If the kernel refuses, small pages do.
        unsafe {
            libc::madvise(
                ptr.cast(),
                pages.len() * HUGE_PAGE_BYTES,
                libc::MADV_HUGEPAGE,
            )
        };
        for page in pages {
            slot(page).store(page, Ordering::Relaxed);
        }
    }
    #[cfg(not(target_os = "linux"))]
    let _ = (ptr, size);
}

// SAFETY: jemalloc does the work, always with the layout that `placed` gives, which is at least what was asked for.
unsafe impl GlobalAlloc for LargePages {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let ptr = unsafe { Jemalloc.alloc(placed(layout)) };
        ask_for_large_pages(ptr, layout.size());
        ptr
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        let ptr = unsafe { Jemalloc.alloc_zeroed(placed(layout)) };
        ask_for_large_pages(ptr, layout.size());
        ptr
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { Jemalloc.dealloc(ptr, placed(layout)) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        if is_large(layout.size()) == is_large(new_size) {
            let new = unsafe { Jemalloc.realloc(ptr, placed(layout), new_size) };
            ask_for_large_pages(new, new_size);
            return new;
        }
        // The alignment changes, so it moves.
        // SAFETY: the caller guarantees that `new_size` fits a layout with this alignment.
        let new_layout = unsafe { Layout::from_size_align_unchecked(new_size, layout.align()) };
        let new = unsafe { self.alloc(new_layout) };
        if !new.is_null() {
            // SAFETY: both are ours, apart from each other, and at least this long.
            unsafe {
                std::ptr::copy_nonoverlapping(ptr, new, layout.size().min(new_size));
                self.dealloc(ptr, layout);
            }
        }
        new
    }
}

/// A C string that jemalloc reads when the program starts.
#[repr(transparent)]
pub struct Settings(*const c_char);

// SAFETY: it points to a constant.
unsafe impl Sync for Settings {}

/// The name under which jemalloc looks for its built-in settings.
#[export_name = "_rjem_malloc_conf"]
pub static SETTINGS: Settings = Settings(c"dirty_decay_ms:-1,muzzy_decay_ms:-1".as_ptr());

/// The purge of all arenas: 4096 is jemalloc's MALLCTL_ARENAS_ALL.
const PURGE_ALL_ARENAS: &[u8] = b"arena.4096.purge\0";

/// Give the memory that is not in use back to the system. For the end of an agent's job: the next one pays for its
/// buffers anew.
pub fn give_back_idle_memory() {
    crate::data_gen_pool::drop_idle_buffers();
    // SAFETY: the name is a C string, and the purge takes and returns no value.
    let status = unsafe {
        tikv_jemalloc_sys::mallctl(
            PURGE_ALL_ARENAS.as_ptr().cast(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            0,
        )
    };
    if status != 0 {
        tracing::debug!("jemalloc did not give back idle memory: status {status}");
    }
}

/// Gives idle memory back when it is dropped, so at the end of a job however it ends.
pub struct GiveBackAtEnd;

impl Drop for GiveBackAtEnd {
    fn drop(&mut self) {
        give_back_idle_memory();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn jemalloc_has_read_our_settings() {
        for option in [&b"opt.dirty_decay_ms\0"[..], b"opt.muzzy_decay_ms\0"] {
            // SAFETY: the options are of type ssize_t.
            let decay: isize = unsafe { tikv_jemalloc_ctl::raw::read(option) }.unwrap();
            assert_eq!(decay, -1);
        }
    }

    /// The flags of the kernel for the memory at `address`.
    #[cfg(target_os = "linux")]
    fn flags_at(address: usize) -> String {
        let text = std::fs::read_to_string("/proc/self/smaps").unwrap();
        let mut here = false;
        for line in text.lines() {
            let range = line
                .split_whitespace()
                .next()
                .and_then(|r| r.split_once('-'));
            if let Some((from, to)) = range {
                if let (Ok(from), Ok(to)) = (
                    usize::from_str_radix(from, 16),
                    usize::from_str_radix(to, 16),
                ) {
                    here = (from..to).contains(&address);
                }
            } else if here && line.starts_with("VmFlags:") {
                return format!("{line} ");
            }
        }
        panic!("no memory at {address:#x}");
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn only_large_memory_asks_for_large_pages() {
        for size in [HUGE_PAGE_BYTES, 5_000_000, 32 << 20] {
            let large = vec![1u8; size];
            let address = large.as_ptr() as usize;
            assert_eq!(address % HUGE_PAGE_BYTES, 0);
            assert!(flags_at(address).contains(" hg "), "{size} bytes");
        }
        assert_eq!(placed(Layout::new::<[u8; 4096]>()).align(), 1);
    }

    #[test]
    fn memory_keeps_its_content_when_it_grows_and_shrinks_across_the_limit() {
        let mut v: Vec<u32> = Vec::new();
        for n in 0..3_000_000 {
            v.push(n); // grows from a few bytes to 12 MB
        }
        assert!(v.iter().copied().eq(0..3_000_000));
        v.truncate(1000);
        v.shrink_to_fit();
        assert!(v.iter().copied().eq(0..1000));
    }

    /// How much of the memory from `address` on is resident. Only this memory: other tests of this process allocate too.
    #[cfg(target_os = "linux")]
    fn resident_bytes_of(address: usize, len: usize) -> usize {
        const PAGE: usize = 4096;
        let mut pages = vec![0u8; len / PAGE];
        // SAFETY: the kernel only writes one byte for each page into `pages`.
        let status = unsafe { libc::mincore(address as *mut _, len, pages.as_mut_ptr().cast()) };
        assert_eq!(status, 0, "{}", std::io::Error::last_os_error());
        pages.iter().filter(|p| **p & 1 == 1).count() * PAGE
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn a_large_buffer_is_kept_for_reuse_until_the_run_is_over() {
        const LEN: usize = 1 << 30;
        const PATIENCE: std::time::Duration = std::time::Duration::from_secs(10);
        let buffer = vec![1u8; LEN];
        let address = buffer.as_ptr() as usize;
        drop(buffer);
        let kept = resident_bytes_of(address, LEN);
        assert!(kept > LEN / 2, "{kept} bytes: it was given back at once");
        give_back_idle_memory();
        // Another test may take a part of this memory again, or may be giving it back at this moment.
        let start = std::time::Instant::now();
        let mut after = resident_bytes_of(address, LEN);
        while after > LEN / 2 && start.elapsed() < PATIENCE {
            std::thread::sleep(std::time::Duration::from_millis(10));
            after = resident_bytes_of(address, LEN);
        }
        assert!(after <= LEN / 2, "{after} of {LEN} bytes are still there");
    }
}
