#![forbid(unsafe_code)]

//! Committed reproducible release benchmark for `rvisor-infra-scheduler` M5 C3/C4 (`Issue #51`).
//!
//! Run with:
//! ```sh
//! cargo bench -p rvisor-infra-scheduler --bench plugin_host
//! ```
//!
//! Measures in `--release` on the exact production `WorkerTable`, `ReservationTracker`,
//! `BUILTIN_STAGES`, and Wasmtime `PluginHost` (fuel metering ON, 4 MiB `StoreLimits`):
//! 1. Copy-per-call cost into Wasm linear memory for 1,000 and 20,000 workers (`1.28 MiB`).
//! 2. Batch placement latency & throughput for batch sizes `B ∈ {1, 64, 512}` over
//!    `W ∈ {1_000, 20_000}` workers: Native Rust vs Wasmtime `pack` vs Wasmtime `spread`
//!    (in both production sampled `k=32` mode and exact full-scan `k=0` mode), plus an
//!    `OnDemand` reclaimable-scrubbing arm (`W=20_000, B=64, k=32`).
//! 3. Live atomic swap latency (`pack` <-> `spread`), cold module compilation, and
//!    first-batch post-swap latency (verifying pre-touch eliminates minor page-fault spikes).
//! 4. Adversarial `OutOfFuel` trap containment latency (`infinite_loop.wasm`).

use std::hint::black_box;
use std::time::{Duration, Instant};

use rvisor_infra_scheduler::{
    BatchPlacementRequest, BuiltinPolicy, CompiledPlugin, DEFAULT_FUEL_BUDGET, FallbackReason,
    MAX_PLUGIN_MEMORY_BYTES, PluginHost, PluginHostConfig, PluginInstance, ReservationTracker,
    WorkerHostMeta, WorkerRow, WorkerTable, build_infinite_loop_wasm, build_pack_plugin_wasm,
    build_spread_plugin_wasm, builtin_pack_plugin, builtin_spread_plugin, place_batch_native,
};
use rvisor_protocol::{
    AffinityHint, BlobClass, BlobTag, CreateFlags, CreateMode, HashAlgorithm, HostArch,
    JobCreateRequest, JobId, JobKind, JobTier, PreemptionOutcome, RECORD_VERSION,
};

fn build_fleet(worker_count: usize, now: Instant) -> (WorkerTable, ReservationTracker) {
    let exp = now + Duration::from_secs(3600);
    let meta = WorkerHostMeta::compliant(HostArch::X86_64, exp);
    let mut table = WorkerTable::with_capacity(worker_count);
    for i in 0..worker_count {
        let wid = (i as u64) + 1;
        let used_cpu = ((i % 8) as u32) * 1000;
        let used_mem = ((i % 8) as u32) * 2048;
        table.upsert(
            WorkerRow {
                worker_id: wid,
                lease_term: 1,
                last_telemetry_ms: 1000,
                shape_class: 1,
                az_id: (i % 6) as u32 + 1,
                vpc_id: (i % 16) as u32 + 1,
                reclaim_notice_ms: if i % 3 == 0 { 120_000 } else { 0 },
                free_cpu_millis: 16_000 - used_cpu,
                free_memory_mib: 32_768 - used_mem,
                total_cpu_millis: 16_000,
                total_memory_mib: 32_768,
                active_jobs: (i % 8) as u32,
                region_id: (i % 3) as u16 + 1,
                reclaimable: u8::from(i % 3 == 0),
                draining: u8::from(i % 97 == 0),
            },
            meta,
        );
    }
    table.refresh_host_eligibility(now);
    table.sync_soa_bytes();

    let mut reservations = ReservationTracker::new(0);
    let res_count = (worker_count / 20).clamp(8, 256);
    for i in 0..res_count {
        let wid = ((i * 17) % worker_count) as u64 + 1;
        reservations.record(wid, JobId::new(0, 1_000_000 + i as u64), 500, 512);
    }
    (table, reservations)
}

