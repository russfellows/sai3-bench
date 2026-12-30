//! How many threads this process may still start.
//!
//! Containers and service managers often limit them (the control group's `pids.max`), and tokio ends the program with a panic when
//! it cannot start one. So whoever wants many asks here first.

use std::path::Path;

/// Where the control groups are (version 2)
const CGROUP_ROOT: &str = "/sys/fs/cgroup";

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
