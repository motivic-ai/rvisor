#![forbid(unsafe_code)]

//! Empirical strategy benchmark for M6 Decision 7 / T10 egress port-block allocation.
//!
//! Run with:
//! `cargo bench -p rvisor-infra-edge --bench t10_port_blocks -- [--full|--quick]`

use std::collections::{HashMap, VecDeque};
use std::net::Ipv4Addr;
use std::time::Instant;

use rvisor_infra_edge::port_blocks::{PoolConfig, PoolId, PortBlockAllocator};
use rvisor_protocol::JobId;

/// The three candidate egress port-block assignment strategies evaluated for Decision 7.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
enum AllocationStrategy {
    /// Shard assigns a block in `PlacementRecord` on sandbox create.
    PlacementTime,
    /// Block assigned via replicated-group commit on first outbound flow (SYN).
    FirstFlow,
    /// Workers lease chunks of blocks from membership, lend locally with 0 consensus writes
    /// on create/first-flow, and detach blocks to the replicated group only on sandbox move.
    LeasedChunkDetachOnMove,
}

impl AllocationStrategy {
    const fn name(&self) -> &'static str {
        match self {
            Self::PlacementTime => "Placement-Time",
            Self::FirstFlow => "First-Flow",
            Self::LeasedChunkDetachOnMove => "Leased-Chunk+Detach",
        }
    }
}

/// Parameters for one workload cell in the Decision 7 benchmark sweep.
#[derive(Copy, Clone, Debug)]
struct BenchmarkWorkload {
    create_rate_per_sec: u32,
    egress_fraction: f64,
    lifetime_secs: u32,
    quarantine_secs: u32,
    worker_count: u32,
    move_rate_per_min: f64,
    blocks_per_ip: u32,
    chunk_size_blocks: u32,
    sim_duration_secs: u32,
    cpu_bench_ops: u32,
}

/// Measured and modeled metrics for one `(BenchmarkWorkload, AllocationStrategy)` run.
#[derive(Clone, Debug)]
#[allow(dead_code)]
struct StrategyBenchmarkRow {
    workload: BenchmarkWorkload,
    strategy: AllocationStrategy,
    peak_ipv4_addresses: u64,
    peak_blocks_held: u64,
    consensus_writes_per_sec: f64,
    modeled_first_flow_p50_ms: f64,
    modeled_first_flow_p99_ms: f64,
    edge_table_entries: u64,
    edge_table_bytes: u64,
    measured_cpu_ns_per_op: f64,
    simulated_sandboxes: u64,
}

/// Complete report across all workloads and all three strategies.
#[derive(Clone, Debug)]
#[allow(dead_code)]
struct Decision7BenchmarkReport {
    rows: Vec<StrategyBenchmarkRow>,
    consensus_p50_rtt_ms: f64,
    consensus_p99_rtt_ms: f64,
    edge_entry_bytes: u64,
}

/// Benchmark sweep depth.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
enum BenchmarkProfile {
    /// Full 18-cell sweep (`1k/10k/50k` creates/s x `10%/50%/100%` egress x `5s/60s` lifetime).
    Full,
    /// Faster CPU microbench iterations suited for quick sanity runs.
    Quick,
}

/// Edge routing table entry size in bytes: `(u32 ip, u16 block_or_chunk_idx, u16 len, u64 target)` = 16 B.
const EDGE_TABLE_ENTRY_BYTES: u64 = 16;
/// Modeled intra-region consensus commit RTT (milliseconds): p50 = 1.5 ms, p99 = 6.0 ms.
const CONSENSUS_COMMIT_P50_MS: f64 = 1.5;
const CONSENSUS_COMMIT_P99_MS: f64 = 6.0;

