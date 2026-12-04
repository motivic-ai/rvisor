#![forbid(unsafe_code)]

//! Cross-host pager cold-fetch & `BlobProfile` (`RVBP`) prefetch benchmark
//! (Hardware Item 4 / `#139` / `#229`).
//!
//! Local mode (default, `MockS3Server` with simulated WAN RTT via `RVISOR_PAGER_RTT_MS`,
//! default `15` ms):
//! ```sh
//! cargo bench -p rvisor-worker-pager --bench cross_host_prefetch_bench
//! ```
//!
//! Remote multi-VM / S3 mode (any S3, MinIO, RustFS, or AWS endpoint):
//! ```sh
//! RVISOR_PAGER_S3_ENDPOINT=https://s3.us-east-1.amazonaws.com \
//! RVISOR_PAGER_S3_BUCKET=my-bench-bucket \
//! RVISOR_PAGER_S3_ACCESS_KEY=... \
//! RVISOR_PAGER_S3_SECRET_KEY=... \
//! cargo bench -p rvisor-worker-pager --bench cross_host_prefetch_bench
//! ```

#[allow(dead_code)]
#[path = "../tests/support/cross_host_prefetch.rs"]
mod support;

use std::env;
use std::sync::Arc;
use std::time::{Duration, Instant};

use rvisor_blob::{MockS3Server, S3Api, S3Config, S3RequestCounter, S3RequestCounts};
use rvisor_protocol::JobId;
use rvisor_worker_pager::{BlobProfile, ProfileRecordingBlobStore};

use support::*;

struct BenchBackend {
    mode_label: String,
    s3_config: S3Config,
    /// Simulated per-HTTP-request RTT (0 ms for remote S3, `RVISOR_PAGER_RTT_MS` for local MockS3).
    rtt: Duration,
    _mock_s3: Option<MockS3Server>,
    _remote_cleanup: Option<RemotePrefixCleanupGuard>,
}

fn parse_bool_env(name: &str, default: bool) -> bool {
    match env::var(name) {
        Ok(v) => matches!(
            v.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes" | "on"
        ),
        Err(_) => default,
    }
}

fn setup_bench_backend() -> BenchBackend {
    if let Ok(endpoint) = env::var("RVISOR_PAGER_S3_ENDPOINT")
        && !endpoint.trim().is_empty()
    {
        let bucket = env::var("RVISOR_PAGER_S3_BUCKET")
            .expect("RVISOR_PAGER_S3_BUCKET must be set when RVISOR_PAGER_S3_ENDPOINT is set");
        let access_key = env::var("RVISOR_PAGER_S3_ACCESS_KEY")
            .expect("RVISOR_PAGER_S3_ACCESS_KEY must be set when RVISOR_PAGER_S3_ENDPOINT is set");
        let secret_key = env::var("RVISOR_PAGER_S3_SECRET_KEY")
            .expect("RVISOR_PAGER_S3_SECRET_KEY must be set when RVISOR_PAGER_S3_ENDPOINT is set");
        let region = env::var("RVISOR_PAGER_S3_REGION").unwrap_or_else(|_| "us-east-1".to_owned());
        let raw_prefix =
            env::var("RVISOR_PAGER_S3_PREFIX").unwrap_or_else(|_| "rvisor-pager-bench/".to_owned());
        let path_style = parse_bool_env("RVISOR_PAGER_S3_PATH_STYLE", true);
        let session_token = env::var("RVISOR_PAGER_S3_SESSION_TOKEN")
            .ok()
            .filter(|s| !s.trim().is_empty());

        let base_prefix = if raw_prefix.ends_with('/') {
            raw_prefix
        } else {
            format!("{raw_prefix}/")
        };
        let run_prefix = format!("{base_prefix}{}/", unique_run_hex());

        let mut cfg = S3Config::new(endpoint.trim(), region, bucket, access_key, secret_key);
        cfg.prefix = Some(run_prefix.clone());
        cfg.path_style = path_style;
        cfg.session_token = session_token;
        cfg.connect_timeout = Duration::from_secs(10);
        cfg.io_timeout = Duration::from_secs(60);

        let cleanup_store = open_s3_store(&cfg, Duration::ZERO, None);
        let mode_label = format!(
            "remote-s3 (endpoint={}, bucket={}, prefix={}, path_style={})",
            cfg.endpoint, cfg.bucket, run_prefix, cfg.path_style
        );
        return BenchBackend {
            mode_label,
            s3_config: cfg,
            rtt: Duration::ZERO,
            _mock_s3: None,
            _remote_cleanup: Some(RemotePrefixCleanupGuard {
                store: Some(cleanup_store),
                prefix: run_prefix,
            }),
        };
    }

    let rtt_ms: u64 = env::var("RVISOR_PAGER_RTT_MS")
        .ok()
        .and_then(|v| v.trim().parse().ok())
        .unwrap_or(15);
    let mock_s3 = MockS3Server::start_with_bucket("cross-host-bench", false)
        .expect("start MockS3Server for bench");
    let cfg = S3Config::new(
        mock_s3.endpoint(),
        "us-east-1",
        "cross-host-bench",
        "AKIAEXAMPLE",
        "SECRETEXAMPLE",
    );
    BenchBackend {
        mode_label: format!("local-mock-s3 (simulated_rtt={rtt_ms}ms)"),
        s3_config: cfg,
        rtt: Duration::from_millis(rtt_ms),
        _mock_s3: Some(mock_s3),
        _remote_cleanup: None,
    }
}

