//! Deterministic topology-aware GPU slot selection for single-GPU and gang requests.

use std::cmp::Reverse;
use std::collections::BTreeMap;

use crate::scrub::GpuSlotKey;

use super::{GpuPairLink, HostGpuTopology};

/// Maximum candidate count for exhaustive `C(n, k)` exact search.
/// `C(16, 8) = 12,870`, which runs in sub-millisecond time while guaranteeing global optimality.
const EXACT_SEARCH_MAX_CANDIDATES: usize = 16;

fn link_score(link: GpuPairLink) -> u32 {
    match link {
        GpuPairLink::Unknown => 0,
        GpuPairLink::CrossNuma => 1,
        GpuPairLink::SameNuma => 2,
        GpuPairLink::PcieHostBridge => 3,
        GpuPairLink::PcieSwitch { shared_depth } => 4 + u32::from(shared_depth.min(60)),
        GpuPairLink::NvLinkIndirect => 100,
        GpuPairLink::NvLink => 110,
        GpuPairLink::NvLinkFabric => 120,
        GpuPairLink::SameCard => 130,
    }
}

#[derive(Clone, Copy, Eq, PartialEq, Ord, PartialOrd)]
struct SubsetScore {
    min_pair_link: GpuPairLink,
    sum_pair_score: u64,
    neg_numa_span: Reverse<usize>,
    neg_leftover: Reverse<usize>,
}

struct SelectionContext {
    pair_links: Vec<Vec<GpuPairLink>>,
    cand_island: Vec<Option<usize>>,
    cand_numa: Vec<Option<u16>>,
    island_free: Vec<usize>,
    numa_free: BTreeMap<Option<u16>, usize>,
}

impl SelectionContext {
    fn score_subset(&self, subset: &[usize]) -> SubsetScore {
        let mut min_pair_link = GpuPairLink::SameCard;
        let mut sum_pair_score = 0u64;

        for (i, &a) in subset.iter().enumerate() {
            for &b in &subset[i + 1..] {
                let link = self.pair_links[a][b];
                if link < min_pair_link {
                    min_pair_link = link;
                }
                sum_pair_score += u64::from(link_score(link));
            }
        }

        // Count distinct NUMA nodes spanned.
        let mut seen_numas: Vec<Option<u16>> = Vec::with_capacity(subset.len());
        let mut any_in_island = false;
        for &idx in subset {
            let numa = self.cand_numa[idx];
            if !seen_numas.contains(&numa) {
                seen_numas.push(numa);
            }
            if self.cand_island[idx].is_some() {
                any_in_island = true;
            }
        }
        let numa_span = seen_numas.len();

        // Best-fit anti-fragmentation: prefer NVLink islands (or NUMA groups when no NVLink
        // island is touched) with the fewest leftover unused available slots.
        let leftover = if any_in_island {
            let mut touched: Vec<(usize, usize)> = Vec::new();
            for &idx in subset {
                if let Some(isl) = self.cand_island[idx] {
                    if let Some(entry) = touched.iter_mut().find(|(id, _)| *id == isl) {
                        entry.1 += 1;
                    } else {
                        touched.push((isl, 1));
                    }
                }
            }
            touched
                .into_iter()
                .map(|(isl, used)| self.island_free[isl].saturating_sub(used))
                .sum()
        } else {
            let mut touched: Vec<(Option<u16>, usize)> = Vec::new();
            for &idx in subset {
                let numa = self.cand_numa[idx];
                if let Some(entry) = touched.iter_mut().find(|(n, _)| *n == numa) {
                    entry.1 += 1;
                } else {
                    touched.push((numa, 1));
                }
            }
            touched
                .into_iter()
                .map(|(numa, used)| {
                    self.numa_free
                        .get(&numa)
                        .copied()
                        .unwrap_or(used)
                        .saturating_sub(used)
                })
                .sum()
        };

        SubsetScore {
            min_pair_link,
            sum_pair_score,
            neg_numa_span: Reverse(numa_span),
            neg_leftover: Reverse(leftover),
        }
    }

    fn search_exact(
        &self,
        pool: &[usize],
        count: usize,
        start: usize,
        current: &mut Vec<usize>,
        best: &mut Option<(SubsetScore, Vec<usize>)>,
    ) {
        if current.len() == count {
            let score = self.score_subset(current);
            let replace = match best {
                None => true,
                Some((best_score, best_idxs)) => {
                    score > *best_score || (score == *best_score && *current < *best_idxs)
                }
            };
            if replace {
                *best = Some((score, current.clone()));
            }
            return;
        }
        let needed = count - current.len();
        if pool.len().saturating_sub(start) < needed {
            return;
        }
        for pos in start..=(pool.len() - needed) {
            current.push(pool[pos]);
            self.search_exact(pool, count, pos + 1, current, best);
            current.pop();
        }
    }

    fn greedy_from_seed(&self, pool: &[usize], seed: usize, count: usize) -> Vec<usize> {
        type GreedyKey = (GpuPairLink, u64, Reverse<usize>);

        let mut chosen = Vec::with_capacity(count);
        chosen.push(seed);
        while chosen.len() < count {
            let mut best_next: Option<(GreedyKey, usize)> = None;
            for &cand in pool {
                if chosen.contains(&cand) {
                    continue;
                }
                let mut min_link = GpuPairLink::SameCard;
                let mut sum_score = 0u64;
                for &existing in &chosen {
                    let link = self.pair_links[cand][existing];
                    if link < min_link {
                        min_link = link;
                    }
                    sum_score += u64::from(link_score(link));
                }
                let key = (min_link, sum_score, Reverse(cand));
                if best_next.is_none_or(|(best_key, _)| key > best_key) {
                    best_next = Some((key, cand));
                }
            }
            let Some((_, next)) = best_next else {
                break;
            };
            chosen.push(next);
        }
        chosen.sort_unstable();
        chosen
    }
}