fn run_decision7_benchmark(profile: BenchmarkProfile) -> Decision7BenchmarkReport {
    let create_rates = [1_000u32, 10_000, 50_000];
    let egress_fractions = [0.10f64, 0.50, 1.00];
    let lifetimes = [5u32, 60];
    let quarantine_secs = 60u32;
    let blocks_per_ip = 1_008u32;
    let chunk_size_blocks = 32u32;
    let move_rate_per_min = 0.02f64;

    let cpu_bench_ops = match profile {
        BenchmarkProfile::Full => 50_000,
        BenchmarkProfile::Quick => 4_000,
    };

    let mut rows = Vec::with_capacity(18 * 3);

    for &create_rate in &create_rates {
        for &egress_fraction in &egress_fractions {
            for &lifetime_secs in &lifetimes {
                let active_sandboxes = create_rate as u64 * lifetime_secs as u64;
                let worker_count = ((active_sandboxes / 1_000).clamp(64, 3_000)) as u32;
                let sim_duration_secs = lifetime_secs + quarantine_secs + 30;

                let workload = BenchmarkWorkload {
                    create_rate_per_sec: create_rate,
                    egress_fraction,
                    lifetime_secs,
                    quarantine_secs,
                    worker_count,
                    move_rate_per_min,
                    blocks_per_ip,
                    chunk_size_blocks,
                    sim_duration_secs,
                    cpu_bench_ops,
                };

                for strategy in [
                    AllocationStrategy::PlacementTime,
                    AllocationStrategy::FirstFlow,
                    AllocationStrategy::LeasedChunkDetachOnMove,
                ] {
                    rows.push(benchmark_single_cell(workload, strategy));
                }
            }
        }
    }

    Decision7BenchmarkReport {
        rows,
        consensus_p50_rtt_ms: CONSENSUS_COMMIT_P50_MS,
        consensus_p99_rtt_ms: CONSENSUS_COMMIT_P99_MS,
        edge_entry_bytes: EDGE_TABLE_ENTRY_BYTES,
    }
}

