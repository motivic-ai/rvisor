#![forbid(unsafe_code)]

//! Release benchmark for the deterministic DES fleet autoscaler backtester (#687 Section 7).
//!
//! Measures simulated-hours-per-wall-second (`sim-hours/sec`) and discrete events per second
//! (`events/sec`) on the canonical 24-hour `diurnal_traffic` fleet trace driving the real
//! sans-I/O `AutoscalerCore`.

use std::hint::black_box;
use std::time::Instant;

use rvisor_infra_autoscaler::{AutoscalerCoreConfig, DesSimulator, WorkloadScenario};

fn main() {
    const SEED: u64 = 0x0687_2026;
    const WARMUP_ITERS: usize = 3;
    const MEASURED_ITERS: usize = 25;

    let scenario = WorkloadScenario::diurnal_traffic(SEED);
    let config = AutoscalerCoreConfig {
        headroom_bps: 2_500,
        idle_scale_down_cooldown_ms: 300_000,
        idle_drain_timeout_ms: 60_000,
        max_scale_down_per_tick: 4,
        min_active_workers: 2,
        allow_spot_to_on_demand_fallback: false,
    };

    let sim_hours_per_run = (scenario.horizon_ms as f64) / 3_600_000.0;

    // Warmup + reference digest capture.
    let reference = DesSimulator::run_scenario(&scenario, config.clone(), SEED);
    for _ in 1..WARMUP_ITERS {
        let card = DesSimulator::run_scenario(&scenario, config.clone(), SEED);
        assert_eq!(card.state_digest, reference.state_digest);
        black_box(card);
    }

    let mut per_iter_secs = Vec::with_capacity(MEASURED_ITERS);
    let total_start = Instant::now();
    for _ in 0..MEASURED_ITERS {
        let t0 = Instant::now();
        let card = DesSimulator::run_scenario(&scenario, config.clone(), SEED);
        let dt = t0.elapsed().as_secs_f64();
        assert_eq!(
            card.state_digest, reference.state_digest,
            "non-deterministic DES state_digest detected during benchmark"
        );
        black_box(&card);
        per_iter_secs.push(dt);
    }
    let total_elapsed_secs = total_start.elapsed().as_secs_f64();

    per_iter_secs.sort_by(|a, b| a.total_cmp(b));
    let p50_secs = per_iter_secs[MEASURED_ITERS / 2];
    let p99_secs = per_iter_secs[(MEASURED_ITERS * 99) / 100];
    let mean_secs = total_elapsed_secs / (MEASURED_ITERS as f64);

    let total_sim_hours = sim_hours_per_run * (MEASURED_ITERS as f64);
    let sim_hours_per_sec = total_sim_hours / total_elapsed_secs;
    let p50_sim_hours_per_sec = sim_hours_per_run / p50_secs;

    let total_events = (reference.total_events_processed as f64) * (MEASURED_ITERS as f64);
    let events_per_sec = total_events / total_elapsed_secs;

    println!("=== rvisor-infra-autoscaler DES backtester release benchmark (#687 Section 7) ===");
    println!(
        "Scenario: {} | horizon={:.1}h | jobs={} | events/run={} | peak_workers={} | digest=0x{:016x}",
        scenario.name,
        sim_hours_per_run,
        reference.total_jobs,
        reference.total_events_processed,
        reference.peak_workers,
        reference.state_digest
    );
    println!(
        "Iterations: {} measured ({} warmup) | Determinism: PASS (all digests identical)",
        MEASURED_ITERS, WARMUP_ITERS
    );
    println!(
        "24h trace latency: mean={:.3} ms | p50={:.3} ms | p99={:.3} ms",
        mean_secs * 1_000.0,
        p50_secs * 1_000.0,
        p99_secs * 1_000.0
    );
    println!(
        "Throughput: {:.1} sim-hours/sec (p50: {:.1} sim-hours/sec) | {:.0} events/sec",
        sim_hours_per_sec, p50_sim_hours_per_sec, events_per_sec
    );
}