fn build_requests(
    batch_size: usize,
    worker_count: usize,
    tier: JobTier,
) -> Vec<BatchPlacementRequest> {
    let mut reqs = Vec::with_capacity(batch_size);
    for i in 0..batch_size {
        let mut req_id = [0u8; 16];
        req_id[0..8].copy_from_slice(&(i as u64 + 1).to_le_bytes());
        let affinity_hint = if i % 4 == 0 {
            AffinityHint {
                worker_id: ((i * 13) % worker_count) as u64 + 1,
                az_id: (i % 6) as u32 + 1,
                region_id: (i % 3) as u16 + 1,
                flags: 0,
            }
        } else {
            AffinityHint::default()
        };
        let req = JobCreateRequest {
            gpu_count: 0,
            gpu_kind: rvisor_protocol::GpuKind::ANY,
            record_version: RECORD_VERSION,
            blob_tag: BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index),
            kind: JobKind::Sandbox,
            runtime: rvisor_protocol::JobRuntime::Rvisor,
            shape_class: 1,
            tenant_id: (i % 16) as u64 + 1,
            request_id: req_id,
            manifest_digest: [0u8; 32],
            spec_digest: [0xAB; 32],
            cpu_millis: 500,
            memory_mib: 512,
            deadline_unix_ms: 9_999_999_999_999,
            flags: CreateFlags::new(CreateMode::Create, tier, PreemptionOutcome::Move, false),
            policy_id: 1,
            affinity_hint,
            job_id: JobId::ZERO,
            batch_start_deadline_unix_ms: 0,
            expected_incarnation: 0,
            environment_id: 0,
            mesh_ids: [0; 4],
            attribution_id: [0; 16],
            origin_request_id: [0; 16],
        };
        let mut b_req = BatchPlacementRequest::new(JobId::new(0, i as u64 + 1), req);
        if i % 16 == 0 {
            b_req = b_req.with_excluded(vec![((i * 7) % worker_count) as u64 + 1]);
        }
        reqs.push(b_req);
    }
    reqs
}

fn percentile_us(samples_ns: &mut [u64], pct: f64) -> f64 {
    samples_ns.sort_unstable();
    let idx = (((samples_ns.len() - 1) as f64) * pct).round() as usize;
    (samples_ns[idx.min(samples_ns.len() - 1)] as f64) / 1_000.0
}

fn measure_samples<F: FnMut()>(warmup: usize, iters: usize, mut f: F) -> (f64, f64) {
    for _ in 0..warmup {
        f();
    }
    let mut samples = Vec::with_capacity(iters);
    for _ in 0..iters {
        let t0 = Instant::now();
        f();
        samples.push(t0.elapsed().as_nanos() as u64);
    }
    let p50 = percentile_us(&mut samples, 0.50);
    let p99 = percentile_us(&mut samples, 0.99);
    (p50, p99)
}