fn benchmark_single_cell(
    w: BenchmarkWorkload,
    strategy: AllocationStrategy,
) -> StrategyBenchmarkRow {
    let steady_start = (w.lifetime_secs + w.quarantine_secs) as usize;
    let total_ticks = w.sim_duration_secs as usize;
    let steady_ticks = (total_ticks - steady_start).max(1) as f64;

    let creates_per_tick = w.create_rate_per_sec as u64;
    let egress_per_tick = ((w.create_rate_per_sec as f64) * w.egress_fraction).round() as u64;
    let non_egress_per_tick = creates_per_tick.saturating_sub(egress_per_tick);

    let mut peak_blocks_held = 0u64;
    let mut peak_edge_entries = 0u64;
    let mut steady_consensus_writes = 0u64;
    let mut total_simulated_sandboxes = 0u64;

    let mut steady_first_flows = 0u64;
    let mut steady_first_flows_waiting_consensus = 0u64;

    match strategy {
        AllocationStrategy::PlacementTime => {
            let mut active_egress_by_exit: VecDeque<u64> =
                VecDeque::from(vec![0u64; w.lifetime_secs as usize]);
            let mut active_non_egress_by_exit: VecDeque<u64> =
                VecDeque::from(vec![0u64; w.lifetime_secs as usize]);
            let mut quarantine_by_expire: VecDeque<u64> =
                VecDeque::from(vec![0u64; w.quarantine_secs as usize]);

            let mut active_blocks = 0u64;
            let mut quarantined_blocks = 0u64;

            for tick in 0..total_ticks {
                let expired = quarantine_by_expire.pop_front().unwrap_or(0);
                quarantined_blocks -= expired;

                let exiting_egress = active_egress_by_exit.pop_front().unwrap_or(0);
                let exiting_non_egress = active_non_egress_by_exit.pop_front().unwrap_or(0);
                active_blocks -= exiting_egress + exiting_non_egress;
                quarantine_by_expire.push_back(exiting_egress);
                quarantined_blocks += exiting_egress;

                active_egress_by_exit.push_back(egress_per_tick);
                active_non_egress_by_exit.push_back(non_egress_per_tick);
                active_blocks += creates_per_tick;
                total_simulated_sandboxes += creates_per_tick;

                if tick >= steady_start {
                    steady_first_flows += egress_per_tick;
                }

                let held = active_blocks + quarantined_blocks;
                peak_blocks_held = peak_blocks_held.max(held);
                peak_edge_entries = peak_edge_entries.max(active_blocks);
            }
        }
        AllocationStrategy::FirstFlow => {
            let mut active_egress_by_exit: VecDeque<u64> =
                VecDeque::from(vec![0u64; w.lifetime_secs as usize]);
            let mut quarantine_by_expire: VecDeque<u64> =
                VecDeque::from(vec![0u64; w.quarantine_secs as usize]);

            let mut active_blocks = 0u64;
            let mut quarantined_blocks = 0u64;

            for tick in 0..total_ticks {
                let expired = quarantine_by_expire.pop_front().unwrap_or(0);
                quarantined_blocks -= expired;

                let exiting_egress = active_egress_by_exit.pop_front().unwrap_or(0);
                active_blocks -= exiting_egress;
                quarantine_by_expire.push_back(exiting_egress);
                quarantined_blocks += exiting_egress;

                active_egress_by_exit.push_back(egress_per_tick);
                active_blocks += egress_per_tick;
                total_simulated_sandboxes += creates_per_tick;

                if tick >= steady_start {
                    steady_consensus_writes += egress_per_tick;
                    steady_first_flows += egress_per_tick;
                    steady_first_flows_waiting_consensus += egress_per_tick;
                }

                let held = active_blocks + quarantined_blocks;
                peak_blocks_held = peak_blocks_held.max(held);
                peak_edge_entries = peak_edge_entries.max(active_blocks);
            }
        }
        AllocationStrategy::LeasedChunkDetachOnMove => {
            let workers = w.worker_count as usize;
            let chunk = w.chunk_size_blocks as u64;
            let low_watermark = (chunk / 4).max(1);

            struct WorkerChunkState {
                chunks_leased: u64,
                local_free: u64,
                local_active: u64,
                local_quarantined: u64,
                active_by_exit: VecDeque<u64>,
                quarantine_by_expire: VecDeque<u64>,
            }

            let mut worker_states: Vec<WorkerChunkState> = (0..workers)
                .map(|_| WorkerChunkState {
                    chunks_leased: 1,
                    local_free: chunk,
                    local_active: 0,
                    local_quarantined: 0,
                    active_by_exit: VecDeque::from(vec![0u64; w.lifetime_secs as usize]),
                    quarantine_by_expire: VecDeque::from(vec![0u64; w.quarantine_secs as usize]),
                })
                .collect();

            let mut detached_by_exit: VecDeque<u64> =
                VecDeque::from(vec![0u64; w.lifetime_secs as usize]);
            let mut detached_quarantine: VecDeque<u64> =
                VecDeque::from(vec![0u64; w.quarantine_secs as usize]);
            let mut returning_chunk_blocks_quarantine: VecDeque<u64> =
                VecDeque::from(vec![0u64; w.quarantine_secs as usize]);

            let mut total_chunks_leased = workers as u64;
            let mut total_detached_active = 0u64;
            let mut total_detached_quarantined = 0u64;
            let mut total_returning_chunk_quarantined = 0u64;

            let move_prob_per_sec = w.move_rate_per_min / 60.0;
            let mut drain_cursor = 0usize;
            let mut rr_worker = 0usize;
            let mut move_frac_accum = 0.0f64;

            for tick in 0..total_ticks {
                total_detached_quarantined -= detached_quarantine.pop_front().unwrap_or(0);
                total_returning_chunk_quarantined -=
                    returning_chunk_blocks_quarantine.pop_front().unwrap_or(0);

                let exiting_detached = detached_by_exit.pop_front().unwrap_or(0);
                total_detached_active -= exiting_detached;
                detached_quarantine.push_back(exiting_detached);
                total_detached_quarantined += exiting_detached;

                let mut total_local_active = 0u64;
                for ws in &mut worker_states {
                    let q_exp = ws.quarantine_by_expire.pop_front().unwrap_or(0);
                    ws.local_quarantined -= q_exp;
                    ws.local_free += q_exp;

                    let exiting = ws.active_by_exit.pop_front().unwrap_or(0);
                    ws.local_active -= exiting;
                    ws.quarantine_by_expire.push_back(exiting);
                    ws.local_quarantined += exiting;

                    total_local_active += ws.local_active;
                }

                let base_per_worker = egress_per_tick / (workers as u64);
                let rem = (egress_per_tick % (workers as u64)) as usize;
                let mut chunk_leases_this_tick = 0u64;
                let mut sync_waits_this_tick = 0u64;

                for i in 0..workers {
                    let idx = (rr_worker + i) % workers;
                    let add = base_per_worker + if i < rem { 1 } else { 0 };
                    let ws = &mut worker_states[idx];
                    if add > 0 {
                        if ws.local_free < add {
                            let deficit = add - ws.local_free;
                            let need_chunks = deficit.div_ceil(chunk);
                            ws.chunks_leased += need_chunks;
                            ws.local_free += need_chunks * chunk;
                            total_chunks_leased += need_chunks;
                            chunk_leases_this_tick += need_chunks;
                            sync_waits_this_tick += need_chunks;
                        }
                        ws.local_free -= add;
                        ws.local_active += add;
                        if ws.local_free < low_watermark {
                            ws.chunks_leased += 1;
                            ws.local_free += chunk;
                            total_chunks_leased += 1;
                            chunk_leases_this_tick += 1;
                        }
                    }
                    ws.active_by_exit.push_back(add);
                    total_local_active += add;
                }
                rr_worker = (rr_worker + rem) % workers;
                total_simulated_sandboxes += creates_per_tick;

                move_frac_accum += (total_local_active as f64) * move_prob_per_sec;
                let moves_this_tick = (move_frac_accum.floor() as u64).min(total_local_active);
                move_frac_accum -= moves_this_tick as f64;

                let mut detached_this_tick = 0u64;
                if moves_this_tick > 0 {
                    let mut remaining = moves_this_tick;
                    for i in 0..workers {
                        if remaining == 0 {
                            break;
                        }
                        let idx = (tick + i) % workers;
                        let ws = &mut worker_states[idx];
                        if ws.local_active == 0 {
                            continue;
                        }
                        let take = remaining.min(ws.local_active);
                        let mut to_strip = take;
                        for bucket in ws.active_by_exit.iter_mut().rev() {
                            if to_strip == 0 {
                                break;
                            }
                            let s = to_strip.min(*bucket);
                            *bucket -= s;
                            to_strip -= s;
                        }
                        ws.local_active -= take;
                        detached_this_tick += take;
                        remaining -= take;
                    }
                }

                let mut drain_chunk_writes = 0u64;
                let mut drained_chunk_blocks_to_quarantine = 0u64;
                if tick > 0 && tick % 10 == 0 {
                    let ws = &mut worker_states[drain_cursor % workers];
                    drain_cursor += 1;

                    let live_on_drained = ws.local_active;
                    detached_this_tick += live_on_drained;
                    drained_chunk_blocks_to_quarantine = ws.local_quarantined;
                    total_chunks_leased -= ws.chunks_leased;
                    drain_chunk_writes = 1;

                    ws.chunks_leased = 1;
                    ws.local_free = chunk;
                    ws.local_active = 0;
                    ws.local_quarantined = 0;
                    ws.active_by_exit.iter_mut().for_each(|v| *v = 0);
                    ws.quarantine_by_expire.iter_mut().for_each(|v| *v = 0);
                    total_chunks_leased += 1;
                    drain_chunk_writes += 1;
                }

                detached_by_exit.push_back(0);
                let rem_idx = (w.lifetime_secs as usize / 2).min(detached_by_exit.len() - 1);
                detached_by_exit[rem_idx] += detached_this_tick;
                total_detached_active += detached_this_tick;

                returning_chunk_blocks_quarantine.push_back(drained_chunk_blocks_to_quarantine);
                total_returning_chunk_quarantined += drained_chunk_blocks_to_quarantine;

                if tick >= steady_start {
                    steady_consensus_writes +=
                        chunk_leases_this_tick + detached_this_tick + drain_chunk_writes;
                    steady_first_flows += egress_per_tick;
                    steady_first_flows_waiting_consensus += sync_waits_this_tick;
                }

                let held = total_chunks_leased * chunk
                    + total_detached_active
                    + total_detached_quarantined
                    + total_returning_chunk_quarantined;
                peak_blocks_held = peak_blocks_held.max(held);

                let edge_entries = total_chunks_leased + total_detached_active;
                peak_edge_entries = peak_edge_entries.max(edge_entries);
            }
        }
    }

    let measured_cpu_ns_per_op =
        measure_strategy_cpu_ns(strategy, w.cpu_bench_ops, w.egress_fraction);

    let peak_ipv4_addresses = peak_blocks_held.div_ceil(w.blocks_per_ip as u64);
    let consensus_writes_per_sec = (steady_consensus_writes as f64) / steady_ticks;

    let wait_ratio = if steady_first_flows > 0 {
        (steady_first_flows_waiting_consensus as f64) / (steady_first_flows as f64)
    } else {
        0.0
    };
    let cpu_ms = measured_cpu_ns_per_op / 1_000_000.0;
    let modeled_first_flow_p50_ms = if wait_ratio >= 0.50 {
        CONSENSUS_COMMIT_P50_MS + cpu_ms
    } else {
        cpu_ms
    };
    let modeled_first_flow_p99_ms = if wait_ratio >= 0.01 {
        CONSENSUS_COMMIT_P99_MS + cpu_ms
    } else {
        cpu_ms
    };

    StrategyBenchmarkRow {
        workload: w,
        strategy,
        peak_ipv4_addresses,
        peak_blocks_held,
        consensus_writes_per_sec,
        modeled_first_flow_p50_ms,
        modeled_first_flow_p99_ms,
        edge_table_entries: peak_edge_entries,
        edge_table_bytes: peak_edge_entries * EDGE_TABLE_ENTRY_BYTES,
        measured_cpu_ns_per_op,
        simulated_sandboxes: total_simulated_sandboxes,
    }
}

