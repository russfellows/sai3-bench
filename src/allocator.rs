//! The memory allocator of every program of this crate: jemalloc, set up so that large buffers are reused.
//!
//! A GET of a large object gets its data in a new buffer from the I/O library, and drops it when the operation ends. By
//! default jemalloc gives buffers of 8 MiB and more back to the kernel at once. So every such GET had the kernel map, zero
//! and unmap its whole buffer, and on a large machine the threads then queued for the kernel's memory locks: 16 MiB
//! reads took 60 CPUs and ran at half the speed of the storage.
//!
//! With a decay time of -1 jemalloc keeps what is freed, for the next buffer. The process then holds as much as it once needed
//! at the same time. [`give_back_idle_memory`] ends that when a run is over. (`oversize_threshold:0` is as fast, but holds
//! several times as much, because each arena then keeps large buffers of its own.)
//!
//! The user's `_RJEM_MALLOC_CONF` still has the last word.

use std::ffi::c_char;

#[global_allocator]
static ALLOCATOR: tikv_jemallocator::Jemalloc = tikv_jemallocator::Jemalloc;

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

/// Give the memory that is not in use back to the system. For the end of a run: a run that follows pays for its buffers anew.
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

/// Gives idle memory back when it is dropped, so at the end of a run however it ends.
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

    /// Pages of this process that are in memory.
    #[cfg(target_os = "linux")]
    fn resident_bytes() -> usize {
        let text = std::fs::read_to_string("/proc/self/statm").unwrap();
        text.split_whitespace()
            .nth(1)
            .unwrap()
            .parse::<usize>()
            .unwrap()
            * 4096
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn a_large_buffer_is_kept_for_reuse_until_the_run_is_over() {
        const LEN: usize = 1 << 30;
        drop(vec![1u8; LEN]);
        // Other tests of this process allocate too, but nothing like this much.
        let kept = resident_bytes();
        assert!(kept > LEN, "{kept} bytes: it was given back at once");
        give_back_idle_memory();
        let after = resident_bytes();
        assert!(after + LEN / 2 < kept, "{kept} bytes before, {after} after");
    }
}
