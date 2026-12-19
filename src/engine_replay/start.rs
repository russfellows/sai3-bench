//! Starting points of the engines.
//!
//! `--start-from 40m --start-to 85m` gives every engine a whole minute of the trace to start
//! from, inside the range. The minute is a fixed function of the engine's number alone:
//!
//! * `from` and `to` must be whole minutes; the range holds `span = hi - lo + 1` minutes,
//!   `lo ..= hi`;
//! * `step` is the number `c` in `1 ..= span - 1` that is coprime to `span` and nearest to
//!   `0.618034 * span` (the smaller one if two are equally near); `step = 1` when `span` is 1;
//! * engine `i` (0 for the first engine, `engine-0001`) starts at minute
//!   `lo + (i * step) mod span`.
//!
//! * the clock of engine `i` is delayed by `(i / span) * ENGINE_ROUND_DELAY_NS` modulo one minute, so that
//!   engines that share a starting minute (from engine `span` on) do not act at the same moments. The first
//!   `span` engines are not delayed.
//!
//! Because `step` and `span` are coprime, the first `span` engines all start at different
//! minutes, and because `step / span` is close to the golden ratio conjugate, any number of
//! consecutive engines is spread over the range. The minutes are counted from the start of the
//! first row of the trace.

use crate::constants::{ENGINE_ROUND_DELAY_NS, ENGINE_START_STEP_FRACTION};
use anyhow::{bail, Result};
use std::time::Duration;

const MINUTE: Duration = Duration::from_secs(60);

/// The range of whole minutes the starting points are taken from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StartRange {
    /// First minute of the range
    pub lo: u64,
    /// Last minute of the range (inclusive)
    pub hi: u64,
}

impl StartRange {
    /// A single starting point, the same for every engine.
    pub fn fixed(from: Duration) -> Result<Self> {
        Self::new(from, from)
    }

    /// The whole minutes from `from` to `to` (inclusive). Both must be whole minutes and
    /// `from` must not be after `to`.
    pub fn new(from: Duration, to: Duration) -> Result<Self> {
        for (name, d) in [("--start-from", from), ("--start-to", to)] {
            if d.as_nanos() % MINUTE.as_nanos() != 0 {
                bail!("{name} {d:?} is not a whole number of minutes; starting points are whole minutes");
            }
        }
        if from > to {
            bail!("--start-from ({from:?}) is after --start-to ({to:?})");
        }
        Ok(Self {
            lo: from.as_secs() / MINUTE.as_secs(),
            hi: to.as_secs() / MINUTE.as_secs(),
        })
    }

    /// Number of minutes in the range.
    pub fn span(&self) -> u64 {
        self.hi - self.lo + 1
    }

    /// The step between the starting minutes of consecutive engines.
    pub fn step(&self) -> u64 {
        step_for(self.span())
    }

    /// The starting minute of engine `i` (0-based).
    pub fn minute_of(&self, i: u64) -> u64 {
        let span = self.span();
        self.lo + (i % span) * self.step() % span
    }

    /// How long the clock of engine `i` is delayed, in ns: 0 for the first `span` engines, which all have
    /// different minutes; a further fixed part of a minute for each round after that.
    pub fn delay_ns_of(&self, i: u64) -> i64 {
        let round = i128::from(i / self.span());
        let minute = MINUTE.as_nanos() as i128;
        (round * i128::from(ENGINE_ROUND_DELAY_NS) % minute) as i64
    }

    /// The starting point of engine `i`, in ns since the start of the trace.
    pub fn start_ns_of(&self, i: u64) -> i64 {
        (self.minute_of(i) * MINUTE.as_secs()) as i64 * 1_000_000_000
    }
}

fn gcd(mut a: u64, mut b: u64) -> u64 {
    while b != 0 {
        (a, b) = (b, a % b);
    }
    a
}