fn measure_strategy_cpu_ns(strategy: AllocationStrategy, ops: u32, egress_fraction: f64) -> f64 {
    let mut alloc = PortBlockAllocator::new(PoolConfig {
        quarantine_ms: 1_000,
        ..PoolConfig::default()
    })
    .unwrap();
    for i in 0..64u8 {
        alloc
            .register_address(PoolId::Shared, Ipv4Addr::new(198, 51, 100, i), 1)
            .unwrap();
    }

    let egress_threshold = (egress_fraction * 100.0).round() as u32;
    let start = Instant::now();
    let mut checksum = 0u64;

    match strategy {
        AllocationStrategy::PlacementTime => {
            for i in 0..ops {
                let sid = JobId::new(1, i as u64 + 1);
                let now_ms = (i as u64) * 2;
                let grant = alloc.allocate_block(PoolId::Shared, sid, now_ms).unwrap();
                let was_used = (i % 100) < egress_threshold;
                if was_used {
                    checksum ^= alloc
                        .lookup_owner(grant.public_ip, grant.first_port())
                        .map_or(0, |s| s.sequence);
                }
                let released = alloc.release_sandbox_blocks(sid, was_used, now_ms + 1);
                checksum ^= released.len() as u64;
            }
        }
        AllocationStrategy::FirstFlow => {
            for i in 0..ops {
                let was_used = (i % 100) < egress_threshold;
                if was_used {
                    let sid = JobId::new(1, i as u64 + 1);
                    let now_ms = (i as u64) * 2;
                    let grant = alloc.allocate_block(PoolId::Shared, sid, now_ms).unwrap();
                    checksum ^= alloc
                        .lookup_owner(grant.public_ip, grant.first_port())
                        .map_or(0, |s| s.sequence);
                    let released = alloc.release_sandbox_blocks(sid, true, now_ms + 1);
                    checksum ^= released.len() as u64;
                }
            }
        }
        AllocationStrategy::LeasedChunkDetachOnMove => {
            let mut local_free: VecDeque<u16> = (0..1024u16).collect();
            let mut local_owners = [0u64; 1024];
            let mut detached: HashMap<u16, JobId> = HashMap::new();
            for i in 0..ops {
                let was_used = (i % 100) < egress_threshold;
                if was_used {
                    let sid = JobId::new(1, i as u64 + 1);
                    let blk = local_free.pop_front().unwrap();
                    local_owners[blk as usize] = sid.sequence;
                    if i % 50 == 0 {
                        detached.insert(blk, sid);
                        checksum ^= detached.get(&blk).map_or(0, |s| s.sequence);
                        detached.remove(&blk);
                    } else {
                        checksum ^= local_owners[blk as usize];
                    }
                    local_owners[blk as usize] = 0;
                    local_free.push_back(blk);
                }
            }
        }
    }

    std::hint::black_box(checksum);
    let elapsed_ns = start.elapsed().as_nanos() as f64;
    elapsed_ns / (ops.max(1) as f64)
}

