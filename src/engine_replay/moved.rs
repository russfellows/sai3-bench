//! Returns that land on another node: with session affinity, a stated share of the loads is served by another node (a
//! failed, drained or busy one). Which loads move depends only on a seed, the engine number and the load number, so it is
//! the same on any number of hosts and at any speed. See "Returns on another node" in docs/USAGE.md.

/// Which loads move: `share` of them, chosen by `seed`.
#[derive(Debug, Clone, Copy, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct MoveRule {
    /// From 0 (none) to 1 (all)
    pub share: f64,
    pub seed: u64,
}

/// Does load `load` (its number in the trace) of engine `engine` move?
pub fn is_moved(rule: MoveRule, engine: u32, load: u32) -> bool {
    if rule.share <= 0.0 {
        return false;
    }
    if rule.share >= 1.0 {
        return true;
    }
    let x = mix(rule.seed ^ (u64::from(engine) << 32 | u64::from(load)));
    // The top 53 bits as a number in [0, 1)
    ((x >> 11) as f64 / (1u64 << 53) as f64) < rule.share
}

/// The engine (from 1) that receives the moved loads of engine `engine` of `total`: half the engines further on. With an
/// even number of engines in contiguous shares on two hosts or more it is always on another host, whatever their number
/// (see [`check_hosts`]).
pub fn receiver(engine: u32, total: u32) -> u32 {
    (engine - 1 + total.div_ceil(2)) % total + 1
}

/// The engine whose moved loads engine `engine` receives (the inverse of [`receiver`]).
pub fn home_of(engine: u32, total: u32) -> u32 {
    (engine - 1 + total - total.div_ceil(2) % total) % total + 1
}

/// An error if, with `total` engines on `hosts` hosts, the returns of some engine would land on its own host. With an
/// odd number of engines no fixed choice of receiver avoids that on every number of hosts.
pub fn check_hosts(total: u32, hosts: u32) -> anyhow::Result<()> {
    use crate::engine_replay::multi::engine_range;
    if hosts < 2 {
        return Ok(());
    }
    let host = |e: u32| (0..hosts).find(|&i| engine_range(total, hosts, i).contains(&e));
    match (1..=total).find(|&e| host(e) == host(receiver(e, total))) {
        Some(e) => anyhow::bail!(
            "with {total} engines on {hosts} hosts, the returns of engine {e:04} would land on its own host; use an even number of engines"
        ),
        None => Ok(()),
    }
}

/// Where a moved load's data is: on the receiving node's own storage it is not there (it is recomputed), on shared
/// storage it is read from there as before.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum, serde::Serialize, serde::Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum MovedStorage {
    PerNode,
    Shared,
}

/// The settings of moved returns, checked.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct MovedSettings {
    pub rule: MoveRule,
    pub storage: MovedStorage,
    /// Tokens the GPU recomputes per second, and where that figure comes from
    pub recompute_tokens_per_sec: Option<f64>,
    pub recompute_source: Option<String>,
    /// Bytes of cached data per token
    pub kv_bytes_per_token: Option<u64>,
}

impl MovedSettings {
    /// From the options; None when no load moves. `timing_is_paced`: the clock of an engine follows its loads.
    pub fn from_options(
        share: Option<f64>,
        seed: Option<u64>,
        storage: Option<MovedStorage>,
        tokens_per_sec: Option<f64>,
        kv_bytes_per_token: Option<u64>,
        source: Option<String>,
        timing_is_paced: bool,
    ) -> anyhow::Result<Option<Self>> {
        use anyhow::bail;
        let share = share.unwrap_or(0.0);
        if !(0.0..=1.0).contains(&share) {
            bail!("the moved share must be from 0 to 1, not {share}");
        }
        if let Some(t) = tokens_per_sec {
            if !(t.is_finite() && t > 0.0) {
                bail!("the recompute speed must be more than 0 tokens per second");
            }
        }
        if kv_bytes_per_token == Some(0) {
            bail!("the bytes per token must be more than 0");
        }
        if share == 0.0 {
            return Ok(None);
        }
        let Some(storage) = storage else {
            bail!("with a moved share, say where the data is: per_node (recomputed) or shared (read from shared storage)");
        };
        if storage == MovedStorage::PerNode {
            if tokens_per_sec.is_none() || kv_bytes_per_token.is_none() {
                bail!("moved returns on per_node storage are recomputed: give the recompute speed (tokens per second) and the bytes per token");
            }
            if !timing_is_paced {
                bail!("moved returns on per_node storage need paced timing: the recompute takes the time of the load");
            }
        }
        Ok(Some(Self {
            rule: MoveRule {
                share,
                seed: seed.unwrap_or(0),
            },
            storage,
            recompute_tokens_per_sec: tokens_per_sec,
            recompute_source: source,
            kv_bytes_per_token,
        }))
    }

    /// The time to recompute one byte of cached data, ns, if the speed is known.
    pub fn ns_per_byte(&self) -> Option<f64> {
        Some(1e9 / (self.recompute_tokens_per_sec? * self.kv_bytes_per_token? as f64))
    }