impl HostGpuTopology {
    /// Deterministically selects the best `count` GPU slots from `available` for gang
    /// placement, maximizing pairwise interconnect quality while minimizing NUMA span and
    /// avoiding unnecessary fragmentation of intact NVLink islands.
    ///
    /// Returns an empty `Vec` if `count == 0` or fewer than `count` distinct slots are
    /// available.
    #[must_use]
    pub fn select_best_slots(&self, available: &[GpuSlotKey], count: usize) -> Vec<GpuSlotKey> {
        if count == 0 || available.len() < count {
            return Vec::new();
        }

        let mut candidates: Vec<GpuSlotKey> = available.to_vec();
        candidates.sort_by_key(|s| (s.host_minor, s.mig_gi_id, s.mig_ci_id, s.uuid));
        candidates.dedup();
        if candidates.len() < count {
            return Vec::new();
        }
        if candidates.len() == count {
            return candidates;
        }

        let islands = self.nvlink_islands();
        let mut minor_to_island: BTreeMap<u32, usize> = BTreeMap::new();
        for (island_idx, members) in islands.iter().enumerate() {
            for &minor in members {
                minor_to_island.insert(minor, island_idx);
            }
        }

        let mut island_free = vec![0usize; islands.len()];
        let mut numa_free: BTreeMap<Option<u16>, usize> = BTreeMap::new();
        let mut cand_island = Vec::with_capacity(candidates.len());
        let mut cand_numa = Vec::with_capacity(candidates.len());

        for slot in &candidates {
            let isl = minor_to_island.get(&slot.host_minor).copied();
            if let Some(isl_idx) = isl {
                island_free[isl_idx] += 1;
            }
            cand_island.push(isl);

            let numa = self.node(slot.host_minor).and_then(|n| n.numa_node);
            *numa_free.entry(numa).or_insert(0) += 1;
            cand_numa.push(numa);
        }

        if count == 1 {
            let best_idx = (0..candidates.len())
                .min_by_key(|&idx| {
                    let isl_size = cand_island[idx].map_or(0, |isl| island_free[isl]);
                    let numa_size = numa_free.get(&cand_numa[idx]).copied().unwrap_or(0);
                    let s = &candidates[idx];
                    (isl_size, numa_size, s.host_minor, s.mig_gi_id, s.mig_ci_id)
                })
                .unwrap_or(0);
            return vec![candidates[best_idx]];
        }

        let n = candidates.len();
        let mut pair_links = vec![vec![GpuPairLink::Unknown; n]; n];
        for i in 0..n {
            pair_links[i][i] = GpuPairLink::SameCard;
            for j in (i + 1)..n {
                let link = self.pair_link(candidates[i].host_minor, candidates[j].host_minor);
                pair_links[i][j] = link;
                pair_links[j][i] = link;
            }
        }

        let ctx = SelectionContext {
            pair_links,
            cand_island,
            cand_numa,
            island_free,
            numa_free,
        };

        let mut best: Option<(SubsetScore, Vec<usize>)> = None;
        let all_indices: Vec<usize> = (0..n).collect();

        if n <= EXACT_SEARCH_MAX_CANDIDATES {
            let mut current = Vec::with_capacity(count);
            ctx.search_exact(&all_indices, count, 0, &mut current, &mut best);
        } else {
            let consider = |best: &mut Option<(SubsetScore, Vec<usize>)>, subset: Vec<usize>| {
                if subset.len() != count {
                    return;
                }
                let score = ctx.score_subset(&subset);
                let replace = match best {
                    None => true,
                    Some((best_score, best_idxs)) => {
                        score > *best_score || (score == *best_score && subset < *best_idxs)
                    }
                };
                if replace {
                    *best = Some((score, subset));
                }
            };

            // 1. Island-first search for every NVLink island with >= count available slots.
            for isl_idx in 0..islands.len() {
                let pool: Vec<usize> = (0..n)
                    .filter(|&i| ctx.cand_island[i] == Some(isl_idx))
                    .collect();
                if pool.len() < count {
                    continue;
                }
                if pool.len() <= EXACT_SEARCH_MAX_CANDIDATES {
                    let mut current = Vec::with_capacity(count);
                    ctx.search_exact(&pool, count, 0, &mut current, &mut best);
                } else {
                    for &seed in &pool {
                        consider(&mut best, ctx.greedy_from_seed(&pool, seed, count));
                    }
                }
            }

            // 2. NUMA-group search for every NUMA group with >= count available slots.
            for &numa in ctx.numa_free.keys() {
                let pool: Vec<usize> = (0..n).filter(|&i| ctx.cand_numa[i] == numa).collect();
                if pool.len() < count {
                    continue;
                }
                if pool.len() <= EXACT_SEARCH_MAX_CANDIDATES {
                    let mut current = Vec::with_capacity(count);
                    ctx.search_exact(&pool, count, 0, &mut current, &mut best);
                } else {
                    for &seed in &pool {
                        consider(&mut best, ctx.greedy_from_seed(&pool, seed, count));
                    }
                }
            }

            // 3. Global greedy fallback seeded from every candidate.
            for &seed in &all_indices {
                consider(&mut best, ctx.greedy_from_seed(&all_indices, seed, count));
            }
        }

        let Some((_, chosen_indices)) = best else {
            return Vec::new();
        };
        chosen_indices
            .into_iter()
            .map(|idx| candidates[idx])
            .collect()
    }
}