impl Decision7BenchmarkReport {
    fn to_markdown_table(&self) -> String {
        let mut out = String::new();
        out.push_str("| Create Rate (/s) | Egress % | Lifetime (s) | Strategy | Peak IPv4s | Consensus Writes/s | Modeled 1st-Flow p50 / p99 (ms) | Edge Table Entries (Bytes) | Measured CPU (ns/op) |\n");
        out.push_str("|---:|---:|---:|---|---:|---:|---:|---:|---:|\n");
        for r in &self.rows {
            out.push_str(&format!(
                "| {} | {:.0}% | {} | {} | {} | {:.1} | {:.3} / {:.3} | {} ({} B) | {:.1} |\n",
                r.workload.create_rate_per_sec,
                r.workload.egress_fraction * 100.0,
                r.workload.lifetime_secs,
                r.strategy.name(),
                r.peak_ipv4_addresses,
                r.consensus_writes_per_sec,
                r.modeled_first_flow_p50_ms,
                r.modeled_first_flow_p99_ms,
                r.edge_table_entries,
                r.edge_table_bytes,
                r.measured_cpu_ns_per_op,
            ));
        }
        out
    }
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let profile = if args.iter().any(|a| a == "--quick") {
        BenchmarkProfile::Quick
    } else {
        BenchmarkProfile::Full
    };
    let report = run_decision7_benchmark(profile);
    println!("{}", report.to_markdown_table());
}