fn bench_cross_host_pager_cold_vs_profile_prefetch() {
    let backend = setup_bench_backend();
    println!(
        "\n=== M4 CROSS-HOST PAGER COLD-FETCH VS RVBP PROFILE PREFETCH ({BENCH_TRIALS} TRIALS) ==="
    );
    println!("backend          : {}", backend.mode_label);
    println!(
        "workload         : 32 x 512 KiB blobs (16 MiB total), 16 x 256 KiB working set (4 MiB)"
    );
    println!("prefetch_workers : {BENCH_PREFETCH_WORKERS}");

    // Seed 32 x 512 KiB = 16 MiB total into S3 with 0ms artificial delay.
    // Working set: 16 x 256 KiB = 4 MiB scattered across 16 distinct blobs (every second blob).
    let ws_blobs = [30, 0, 16, 4, 24, 2, 20, 8, 28, 6, 18, 12, 26, 10, 22, 14];
    let seed_s3 = open_s3_store(&backend.s3_config, Duration::ZERO, None);
    let workload =
        seed_multi_blob_workload(&seed_s3, 32, 512 * 1024, &ws_blobs, 256 * 1024, 0xBE4C_0004);

    // Worker A runs once to record & upload the tenant-scoped RVBP BlobProfile to S3.
    let worker_a_s3 = Arc::new(open_s3_store(&backend.s3_config, Duration::ZERO, None));
    let worker_a = WorkerDaemonGuard::start("bench-worker-a", worker_a_s3, BENCH_PREFETCH_WORKERS)
        .expect("start Worker A");
    let store_a = worker_a
        .connect_sandbox(JobId::new(100, 1), TENANT_A)
        .expect("connect Worker A");
    let recorder = ProfileRecordingBlobStore::for_function_boot(
        store_a,
        workload.target_blob,
        WORKLOAD_KEY,
        TENANT_A,
    )
    .with_memory_tree(&workload.tree);
    read_and_verify_ranges(
        &recorder,
        &workload.tree,
        &workload.truth,
        &workload.working_set,
    );
    let (profile_blob_id, _profile) = recorder
        .finish_and_store_profile()
        .expect("Worker A persist RVBP profile");
    drop(recorder);
    drop(worker_a);

    let mut cold_times_ms = Vec::with_capacity(BENCH_TRIALS);
    let mut prefetch_total_ms = Vec::with_capacity(BENCH_TRIALS);
    let mut prefetch_phase_ms = Vec::with_capacity(BENCH_TRIALS);
    let mut prefetch_resolve_ms = Vec::with_capacity(BENCH_TRIALS);
    let mut warm_times_ms = Vec::with_capacity(BENCH_TRIALS);

    let mut last_cold_s3 = S3RequestCounts::default();
    let mut last_prefetch_s3 = S3RequestCounts::default();
    let mut last_resolve_s3 = S3RequestCounts::default();
    let mut last_warm_s3 = S3RequestCounts::default();

    for trial in 0..BENCH_TRIALS {
        // --------------------------------------------------------------------
        // Variant 1: Worker B cold (no profile, on-demand)
        // --------------------------------------------------------------------
        let cold_counter = Arc::new(S3RequestCounter::default());
        let cold_s3 = Arc::new(open_s3_store(
            &backend.s3_config,
            backend.rtt,
            Some(Arc::clone(&cold_counter)),
        ));
        let cold_worker = WorkerDaemonGuard::start("bench-b-cold", cold_s3, BENCH_PREFETCH_WORKERS)
            .expect("start cold Worker B");
        let cold_store = cold_worker
            .connect_sandbox(JobId::new(200, trial as u64 + 1), TENANT_A)
            .expect("connect cold Worker B");

        let c0 = cold_counter.snapshot();
        let t0 = Instant::now();
        let cold_bytes = read_and_verify_ranges(
            &cold_store,
            &workload.tree,
            &workload.truth,
            &workload.working_set,
        );
        let cold_ms = t0.elapsed().as_secs_f64() * 1000.0;
        let cold_delta = cold_counter.snapshot().since(&c0);
        assert_eq!(cold_bytes, 4 * 1024 * 1024);
        cold_times_ms.push(cold_ms);
        last_cold_s3 = cold_delta;
        drop(cold_store);
        drop(cold_worker);

        // --------------------------------------------------------------------
        // Variant 2: Worker B cold + RVBP profile prefetch (parallel prefetch + warm resolve)
        // --------------------------------------------------------------------
        let pf_counter = Arc::new(S3RequestCounter::default());
        let pf_s3 = Arc::new(open_s3_store(
            &backend.s3_config,
            backend.rtt,
            Some(Arc::clone(&pf_counter)),
        ));
        let pf_worker = WorkerDaemonGuard::start("bench-b-prefetch", pf_s3, BENCH_PREFETCH_WORKERS)
            .expect("start prefetch Worker B");
        let pf_store = pf_worker
            .connect_sandbox(JobId::new(300, trial as u64 + 1), TENANT_A)
            .expect("connect prefetch Worker B");

        let p0 = pf_counter.snapshot();
        let t_total = Instant::now();
        let loaded_profile = BlobProfile::load_from(&pf_store, &profile_blob_id)
            .expect("load RVBP profile on Worker B");
        pf_store
            .prefetch_blob_profile(&loaded_profile, &workload.tree, None)
            .expect("prefetch RVBP profile");
        pf_worker.daemon().wait_prefetch_idle();
        let pf_ms = t_total.elapsed().as_secs_f64() * 1000.0;

        let p_after_pf = pf_counter.snapshot();
        let t_resolve = Instant::now();
        let pf_bytes = read_and_verify_ranges(
            &pf_store,
            &workload.tree,
            &workload.truth,
            &workload.working_set,
        );
        let res_ms = t_resolve.elapsed().as_secs_f64() * 1000.0;
        let tot_ms = t_total.elapsed().as_secs_f64() * 1000.0;
        let pf_total_delta = pf_counter.snapshot().since(&p0);
        let pf_resolve_delta = pf_counter.snapshot().since(&p_after_pf);

        assert_eq!(pf_bytes, 4 * 1024 * 1024);
        assert_eq!(
            pf_resolve_delta.get(S3Api::GetObject),
            0,
            "post-prefetch resolve must issue 0 S3 GetObject calls"
        );
        prefetch_total_ms.push(tot_ms);
        prefetch_phase_ms.push(pf_ms);
        prefetch_resolve_ms.push(res_ms);
        last_prefetch_s3 = pf_total_delta;
        last_resolve_s3 = pf_resolve_delta;
        drop(pf_store);

        // --------------------------------------------------------------------
        // Variant 3: Worker B warm cache (local hit via fresh sandbox session)
        // --------------------------------------------------------------------
        let warm_store = pf_worker
            .connect_sandbox(JobId::new(400, trial as u64 + 1), TENANT_A)
            .expect("connect warm Worker B sandbox");
        let w0 = pf_counter.snapshot();
        let t_warm = Instant::now();
        let warm_bytes = read_and_verify_ranges(
            &warm_store,
            &workload.tree,
            &workload.truth,
            &workload.working_set,
        );
        let warm_ms = t_warm.elapsed().as_secs_f64() * 1000.0;
        let warm_delta = pf_counter.snapshot().since(&w0);
        assert_eq!(warm_bytes, 4 * 1024 * 1024);
        assert_eq!(
            warm_delta.get(S3Api::GetObject),
            0,
            "warm local cache hit must issue 0 S3 GetObject calls"
        );
        warm_times_ms.push(warm_ms);
        last_warm_s3 = warm_delta;
        drop(warm_store);
        drop(pf_worker);

        println!(
            "trial {}: cold={:.2}ms | cold+prefetch={:.2}ms (prefetch={:.2}ms + resolve={:.2}ms) | warm={:.2}ms",
            trial + 1,
            cold_ms,
            tot_ms,
            pf_ms,
            res_ms,
            warm_ms
        );
    }

    let (cold_med, cold_min, cold_max) = median_min_max(cold_times_ms);
    let (pf_med, pf_min, pf_max) = median_min_max(prefetch_total_ms);
    let (pf_phase_med, _, _) = median_min_max(prefetch_phase_ms);
    let (pf_res_med, _, _) = median_min_max(prefetch_resolve_ms);
    let (warm_med, warm_min, warm_max) = median_min_max(warm_times_ms);

    let prefetch_speedup = cold_med / pf_med.max(0.001);
    let warm_speedup = cold_med / warm_med.max(0.001);

    println!(
        "\n{:<42} | {:>24} | {:>9} | S3 requests",
        "variant", "wall_ms med [min..max]", "speedup"
    );
    println!("{:-<42}-+-{:-<24}-+-{:-<9}-+-{:-<36}", "", "", "", "");
    println!(
        "{:<42} | {:>6.2} [{:>6.2}..{:>6.2}] | {:>8.2}x | {}",
        "Worker B cold (no profile, on-demand)",
        cold_med,
        cold_min,
        cold_max,
        1.0,
        format_s3_counts(last_cold_s3)
    );
    println!(
        "{:<42} | {:>6.2} [{:>6.2}..{:>6.2}] | {:>8.2}x | {} (resolve: {})",
        "Worker B cold + RVBP profile prefetch",
        pf_med,
        pf_min,
        pf_max,
        prefetch_speedup,
        format_s3_counts(last_prefetch_s3),
        format_s3_counts(last_resolve_s3)
    );
    println!(
        "  (breakdown: parallel prefetch={:.2}ms + warm resolve={:.2}ms)",
        pf_phase_med, pf_res_med
    );
    println!(
        "{:<42} | {:>6.2} [{:>6.2}..{:>6.2}] | {:>8.2}x | {}",
        "Worker B warm cache (local hit)",
        warm_med,
        warm_min,
        warm_max,
        warm_speedup,
        format_s3_counts(last_warm_s3)
    );
}

fn main() {
    bench_cross_host_pager_cold_vs_profile_prefetch();
}
