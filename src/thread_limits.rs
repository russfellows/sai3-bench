//! How many threads this process may still start.
//!
//! Containers and service managers often limit them (the control group's `pids.max`), and tokio ends the program with a panic when
//! it cannot start one. So whoever wants many asks here first. (The limits of control groups of version 1 are not read.)

use crate::constants::THREADS_PER_WORKER;
use std::path::Path;
use std::sync::atomic::{AtomicU8, Ordering};
use tracing::warn;

/// Where the control groups are (version 2)
const CGROUP_ROOT: &str = "/sys/fs/cgroup";

/// Tells the worker processes of a run what was decided for all of them together: "1" or "0"
pub const DECISION_VARIABLE: &str = "SAI3_WORKERS_HAVE_THREADS";

/// What was decided for all runtimes of this process together
static DECISION: AtomicU8 = AtomicU8::new(UNDECIDED);
const UNDECIDED: u8 = 0;
const NO: u8 = 1;
const YES: u8 = 2;

/// Whether each of `workers` may have threads of its own. Says so if not.
pub fn room_for(workers: usize) -> bool {
    match DECISION.load(Ordering::SeqCst) {
        NO => return false,
        YES => return true,
        _ => {}
    }
    match std::env::var(DECISION_VARIABLE).as_deref() {
        Ok("0") => return false,
        Ok("1") => return true,
        _ => {}
    }
    let (needed, left) = (workers.saturating_mul(THREADS_PER_WORKER), threads_left());
    if needed > left {
        warn!(
            "The {workers} workers share threads, which is slower: they may need {needed} of their own, and this process may start only {left} more (pids.max of its control group, or ulimit -u)"
        );
    }
    needed <= left
}

/// Decides once for all runtimes that this process is about to start, with `workers` in all. Each for itself would see the same
/// room, before the others have used it. The decision holds until the result is dropped.
pub fn decide_for_all(workers: usize) -> Decided {
    let answer = if room_for(workers) { YES } else { NO };
    DECISION.store(answer, Ordering::SeqCst);
    Decided
}

/// See [`decide_for_all`]
#[must_use]
pub struct Decided;

impl Drop for Decided {
    fn drop(&mut self) {
        DECISION.store(UNDECIDED, Ordering::SeqCst);
    }
}

/// Threads that may still be started, as far as the system says; `usize::MAX` without a limit.
pub fn threads_left() -> usize {
    let own = std::fs::read_to_string("/proc/self/cgroup").unwrap_or_default();
    left_in_cgroups(Path::new(CGROUP_ROOT), &own).min(left_for_user())
}

/// The least that is left in the control group of this process and those above it. `own` is the text of /proc/self/cgroup.
fn left_in_cgroups(root: &Path, own: &str) -> usize {
    let Some(path) = own.lines().find_map(|l| l.strip_prefix("0::/")) else {
        return usize::MAX;
    };
    let number = |file: std::path::PathBuf| -> Option<usize> {
        // "max" is no number: no limit.
        std::fs::read_to_string(file).ok()?.trim().parse().ok()
    };
    Path::new(path)
        .ancestors()
        .filter_map(|group| {
            let group = root.join(group);
            let limit = number(group.join("pids.max"))?;
            Some(limit.saturating_sub(number(group.join("pids.current")).unwrap_or(0)))
        })
        .min()
        .unwrap_or(usize::MAX)
}

/// Half of the user's limit (`ulimit -u`): how many threads the user has is not known here, without a look at every process.
fn left_for_user() -> usize {
    #[cfg(target_os = "linux")]
    {
        let mut limit = libc::rlimit {
            rlim_cur: 0,
            rlim_max: 0,
        };
        // SAFETY: the pointer is to a rlimit of ours. The limit does not hold for root.
        if unsafe { libc::geteuid() } != 0
            && unsafe { libc::getrlimit(libc::RLIMIT_NPROC, &mut limit) } == 0
            && limit.rlim_cur != libc::RLIM_INFINITY
        {
            return usize::try_from(limit.rlim_cur / 2).unwrap_or(usize::MAX);
        }
    }
    usize::MAX
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_decision_for_all_holds_until_it_is_dropped() {
        assert!(room_for(1));
        assert!(!room_for(usize::MAX)); // more than any limit, or than a number holds
        let decided = decide_for_all(usize::MAX);
        assert!(!room_for(1));
        drop(decided);
        assert!(room_for(1));
    }

    #[test]
    fn the_tightest_group_counts() {
        let root = tempfile::tempdir().unwrap();
        let write = |group: &str, max: &str, current: &str| {
            let dir = root.path().join(group);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("pids.max"), max).unwrap();
            std::fs::write(dir.join("pids.current"), current).unwrap();
        };
        let left = |own: &str| left_in_cgroups(root.path(), own);
        assert_eq!(left("0::/a/b\n"), usize::MAX);
        write("a/b", "max\n", "7\n");
        assert_eq!(left("0::/a/b\n"), usize::MAX);
        write("a", "1000\n", "300\n");
        assert_eq!(left("0::/a/b\n"), 700);
        write("a/b", "50\n", "60\n");
        assert_eq!(left("0::/a/b\n"), 0);
        assert_eq!(left("0::/a\n"), 700);
        // In a container its own group is the root.
        std::fs::write(root.path().join("pids.max"), "200\n").unwrap();
        std::fs::write(root.path().join("pids.current"), "20\n").unwrap();
        assert_eq!(left("0::/\n"), 180);
        // Version 1 only
        assert_eq!(left("5:pids:/x\n"), usize::MAX);
    }
}
