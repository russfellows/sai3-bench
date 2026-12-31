//! The totals of `direct://` transfers in a run's summary. They are counted for the whole process, so this test has a
//! program of its own. Needs a file system with O_DIRECT below the target directory.

use sai3_bench::config::Config;

fn put_config(dir: &std::path::Path) -> Config {
    serde_yaml::from_str(&format!(
        "target: \"direct://{}/\"\nduration: 1s\nconcurrency: 4\nworkload:\n  - op: put\n    path: \"data/\"\n    object_size: 65536\n    weight: 1\n",
        dir.display()
    ))
    .unwrap()
}

#[test]
fn a_run_counts_its_own_direct_transfers_once() {
    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let cfg = put_config(dir.path());
    // One runtime, then two that share the process's counters: neither counts what the other or an earlier run did.
    for runtimes in [1, 2, 1] {
        let summary = sai3_bench::multiruntime::run_multiruntime(&cfg, runtimes, None).unwrap();
        assert!(summary.put.ops > 0);
        assert_eq!(
            summary.direct_transfers.transfers, summary.put.ops,
            "{runtimes} runtimes"
        );
        assert_eq!(summary.direct_transfers.copied_because_unaligned, 0);
    }
}
