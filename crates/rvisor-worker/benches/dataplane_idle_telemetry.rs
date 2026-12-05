#![forbid(unsafe_code)]

//! Benchmark for Wave 3B D3 (`#2891` + `#3119`):
//! - `TelemetryBatch` build + wire encode + wire decode latency across 0, 64, 512, and 2,048
//!   active jobs, comparing empty `job_activity` vs populated `job_activity` in the same run.
//! - `JobActivityTracker::observe_network_frames` + `snapshot` throughput across job counts.

use std::hint::black_box;
use std::time::{Duration, Instant};

use rvisor_protocol::{JobId, LeaseTerm, WorkerMessage};
use rvisor_worker::{
    JobActivityTracker, TelemetrySnapshotInput, WatermarkTracker, WorkerLocality,
    build_telemetry_batch,
};

const JOB_COUNTS: &[usize] = &[0, 64, 512, 2_048];
const WARMUP_ITERS: usize = 64;
const SAMPLE_ITERS: usize = 400;

fn percentile_ns(sorted: &[u64], pct: usize) -> u64 {
    if sorted.is_empty() {
        return 0;
    }
    let idx = ((sorted.len() - 1) * pct) / 100;
    sorted[idx]
}

fn measure_ns<F: FnMut()>(iters: usize, mut f: F) -> (u64, u64, u64) {
    for _ in 0..WARMUP_ITERS {
        f();
    }
    let mut samples = Vec::with_capacity(iters);
    let mut sum = 0u128;
    for _ in 0..iters {
        let t0 = Instant::now();
        f();
        let ns = t0.elapsed().as_nanos() as u64;
        sum += u128::from(ns);
        samples.push(ns);
    }
    samples.sort_unstable();
    let mean = (sum / iters.max(1) as u128) as u64;
    (
        percentile_ns(&samples, 50),
        percentile_ns(&samples, 95),
        mean,
    )
}

fn populate_trackers(active_jobs: usize) -> (WatermarkTracker, JobActivityTracker) {
    let mut watermarks = WatermarkTracker::new();
    let mut activity = JobActivityTracker::new();
    for i in 0..active_jobs {
        let job_id = JobId::new((i % 8) as u16, (i + 1) as u64);
        watermarks.record_applied(job_id);
        activity.register(job_id, 1_700_000_000_000 + i as u64);
    }
    (watermarks, activity)
}

fn bench_telemetry_roundtrip(
    label: &str,
    active_jobs: usize,
    watermarks: &WatermarkTracker,
    activity: &JobActivityTracker,
) {
    let now = Instant::now();
    let drain_deadline = now.checked_add(Duration::from_secs(30));
    let input = TelemetrySnapshotInput {
        worker_id: 42,
        lease_term: LeaseTerm(7),
        locality: WorkerLocality {
            region_id: 1,
            az_id: 2,
            vpc_id: 900,
        },
        total_cpu_millis: 64_000,
        used_cpu_millis: (active_jobs as u32).saturating_mul(25),
        total_memory_mib: 131_072,
        used_memory_mib: (active_jobs as u32).saturating_mul(32),
        active_jobs,
        pending_exits: 0,
        draining: false,
        drain_deadline,
        reclaim_notice_received: false,
        reclaim_deadline: None,
        exposure_bytes: 0,
        drain_rate_bps: 0,
        watermarks,
        job_activity: activity,
        now,
    };

    let sample_batch = build_telemetry_batch(&input);
    let sample_frame = WorkerMessage::TelemetryBatch(sample_batch)
        .encode_frame(1)
        .expect("encode telemetry batch");
    let wire_bytes = sample_frame.len();

    let (build_p50, build_p95, build_mean) = measure_ns(SAMPLE_ITERS, || {
        let batch = build_telemetry_batch(&input);
        black_box(batch);
    });

    let built_msg = WorkerMessage::TelemetryBatch(build_telemetry_batch(&input));
    let (enc_p50, enc_p95, enc_mean) = measure_ns(SAMPLE_ITERS, || {
        let wire = built_msg.encode_frame(1).expect("encode");
        black_box(wire);
    });

    let (dec_p50, dec_p95, dec_mean) = measure_ns(SAMPLE_ITERS, || {
        let decoded = WorkerMessage::decode_frame(&sample_frame).expect("decode");
        black_box(decoded);
    });

    println!(
        "{label:<22} jobs={active_jobs:>4} wire_bytes={wire_bytes:>6} | \
         build p50={build_p50:>7}ns p95={build_p95:>7}ns mean={build_mean:>7}ns | \
         encode p50={enc_p50:>7}ns p95={enc_p95:>7}ns mean={enc_mean:>7}ns | \
         decode p50={dec_p50:>7}ns p95={dec_p95:>7}ns mean={dec_mean:>7}ns"
    );
}

fn bench_network_delta_observe(active_jobs: usize) {
    let (_, mut activity) = populate_trackers(active_jobs);
    let jobs: Vec<JobId> = (0..active_jobs)
        .map(|i| JobId::new((i % 8) as u16, (i + 1) as u64))
        .collect();
    let mut tick = 1u64;
    let (p50, p95, mean) = measure_ns(SAMPLE_ITERS, || {
        let now_ms = 1_700_000_100_000 + tick;
        for &job_id in &jobs {
            black_box(activity.observe_network_frames(job_id, tick, now_ms));
        }
        tick += 1;
    });
    println!(
        "net_delta_observe      jobs={active_jobs:>4} | p50={p50:>7}ns p95={p95:>7}ns mean={mean:>7}ns"
    );
}

fn main() {
    println!("== rvisor-worker dataplane_idle_telemetry benchmark ==");
    let empty_activity = JobActivityTracker::new();
    for &jobs in JOB_COUNTS {
        let (watermarks, populated_activity) = populate_trackers(jobs);
        bench_telemetry_roundtrip("empty_job_activity", jobs, &watermarks, &empty_activity);
        if jobs > 0 {
            bench_telemetry_roundtrip(
                "populated_job_activity",
                jobs,
                &watermarks,
                &populated_activity,
            );
            bench_network_delta_observe(jobs);
        }
    }
}