    /// What the plan of an engine does with the moved loads: `guest_of` is the home engine of a guest (see
    /// [`super::real_driver::EngineSetup`]).
    pub fn for_engine(&self, number: u32, guest_of: Option<u32>) -> super::core::Moved {
        use super::core::{Moved, MovedRole};
        let role = match (guest_of, self.storage, self.ns_per_byte()) {
            (Some(_), _, _) => MovedRole::Guest,
            (None, MovedStorage::PerNode, Some(ns_per_byte)) => {
                MovedRole::HomeRecomputes { ns_per_byte }
            }
            _ => MovedRole::HomeShared,
        };
        Moved {
            rule: self.rule,
            home: guest_of.unwrap_or(number),
            role,
        }
    }

    /// The receiving node keeps what it computed: the guests that `only` receives, of `total` engines (none for shared
    /// storage). Each is (receiving engine, home engine).
    pub fn guests(&self, total: u32, only: &std::ops::RangeInclusive<u32>) -> Vec<(u32, u32)> {
        if self.storage != MovedStorage::PerNode {
            return Vec::new();
        }
        only.clone().map(|r| (r, home_of(r, total))).collect()
    }
}

/// SplitMix64: a fixed, well spread mix, the same on every platform.
fn mix(mut z: u64) -> u64 {
    z = z.wrapping_add(0x9E37_79B9_7F4A_7C15);
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine_replay::multi::engine_range;

    #[test]
    fn the_settings_are_checked() {
        let f = |share, storage, tokens, bytes, paced| {
            MovedSettings::from_options(share, Some(1), storage, tokens, bytes, None, paced)
        };
        assert_eq!(f(None, None, None, None, true).unwrap(), None);
        assert!(f(Some(1.5), None, None, None, true).is_err());
        assert!(f(Some(0.1), None, None, None, true)
            .unwrap_err()
            .to_string()
            .contains("per_node"));
        let per_node = Some(MovedStorage::PerNode);
        assert!(f(Some(0.1), per_node, None, Some(8), true)
            .unwrap_err()
            .to_string()
            .contains("recompute speed"));
        assert!(f(Some(0.1), per_node, Some(1.0), Some(8), false)
            .unwrap_err()
            .to_string()
            .contains("paced"));
        let ok = f(Some(0.1), per_node, Some(1000.0), Some(1_000_000), true)
            .unwrap()
            .unwrap();
        assert_eq!(ok.ns_per_byte(), Some(1.0));
        assert!(f(Some(0.1), Some(MovedStorage::Shared), None, None, false)
            .unwrap()
            .is_some());
    }

    #[test]
    fn about_the_share_moves_and_always_the_same_loads() {
        let rule = MoveRule {
            share: 0.1,
            seed: 7,
        };
        let moved: Vec<(u32, u32)> = (1..=8)
            .flat_map(|e| (1..=10_000).map(move |l| (e, l)))
            .filter(|&(e, l)| is_moved(rule, e, l))
            .collect();
        let share = moved.len() as f64 / 80_000.0;
        assert!((share - 0.1).abs() < 0.005, "{share}");
        let again: Vec<(u32, u32)> = (1..=8)
            .flat_map(|e| (1..=10_000).map(move |l| (e, l)))
            .filter(|&(e, l)| is_moved(rule, e, l))
            .collect();
        assert_eq!(moved, again);
        assert!(!is_moved(
            MoveRule {
                share: 0.0,
                seed: 7
            },
            1,
            1
        ));
        assert!(is_moved(
            MoveRule {
                share: 1.0,
                seed: 7
            },
            1,
            1
        ));
        // Another seed, other loads
        assert!((1..=1000).any(|l| is_moved(rule, 1, l)
            != is_moved(
                MoveRule {
                    share: 0.1,
                    seed: 8
                },
                1,
                l
            )));
    }

    #[test]
    fn the_receiver_is_on_another_host_and_receives_from_one_engine() {
        for total in [2u32, 4, 16, 72] {
            for hosts in 2..=total.min(18) {
                check_hosts(total, hosts).unwrap();
                let host = |e: u32| {
                    (0..hosts)
                        .find(|&i| engine_range(total, hosts, i).contains(&e))
                        .unwrap()
                };
                for e in 1..=total {
                    let r = receiver(e, total);
                    assert_ne!(
                        host(e),
                        host(r),
                        "{total} engines on {hosts} hosts: {e} -> {r}"
                    );
                    assert_eq!(home_of(r, total), e, "{total}: {e} -> {r}");
                }
            }
        }
        // An odd number cannot do it on two hosts, and says so.
        assert!(check_hosts(3, 2)
            .unwrap_err()
            .to_string()
            .contains("even number"));
        assert!(check_hosts(3, 1).is_ok());
        for total in [1u32, 3, 7] {
            for e in 1..=total {
                assert_eq!(home_of(receiver(e, total), total), e);
            }
        }
    }
}
