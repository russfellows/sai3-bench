//! How many `direct://` writes had to copy because the memory given to them did not start on a page.
//!
//! s3dlio counts both numbers for the whole process (`direct_transfer_counters`): one total at the start of a measured
//! run and one at its end give the run's own, at no cost per operation. They cover the transfers with memory of the
//! caller, here sai3-bench's own. A workload reads with `get()`, into memory that s3dlio allocates itself, so only its
//! writes are counted.

use serde::{Deserialize, Serialize};

/// Totals of one run, or of one part of it (a process, a stage, an agent).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DirectTransfers {
    pub transfers: u64,
    pub copied_because_unaligned: u64,
}

impl DirectTransfers {
    /// The totals of this process so far.
    pub fn now() -> Self {
        let c = s3dlio::file_store_direct::direct_transfer_counters();
        Self {
            transfers: c.transfers,
            copied_because_unaligned: c.copied_because_unaligned,
        }
    }

    /// What was counted after `start`.
    pub fn since(&self, start: Self) -> Self {
        Self {
            transfers: self.transfers.saturating_sub(start.transfers),
            copied_because_unaligned: self
                .copied_because_unaligned
                .saturating_sub(start.copied_because_unaligned),
        }
    }

    /// The result line; none if there were no such writes.
    pub fn line(&self) -> Option<String> {
        (self.transfers > 0).then(|| {
            format!(
                "direct:// writes copied because memory was not page aligned: {} of {}",
                self.copied_because_unaligned, self.transfers
            )
        })
    }
}

impl std::iter::Sum for DirectTransfers {
    fn sum<I: Iterator<Item = Self>>(parts: I) -> Self {
        parts.fold(Self::default(), |a, b| Self {
            transfers: a.transfers + b.transfers,
            copied_because_unaligned: a.copied_because_unaligned + b.copied_because_unaligned,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn of(transfers: u64, copied_because_unaligned: u64) -> DirectTransfers {
        DirectTransfers {
            transfers,
            copied_because_unaligned,
        }
    }

    #[test]
    fn a_run_is_the_difference_of_two_totals() {
        assert_eq!(of(12, 5).since(of(2, 1)), of(10, 4));
        assert_eq!(of(1, 0).since(of(2, 3)), of(0, 0), "never below zero");
    }

    #[test]
    fn parts_are_added() {
        let total: DirectTransfers = [of(10, 1), of(0, 0), of(5, 2)].into_iter().sum();
        assert_eq!(total, of(15, 3));
    }

    #[test]
    fn the_line_says_both_numbers_also_when_nothing_was_copied() {
        assert_eq!(
            of(12345, 0).line().unwrap(),
            "direct:// writes copied because memory was not page aligned: 0 of 12345"
        );
        assert_eq!(
            of(12345, 67).line().unwrap(),
            "direct:// writes copied because memory was not page aligned: 67 of 12345"
        );
        assert_eq!(of(0, 0).line(), None);
    }
}
