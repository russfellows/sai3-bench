//! Was the I/O of a `direct://` target really direct?
//!
//! A replay through the page cache would give a result about memory and not about storage. When O_DIRECT fails,
//! s3dlio returns the error. It also counts the direct operations of the whole process (`direct_io_counters`); this
//! compares the counts before and after, so that an operation that succeeded in some other way does not pass. The
//! counts of buffered operations are always 0 with s3dlio 0.11.0 and are kept for the form of the report.

use anyhow::{bail, Result};
use s3dlio::file_store_direct::{direct_io_counters, DirectIoCounters};
use serde::Serialize;

/// How the reads and writes of a `direct://` target were done.
#[derive(Debug, Clone, Copy, Default, Serialize, serde::Deserialize, PartialEq, Eq)]
pub struct DirectCounts {
    pub direct_reads: u64,
    pub direct_writes: u64,
    /// Done through the page cache; always 0, s3dlio returns the error instead
    pub buffered_reads: u64,
    pub buffered_writes: u64,
}

/// The counters at one moment, for a target that should use direct I/O.
pub struct DirectCheck {
    before: DirectIoCounters,
}

impl DirectCheck {
    /// Begin to count, if `target` is `direct://`.
    pub fn start(target: &str) -> Option<Self> {
        target.starts_with("direct://").then(|| Self {
            before: direct_io_counters(),
        })
    }

    /// Print what was counted since the start. An error if any operation is not known to be direct: one counted as
    /// buffered, or one of the `reads` and `writes` that succeeded (empty objects aside) and was not counted as direct.
    pub fn finish(&self, reads: u64, writes: u64) -> (DirectCounts, Result<()>) {
        let d = difference(&self.before, &direct_io_counters());
        println!(
            "Direct I/O: {} reads and {} writes were direct",
            d.direct_gets, d.direct_puts
        );
        let counts = DirectCounts {
            direct_reads: d.direct_gets,
            direct_writes: d.direct_puts,
            buffered_reads: d.get_fallbacks,
            buffered_writes: d.put_fallbacks,
        };
        (counts, refuse_buffered(&d, reads, writes))
    }
}

fn difference(a: &DirectIoCounters, b: &DirectIoCounters) -> DirectIoCounters {
    DirectIoCounters {
        direct_puts: b.direct_puts - a.direct_puts,
        put_fallbacks: b.put_fallbacks - a.put_fallbacks,
        direct_gets: b.direct_gets - a.direct_gets,
        get_fallbacks: b.get_fallbacks - a.get_fallbacks,
    }
}

fn refuse_buffered(d: &DirectIoCounters, reads: u64, writes: u64) -> Result<()> {
    if d.get_fallbacks + d.put_fallbacks > 0 {
        bail!(
            "{} reads and {} writes on a direct:// target went through the page cache and were not direct I/O, so this is not a result about the storage",
            d.get_fallbacks,
            d.put_fallbacks
        );
    }
    if d.direct_gets < reads || d.direct_puts < writes {
        bail!(
            "only {} of {reads} reads and {} of {writes} writes on a direct:// target are known to be direct I/O",
            d.direct_gets,
            d.direct_puts
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn any_fallback_since_the_start_is_an_error_and_an_older_one_is_not() {
        let before = DirectIoCounters {
            direct_puts: 5,
            put_fallbacks: 2,
            direct_gets: 7,
            get_fallbacks: 1,
        };
        let more = |puts: u64, gets: u64| DirectIoCounters {
            direct_puts: 9,
            put_fallbacks: 2 + puts,
            direct_gets: 8,
            get_fallbacks: 1 + gets,
        };
        // Since the start: 1 direct read and 4 direct writes.
        let d = difference(&before, &more(0, 0));
        assert!(refuse_buffered(&d, 1, 4).is_ok());
        let e = refuse_buffered(&d, 2, 4).unwrap_err();
        assert!(e
            .to_string()
            .contains("only 1 of 2 reads and 4 of 4 writes"));
        assert!(refuse_buffered(&d, 1, 5).is_err());
        for (puts, gets) in [(1, 0), (0, 1)] {
            let e = refuse_buffered(&difference(&before, &more(puts, gets)), 0, 0).unwrap_err();
            assert!(e
                .to_string()
                .contains(&format!("{gets} reads and {puts} writes")));
        }
    }

    #[test]
    fn only_direct_targets_are_checked() {
        assert!(DirectCheck::start("file:///x").is_none());
        assert!(DirectCheck::start("direct:///x").is_some());
    }
}