/// The step for a range of `span` minutes; see the module documentation.
pub fn step_for(span: u64) -> u64 {
    if span <= 1 {
        return 1;
    }
    let ideal = ENGINE_START_STEP_FRACTION * span as f64;
    let mut best = 1;
    let mut best_dist = f64::MAX;
    for c in 1..span {
        if gcd(c, span) == 1 {
            let dist = (c as f64 - ideal).abs();
            if dist < best_dist {
                best = c;
                best_dist = dist;
            }
        }
    }
    best
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    fn mins(n: u64) -> Duration {
        Duration::from_secs(n * 60)
    }

    /// Engines with the same starting minute never have the same clock, whatever the number of engines, and
    /// the delays do not depend on that number.
    #[test]
    fn engines_that_share_a_minute_do_not_share_a_moment() {
        for (lo, hi) in [(40, 85), (0, 0)] {
            let r = StartRange::new(mins(lo), mins(hi)).unwrap();
            let span = r.span();
            assert!((0..span).all(|i| r.delay_ns_of(i) == 0));
            assert_eq!(r.delay_ns_of(span), 37_082_039_325);
            assert_eq!(r.delay_ns_of(2 * span), 14_164_078_650); // 74.164 s less one minute
            let mut by_minute: std::collections::HashMap<u64, Vec<i64>> = Default::default();
            for i in 0..12 * span {
                let d = r.delay_ns_of(i);
                assert!((0..60_000_000_000).contains(&d));
                by_minute.entry(r.minute_of(i)).or_default().push(d);
            }
            for delays in by_minute.values_mut() {
                delays.sort_unstable();
                assert_eq!(delays.len(), 12);
                // Twelve engines on one minute: no two closer than 3 s.
                assert!(
                    delays.windows(2).all(|w| w[1] - w[0] > 3_000_000_000),
                    "{delays:?}"
                );
            }
        }
    }

    #[test]
    fn the_range_is_whole_minutes_and_anything_else_is_refused() {
        let r = StartRange::new(mins(40), mins(85)).unwrap();
        assert_eq!((r.lo, r.hi, r.span()), (40, 85, 46));
        assert!(StartRange::new(Duration::from_secs(40 * 60 + 1), mins(85)).is_err());
        assert!(StartRange::new(mins(40), Duration::from_secs(85 * 60 + 30)).is_err());
        assert!(StartRange::new(Duration::from_secs(90), Duration::from_secs(90)).is_err());
        assert!(StartRange::new(mins(5), mins(4)).is_err());
        assert_eq!(StartRange::fixed(mins(7)).unwrap().span(), 1);
    }

    #[test]
    fn the_step_is_coprime_to_the_span_and_near_the_golden_ratio() {
        // worked by hand: 0.618 * 46 = 28.43; 28 and 30 are even, 29 is coprime to 46
        assert_eq!(step_for(46), 29);
        // 0.618 * 10 = 6.18: 6 is not coprime to 10, 7 is (distance 0.82), 5 is not
        assert_eq!(step_for(10), 7);
        assert_eq!(step_for(2), 1);
        assert_eq!(step_for(1), 1);
        for span in 2..=200u64 {
            let step = step_for(span);
            assert_eq!(gcd(step, span), 1, "span {span}");
            assert!((1..span).contains(&step));
        }
    }

    #[test]
    fn the_first_span_engines_all_start_at_different_minutes_inside_the_range() {
        for (from, to) in [(40, 85), (0, 0), (3, 4), (10, 19), (0, 59), (7, 13)] {
            let r = StartRange::new(mins(from), mins(to)).unwrap();
            let minutes: Vec<u64> = (0..r.span()).map(|i| r.minute_of(i)).collect();
            let distinct: HashSet<u64> = minutes.iter().copied().collect();
            assert_eq!(distinct.len() as u64, r.span(), "{from}..{to}: {minutes:?}");
            assert!(minutes.iter().all(|m| (r.lo..=r.hi).contains(m)));
            // and it repeats after span engines
            assert_eq!(r.minute_of(r.span()), r.minute_of(0));
        }
    }

    #[test]
    fn consecutive_engines_are_spread_out() {
        // 46 minutes, step 29: 40, 69, 52, 35->..., worked by hand
        let r = StartRange::new(mins(40), mins(85)).unwrap();
        let first: Vec<u64> = (0..5).map(|i| r.minute_of(i)).collect();
        // minute = 40 + (i * 29) mod 46: 0, 29, 58 mod 46 = 12, 87 mod 46 = 41, 116 mod 46 = 24
        assert_eq!(first, vec![40, 69, 52, 81, 64]);
        assert_eq!(r.start_ns_of(1), 69 * 60 * 1_000_000_000);
    }

    #[test]
    fn without_a_range_every_engine_starts_at_the_same_point() {
        let r = StartRange::fixed(Duration::ZERO).unwrap();
        assert!((0..10).all(|i| r.start_ns_of(i) == 0));
    }
}