fn main() {
    let now = Instant::now();
    let seed = 0x5EED_C0DE_0000_0001u64;

    println!("=== rvisor-infra-scheduler M5 C3/C4 plugin host release benchmark ===");
    println!(
        "ABI: 64 B/worker SoA | Fuel metering: ON (budget={DEFAULT_FUEL_BUDGET}) | Memory cap: {} MiB",
        MAX_PLUGIN_MEMORY_BYTES / (1024 * 1024)
    );

    // 0. Bit-exact determinism verification before timing.
    {
        let (t1k, r1k) = build_fleet(1_000, now);
        let reqs64 = build_requests(64, 1_000, JobTier::Spot);
        for (policy, compiled) in [
            (BuiltinPolicy::Pack, builtin_pack_plugin()),
            (BuiltinPolicy::Spread, builtin_spread_plugin()),
        ] {
            let cfg = PluginHostConfig {
                sample_k: 32,
                fallback_policy: policy,
                trace_enabled: true,
                recording_enabled: false,
                ..Default::default()
            };
            let host = PluginHost::with_compiled(cfg, compiled.clone()).expect("init host");
            let wasm = host.place_batch(&t1k, &r1k, &reqs64, seed, now);
            let native = place_batch_native(
                &t1k,
                &r1k,
                &reqs64,
                seed,
                1,
                now,
                policy,
                32,
                true,
                FallbackReason::None,
            );
            assert_eq!(
                wasm.decisions, native.decisions,
                "determinism verification failed for {policy:?}"
            );
        }
        println!(
            "Determinism check: PASS (Native == Wasmtime pack & spread bit-for-bit, W=1000, B=64, k=32)"
        );
    }

    // 1. Copy-per-call cost into Wasmtime linear memory.
    println!("\n[1] Linear-Memory Worker-Table Copy Cost (64 B/worker SoA)");
    for &w in &[1_000usize, 20_000] {
        let (table, _) = build_fleet(w, now);
        let mut inst = PluginInstance::instantiate(
            builtin_pack_plugin().clone(),
            MAX_PLUGIN_MEMORY_BYTES,
            true,
        )
        .expect("instantiate pack");
        let bytes = table.soa_byte_len();
        let iters = if w == 20_000 { 2_000 } else { 10_000 };
        let (p50, p99) = measure_samples(200, iters, || {
            black_box(inst.copy_worker_table_only(&table));
        });
        let gbps = (bytes as f64) / (p50 * 1_000.0); // bytes / ns = GB/s
        println!(
            "  W={w:>6} ({:>7} B = {:>6.1} KiB): p50={p50:>7.2} us | p99={p99:>7.2} us | bw={gbps:>6.1} GB/s",
            bytes,
            (bytes as f64) / 1024.0
        );
    }

    // 2. End-to-end batch placement: Sampled k=32 (production 1M/s mode).
    println!(
        "\n[2] Batch Placement — Production Sampled Mode (k=32 + sticky fast-path, Fuel ON, full copy + host verify)"
    );
    println!(
        "  {:>6} {:>4} | {:>18} | {:>20} | {:>20} | {:>9}",
        "W", "B", "Native pack", "Wasmtime pack", "Wasmtime spread", "WT/Native"
    );
    for &w in &[1_000usize, 20_000] {
        let (table, reservations) = build_fleet(w, now);
        for &b in &[1usize, 64, 512] {
            let reqs = build_requests(b, w, JobTier::Spot);
            let iters = match (w, b) {
                (20_000, 512) => 200,
                (20_000, _) => 400,
                (_, 512) => 300,
                _ => 600,
            };
            let cfg_pack = PluginHostConfig {
                sample_k: 32,
                fallback_policy: BuiltinPolicy::Pack,
                trace_enabled: true,
                recording_enabled: false,
                ..Default::default()
            };
            let cfg_spread = PluginHostConfig {
                sample_k: 32,
                fallback_policy: BuiltinPolicy::Spread,
                trace_enabled: true,
                recording_enabled: false,
                ..Default::default()
            };
            let host_pack = PluginHost::with_builtin_pack(cfg_pack).expect("pack host");
            let host_spread = PluginHost::with_builtin_spread(cfg_spread).expect("spread host");

            let (nat_p50, _nat_p99) = measure_samples(30, iters, || {
                let res = place_batch_native(
                    &table,
                    &reservations,
                    &reqs,
                    seed,
                    1,
                    now,
                    BuiltinPolicy::Pack,
                    32,
                    true,
                    FallbackReason::None,
                );
                black_box(res.trace.placed_count);
            });
            let (wtp_p50, _wtp_p99) = measure_samples(30, iters, || {
                let res = host_pack.place_batch(&table, &reservations, &reqs, seed, now);
                black_box(res.trace.placed_count);
            });
            let (wts_p50, _wts_p99) = measure_samples(30, iters, || {
                let res = host_spread.place_batch(&table, &reservations, &reqs, seed, now);
                black_box(res.trace.placed_count);
            });

            let nat_kps = (b as f64) / (nat_p50 * 1e-3); // k pl/s
            let wtp_kps = (b as f64) / (wtp_p50 * 1e-3);
            let wts_kps = (b as f64) / (wts_p50 * 1e-3);
            let ratio = wtp_p50 / nat_p50;
            println!(
                "  {w:>6} {b:>4} | {nat_p50:>7.2} us ({nat_kps:>6.1}k/s) | {wtp_p50:>7.2} us ({wtp_kps:>6.1}k/s) | {wts_p50:>7.2} us ({wts_kps:>6.1}k/s) | {ratio:>8.2}x"
            );
        }
    }

    // 2b. OnDemand reclaimable-scrubbing overhead (33% of 20k workers = 6,667 reclaimable scrubbed/call).
    println!(
        "\n[2b] OnDemand Reclaimable-Scrubbing Overhead (W=20000, B=64, k=32, 6667 reclaimable scrubbed/call)"
    );
    {
        let (table, reservations) = build_fleet(20_000, now);
        let od_reqs = build_requests(64, 20_000, JobTier::OnDemand);
        let cfg_pack = PluginHostConfig {
            sample_k: 32,
            fallback_policy: BuiltinPolicy::Pack,
            trace_enabled: true,
            recording_enabled: false,
            ..Default::default()
        };
        let cfg_spread = PluginHostConfig {
            sample_k: 32,
            fallback_policy: BuiltinPolicy::Spread,
            trace_enabled: true,
            recording_enabled: false,
            ..Default::default()
        };
        let host_pack = PluginHost::with_builtin_pack(cfg_pack).expect("pack host");
        let host_spread = PluginHost::with_builtin_spread(cfg_spread).expect("spread host");

        // Verify zero OnDemand placements land on reclaimable workers.
        let check = host_pack.place_batch(&table, &reservations, &od_reqs, seed, now);
        for d in &check.decisions {
            if let Some(wid) = d.worker_id {
                assert!(
                    !table.row_by_id(wid).unwrap().is_reclaimable(),
                    "OnDemand placed onto reclaimable worker {wid}"
                );
            }
        }

        let (nat_p50, _) = measure_samples(30, 400, || {
            let res = place_batch_native(
                &table,
                &reservations,
                &od_reqs,
                seed,
                1,
                now,
                BuiltinPolicy::Pack,
                32,
                true,
                FallbackReason::None,
            );
            black_box(res.trace.placed_count);
        });
        let (wtp_p50, _) = measure_samples(30, 400, || {
            let res = host_pack.place_batch(&table, &reservations, &od_reqs, seed, now);
            black_box(res.trace.placed_count);
        });
        let (wts_p50, _) = measure_samples(30, 400, || {
            let res = host_spread.place_batch(&table, &reservations, &od_reqs, seed, now);
            black_box(res.trace.placed_count);
        });
        let nat_kps = 64.0 / (nat_p50 * 1e-3);
        let wtp_kps = 64.0 / (wtp_p50 * 1e-3);
        let wts_kps = 64.0 / (wts_p50 * 1e-3);
        let ratio = wtp_p50 / nat_p50;
        println!(
            "  {:>6} {:>4} | {:>18} | {:>20} | {:>20} | {:>9}",
            "W", "B", "Native pack", "Wasmtime pack", "Wasmtime spread", "WT/Native"
        );
        println!(
            "  {:>6} {:>4} | {nat_p50:>7.2} us ({nat_kps:>6.1}k/s) | {wtp_p50:>7.2} us ({wtp_kps:>6.1}k/s) | {wts_p50:>7.2} us ({wts_kps:>6.1}k/s) | {ratio:>8.2}x",
            20_000, 64
        );
    }

    // 3. End-to-end batch placement: Exact Full Scan (k=0).
    println!("\n[3] Batch Placement — Exact Full Scan (k=0, Fuel ON, full copy + host verify)");
    println!(
        "  {:>6} {:>4} | {:>18} | {:>20} | {:>20} | {:>9}",
        "W", "B", "Native pack", "Wasmtime pack", "Wasmtime spread", "WT/Native"
    );
    for &(w, b, iters) in &[
        (1_000usize, 1usize, 500usize),
        (1_000, 64, 150),
        (1_000, 512, 40),
        (20_000, 1, 150),
        (20_000, 64, 20),
    ] {
        let (table, reservations) = build_fleet(w, now);
        let reqs = build_requests(b, w, JobTier::Spot);
        let cfg_pack = PluginHostConfig {
            sample_k: 0,
            fuel_budget: 200_000_000,
            fallback_policy: BuiltinPolicy::Pack,
            trace_enabled: true,
            recording_enabled: false,
            ..Default::default()
        };
        let cfg_spread = PluginHostConfig {
            sample_k: 0,
            fuel_budget: 200_000_000,
            fallback_policy: BuiltinPolicy::Spread,
            trace_enabled: true,
            recording_enabled: false,
            ..Default::default()
        };
        let host_pack = PluginHost::with_builtin_pack(cfg_pack).expect("pack host");
        let host_spread = PluginHost::with_builtin_spread(cfg_spread).expect("spread host");

        let (nat_p50, _) = measure_samples(5, iters, || {
            let res = place_batch_native(
                &table,
                &reservations,
                &reqs,
                seed,
                1,
                now,
                BuiltinPolicy::Pack,
                0,
                true,
                FallbackReason::None,
            );
            black_box(res.trace.placed_count);
        });
        let (wtp_p50, _) = measure_samples(5, iters, || {
            let res = host_pack.place_batch(&table, &reservations, &reqs, seed, now);
            black_box(res.trace.placed_count);
        });
        let (wts_p50, _) = measure_samples(5, iters, || {
            let res = host_spread.place_batch(&table, &reservations, &reqs, seed, now);
            black_box(res.trace.placed_count);
        });

        let nat_kps = (b as f64) / (nat_p50 * 1e-3);
        let wtp_kps = (b as f64) / (wtp_p50 * 1e-3);
        let wts_kps = (b as f64) / (wts_p50 * 1e-3);
        let ratio = wtp_p50 / nat_p50;
        println!(
            "  {w:>6} {b:>4} | {nat_p50:>7.2} us ({nat_kps:>6.1}k/s) | {wtp_p50:>7.2} us ({wtp_kps:>6.1}k/s) | {wts_p50:>7.2} us ({wts_kps:>6.1}k/s) | {ratio:>8.2}x"
        );
    }

    // 4. Cold compile + live atomic swap latency (`pack` <-> `spread`).
    println!("\n[4] Cold Compilation & Live Atomic Plugin Swap (`pack` <-> `spread`)");
    let pack_bytes = build_pack_plugin_wasm();
    let spread_bytes = build_spread_plugin_wasm();
    let (compile_p50, compile_p99) = measure_samples(3, 25, || {
        black_box(CompiledPlugin::compile("spread", &spread_bytes).expect("compile"));
    });
    println!(
        "  Cold Module::new (spread.wasm, {} B): p50={compile_p50:>7.2} us | p99={compile_p99:>7.2} us",
        spread_bytes.len()
    );
    println!(
        "  Built-in Wasm binary sizes: pack.wasm={} B, spread.wasm={} B",
        pack_bytes.len(),
        spread_bytes.len()
    );

    let (table20k, res20k) = build_fleet(20_000, now);
    let reqs64 = build_requests(64, 20_000, JobTier::Spot);
    let swap_host = PluginHost::with_builtin_pack(PluginHostConfig {
        sample_k: 32,
        ..Default::default()
    })
    .expect("swap host");
    // Prime the host's high-water working-set size (W=20k, B=64) so live swap pre-grows and
    // pre-touches the full 20k-worker linear memory footprint off the hot path.
    let _ = swap_host.place_batch(&table20k, &res20k, &reqs64, seed, now);
    let mut toggle = false;
    let (swap_p50, swap_p99) = measure_samples(10, 100, || {
        toggle = !toggle;
        let v = if toggle {
            swap_host.swap_builtin_spread().expect("swap spread")
        } else {
            swap_host.swap_builtin_pack().expect("swap pack")
        };
        black_box(v);
    });
    println!(
        "  Pre-compiled live swap (instantiate + pre-grow 20k + pre-touch + atomic flip): p50={swap_p50:>7.2} us | p99={swap_p99:>7.2} us"
    );

    // Measure first batch immediately after pre-touched swap (confirming zero page-fault spike).
    let (first_batch_p50, first_batch_p99) = measure_samples(5, 50, || {
        swap_host.swap_builtin_spread().expect("swap");
        let res = swap_host.place_batch(&table20k, &res20k, &reqs64, seed, now);
        black_box(res.trace.placed_count);
    });
    println!(
        "  Swap + immediate first batch (W=20k, B=64, k=32): p50={first_batch_p50:>7.2} us | p99={first_batch_p99:>7.2} us"
    );

    // 5. Adversarial OutOfFuel trap containment latency.
    println!("\n[5] Adversarial Infinite-Loop Containment (`OutOfFuel` Trap + Fallback)");
    let (t1k, r1k) = build_fleet(1_000, now);
    let req1 = build_requests(1, 1_000, JobTier::Spot);
    let loop_plugin = CompiledPlugin::compile("infinite_loop", &build_infinite_loop_wasm())
        .expect("compile loop");
    for &fuel in &[100_000u64, 1_000_000] {
        let host = PluginHost::with_compiled(
            PluginHostConfig {
                fuel_budget: fuel,
                sample_k: 32,
                ..Default::default()
            },
            loop_plugin.clone(),
        )
        .expect("loop host");
        let (p50, p99) = measure_samples(5, 50, || {
            let res = host.place_batch(&t1k, &r1k, &req1, seed, now);
            assert_eq!(res.trace.batch_fallback_reason, FallbackReason::OutOfFuel);
            black_box(res.decisions[0].worker_id);
        });
        println!("  fuel={fuel:>9}: trap + reset + fallback p50={p50:>7.2} us | p99={p99:>7.2} us");
    }
}
