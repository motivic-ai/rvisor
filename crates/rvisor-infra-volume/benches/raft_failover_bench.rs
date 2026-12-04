#![forbid(unsafe_code)]

//! 3-Node Raft Volume Commit & Failover Benchmark.
//!
//! Run with:
//! ```sh
//! cargo bench -p rvisor-infra-volume --bench raft_failover_bench
//! ```

#[allow(dead_code)]
#[path = "../tests/support/raft_failover_harness.rs"]
mod harness;

use std::net::{SocketAddr, ToSocketAddrs};
use std::sync::Arc;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use rvisor_blob::{BlobSlice, BlobStore, LocalDirStore};
use rvisor_infra_log::raft::{ReplicatedLog, WalDurability};
use rvisor_infra_volume::{
    EXTENT_ALIGN, ExtentBacking, ExtentDelta, LeaseMode, LocalWalVolumeLog, ROOT_INODE,
    RaftVolumeLog, SystemClock, VolumeClient, VolumeConfig, VolumeId, VolumeRequest,
    VolumeRequestEnvelope, VolumeResponse, VolumeService, VolumeServiceConfig,
};
use rvisor_protocol::{BlobClass, BlobId, BlobTag, HashAlgorithm, PlacementEpoch};

use harness::*;

#[derive(Clone, Debug)]
struct CommitTrialMetrics {
    wall_ms: f64,
    files_per_sec: f64,
    commits_per_sec: f64,
    p50_ms: f64,
    p95_ms: f64,
    p99_ms: f64,
}

fn percentile_ms(sorted: &[f64], pct: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    let idx = ((sorted.len() as f64 - 1.0) * pct).round() as usize;
    sorted[idx.min(sorted.len() - 1)]
}

fn median_f64(vals: &[f64]) -> f64 {
    let mut s = vals.to_vec();
    s.sort_by(|a, b| a.total_cmp(b));
    let mid = s.len() / 2;
    if s.len() % 2 == 1 {
        s[mid]
    } else {
        (s[mid - 1] + s[mid]) * 0.5
    }
}

fn min_max_f64(vals: &[f64]) -> (f64, f64) {
    let mut lo = f64::INFINITY;
    let mut hi = f64::NEG_INFINITY;
    for &v in vals {
        if v < lo {
            lo = v;
        }
        if v > hi {
            hi = v;
        }
    }
    (lo, hi)
}

fn run_local_commit_workload(
    svc: &VolumeService,
    store: &dyn BlobStore,
    vol_id: VolumeId,
    n_files: usize,
) -> CommitTrialMetrics {
    svc.create_volume(vol_id, VolumeConfig::default())
        .expect("create bench volume");
    let (sess, _, _) = svc
        .open_session(vol_id, 0, job(1), PlacementEpoch(1), vec![])
        .expect("open bench session");

    let payload = aligned_payload(0x5E, EXTENT_ALIGN as usize);
    let mut latencies_ms = Vec::with_capacity(n_files);
    let mut seq = 0u64;

    let t_total = Instant::now();
    for i in 0..n_files {
        let t_file = Instant::now();

        seq += 1;
        let ino = match call_svc(
            svc,
            sess,
            seq,
            VolumeRequest::Create {
                parent: ROOT_INODE,
                name: format!("bench_{i:04}.dat"),
                mode: 0o644,
                uid: 0,
                gid: 0,
                exclusive: true,
            },
        )
        .expect("bench create")
        {
            VolumeResponse::Attr { attr } => attr.inode,
            other => panic!("unexpected create reply: {other:?}"),
        };

        seq += 1;
        let epoch = match call_svc(
            svc,
            sess,
            seq,
            VolumeRequest::AcquireLease {
                inode: ino,
                mode: LeaseMode::Exclusive,
            },
        )
        .expect("bench acquire")
        {
            VolumeResponse::LeaseGranted { epoch, .. } => epoch,
            other => panic!("unexpected lease reply: {other:?}"),
        };

        let delta = put_extent(store, 0, &payload);
        seq += 1;
        call_svc(
            svc,
            sess,
            seq,
            VolumeRequest::Publish {
                inode: ino,
                lease_epoch: epoch,
                deltas: vec![delta],
                mtime_unix_ms: 1_000 + i as u64,
                expected_base_versions: None,
            },
        )
        .expect("bench publish");

        seq += 1;
        call_svc(
            svc,
            sess,
            seq,
            VolumeRequest::ReleaseLease { inode: ino, epoch },
        )
        .expect("bench release");

        latencies_ms.push(t_file.elapsed().as_secs_f64() * 1_000.0);
    }

    let wall_secs = t_total.elapsed().as_secs_f64();
    // Each file performs 4 committed WAL appends: Create, AcquireLease, Publish, ReleaseLease.
    let wal_commits = n_files * 4;
    latencies_ms.sort_by(|a, b| a.total_cmp(b));
    CommitTrialMetrics {
        wall_ms: wall_secs * 1_000.0,
        files_per_sec: n_files as f64 / wall_secs,
        commits_per_sec: wal_commits as f64 / wall_secs,
        p50_ms: percentile_ms(&latencies_ms, 0.50),
        p95_ms: percentile_ms(&latencies_ms, 0.95),
        p99_ms: percentile_ms(&latencies_ms, 0.99),
    }
}

fn measure_local_wal_trial(trial: usize, n_files: usize) -> CommitTrialMetrics {
    let dir = TempDirGuard::new(&format!("bench-wal-t{trial}"));
    let store = Arc::new(LocalDirStore::open(dir.path().join("blobs")).expect("open blobs"));
    let wal = Arc::new(LocalWalVolumeLog::open(dir.path().join("wal")).expect("open wal"));
    let svc = VolumeService::open(
        store.clone(),
        wal,
        Arc::new(SystemClock),
        None,
        VolumeServiceConfig::default(),
    )
    .expect("open local wal VolumeService");
    run_local_commit_workload(&svc, &*store, 1_000 + trial as u64, n_files)
}

fn measure_raft_trial_and_failover(trial: usize, n_files: usize) -> (CommitTrialMetrics, f64) {
    let mut cluster =
        RaftVolumeCluster::start_3node(&format!("bench-raft-t{trial}"), WalDurability::Fdatasync);
    let leader1 = cluster
        .wait_for_leader(ELECTION_TIMEOUT, None)
        .expect("bench leader 1");
    let leader1_id = leader1.node_id();
    let vol_id: VolumeId = 2_000 + trial as u64;

    let svc1 = VolumeService::open(
        cluster.blob_store.clone(),
        Arc::new(RaftVolumeLog::new(Arc::clone(&leader1))),
        Arc::new(SystemClock),
        None,
        VolumeServiceConfig::default(),
    )
    .expect("open raft VolumeService");

    let metrics = run_local_commit_workload(&svc1, &*cluster.blob_store, vol_id, n_files);

    // Measure leader kill -> new-leader election -> read_index -> VolumeService::open recovery time.
    drop(svc1);
    drop(leader1);

    let t_failover = Instant::now();
    cluster.kill_node(leader1_id);
    let leader2 = cluster
        .wait_for_leader(ELECTION_TIMEOUT, Some(leader1_id))
        .expect("bench leader 2 elected");
    wait_read_index(&leader2, ELECTION_TIMEOUT);
    let svc2 = VolumeService::open(
        cluster.blob_store.clone(),
        Arc::new(RaftVolumeLog::new(Arc::clone(&leader2))),
        Arc::new(SystemClock),
        None,
        VolumeServiceConfig::default(),
    )
    .expect("open recovered raft VolumeService");
    let failover_ms = t_failover.elapsed().as_secs_f64() * 1_000.0;

    // Sanity check recovered volume info after failover.
    match svc2
        .execute(VolumeRequestEnvelope {
            session_id: 0,
            seq: 0,
            request: VolumeRequest::GetVolumeInfo { volume_id: vol_id },
        })
        .expect("GetVolumeInfo after bench failover")
    {
        VolumeResponse::VolumeInfo { used_inodes, .. } => {
            assert_eq!(used_inodes, (n_files + 1) as u64);
        }
        other => panic!("unexpected GetVolumeInfo: {other:?}"),
    }

    (metrics, failover_ms)
}

fn parse_remote_endpoints() -> Option<Vec<SocketAddr>> {
    let raw = std::env::var("RVISOR_VOLUME_CLUSTER_ADDRS")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .or_else(|| {
            std::env::var("RVISOR_VOLUME_BENCH_ADDR")
                .ok()
                .filter(|s| !s.trim().is_empty())
        })?;

    let mut out = Vec::new();
    for part in raw.split(',').map(str::trim).filter(|s| !s.is_empty()) {
        let resolved: Vec<SocketAddr> = part
            .to_socket_addrs()
            .unwrap_or_else(|e| panic!("failed to resolve remote endpoint '{part}': {e}"))
            .collect();
        assert!(
            !resolved.is_empty(),
            "remote endpoint '{part}' resolved to zero addresses"
        );
        out.push(resolved[0]);
    }
    if out.is_empty() { None } else { Some(out) }
}

fn synthetic_blob_id(trial: usize, file_idx: usize) -> BlobId {
    let mut digest = [0u8; 32];
    digest[0..8].copy_from_slice(&(trial as u64).to_le_bytes());
    digest[8..16].copy_from_slice(&(file_idx as u64).to_le_bytes());
    digest[16..20].copy_from_slice(&std::process::id().to_le_bytes());
    BlobId::new(
        BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Data),
        digest,
    )
}

fn run_remote_bench(endpoints: Vec<SocketAddr>, trials: usize, n_files: usize) {
    let base_vol_id = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
        ^ (u64::from(std::process::id()) << 32);

    println!(
        "=== Remote Multi-VM Volume Benchmark ({} endpoints: {:?}, trials={}, n={} files/trial) ===",
        endpoints.len(),
        endpoints,
        trials,
        n_files
    );

    let mut trial_results = Vec::with_capacity(trials);

    for trial in 1..=trials {
        let vol_id: VolumeId = base_vol_id.wrapping_add(trial as u64);

        // Find current leader endpoint and create the uniquely named benchmark volume.
        let mut created = false;
        let mut last_err = None;
        for &addr in &endpoints {
            match VolumeClient::connect_tcp(addr) {
                Ok(mut c) => {
                    if let Err(e) = c.handshake() {
                        last_err = Some(e);
                        continue;
                    }
                    match c.call(
                        0,
                        0,
                        VolumeRequest::CreateVolume {
                            volume_id: vol_id,
                            config: VolumeConfig::default(),
                        },
                    ) {
                        Ok(VolumeResponse::VolumeCreated { .. }) => {
                            created = true;
                            break;
                        }
                        Err(e) if is_retryable_failover_err(&e) => {
                            last_err = Some(e);
                            continue;
                        }
                        Err(e) => panic!("remote CreateVolume failed on {addr}: {e}"),
                        Ok(other) => panic!("unexpected CreateVolume reply on {addr}: {other:?}"),
                    }
                }
                Err(e) => last_err = Some(e),
            }
        }
        assert!(
            created,
            "failed to create remote bench volume on any endpoint (last_err={last_err:?})"
        );

        let mut client = FailoverTcpClient::new(endpoints.clone(), vol_id, job(trial as u64));
        let dir_name = format!("bench_t{trial}");
        let bench_dir = match client
            .call_with_retry(VolumeRequest::Mkdir {
                parent: ROOT_INODE,
                name: dir_name.clone(),
                mode: 0o755,
                uid: 0,
                gid: 0,
            })
            .expect("remote mkdir")
        {
            VolumeResponse::Attr { attr } => attr.inode,
            other => panic!("unexpected remote Mkdir reply: {other:?}"),
        };

        let mut latencies_ms = Vec::with_capacity(n_files);
        let mut created_names = Vec::with_capacity(n_files);
        let t_total = Instant::now();

        for i in 0..n_files {
            let name = format!("f_{i:04}.dat");
            let t_file = Instant::now();

            let ino = match client
                .call_with_retry(VolumeRequest::Create {
                    parent: bench_dir,
                    name: name.clone(),
                    mode: 0o644,
                    uid: 0,
                    gid: 0,
                    exclusive: true,
                })
                .expect("remote create")
            {
                VolumeResponse::Attr { attr } => attr.inode,
                other => panic!("unexpected remote Create reply: {other:?}"),
            };

            let epoch = match client
                .call_with_retry(VolumeRequest::AcquireLease {
                    inode: ino,
                    mode: LeaseMode::Exclusive,
                })
                .expect("remote acquire lease")
            {
                VolumeResponse::LeaseGranted { epoch, .. } => epoch,
                other => panic!("unexpected remote AcquireLease reply: {other:?}"),
            };

            let delta = ExtentDelta {
                file_offset: 0,
                len: EXTENT_ALIGN,
                backing: ExtentBacking::Blob(BlobSlice {
                    blob_id: synthetic_blob_id(trial, i),
                    offset: 0,
                    len: EXTENT_ALIGN as u32,
                }),
            };
            client
                .call_with_retry(VolumeRequest::Publish {
                    inode: ino,
                    lease_epoch: epoch,
                    deltas: vec![delta],
                    mtime_unix_ms: 1_000 + i as u64,
                    expected_base_versions: None,
                })
                .expect("remote publish");

            client
                .call_with_retry(VolumeRequest::ReleaseLease { inode: ino, epoch })
                .expect("remote release lease");

            latencies_ms.push(t_file.elapsed().as_secs_f64() * 1_000.0);
            created_names.push(name);
        }

        let wall_secs = t_total.elapsed().as_secs_f64();
        let wal_commits = n_files * 4;
        latencies_ms.sort_by(|a, b| a.total_cmp(b));
        let metrics = CommitTrialMetrics {
            wall_ms: wall_secs * 1_000.0,
            files_per_sec: n_files as f64 / wall_secs,
            commits_per_sec: wal_commits as f64 / wall_secs,
            p50_ms: percentile_ms(&latencies_ms, 0.50),
            p95_ms: percentile_ms(&latencies_ms, 0.95),
            p99_ms: percentile_ms(&latencies_ms, 0.99),
        };
        println!(
            "trial {trial}: wall={:.1}ms files/s={:.1} commits/s={:.1} p50={:.3}ms p95={:.3}ms p99={:.3}ms",
            metrics.wall_ms,
            metrics.files_per_sec,
            metrics.commits_per_sec,
            metrics.p50_ms,
            metrics.p95_ms,
            metrics.p99_ms
        );
        trial_results.push(metrics);

        // Clean up test files & directory on the remote server.
        for name in created_names {
            let _ = client.call_with_retry(VolumeRequest::Unlink {
                parent: bench_dir,
                name,
                is_dir: false,
            });
        }
        let _ = client.call_with_retry(VolumeRequest::Unlink {
            parent: ROOT_INODE,
            name: dir_name,
            is_dir: true,
        });
    }

    print_summary_table("Remote VolumeServer", &trial_results);
}

fn print_summary_table(label: &str, results: &[CommitTrialMetrics]) {
    let commits_s: Vec<f64> = results.iter().map(|r| r.commits_per_sec).collect();
    let files_s: Vec<f64> = results.iter().map(|r| r.files_per_sec).collect();
    let p50s: Vec<f64> = results.iter().map(|r| r.p50_ms).collect();
    let p95s: Vec<f64> = results.iter().map(|r| r.p95_ms).collect();
    let p99s: Vec<f64> = results.iter().map(|r| r.p99_ms).collect();

    let (c_lo, c_hi) = min_max_f64(&commits_s);
    let (f_lo, f_hi) = min_max_f64(&files_s);
    let (p50_lo, p50_hi) = min_max_f64(&p50s);
    let (p95_lo, p95_hi) = min_max_f64(&p95s);
    let (p99_lo, p99_hi) = min_max_f64(&p99s);

    println!(
        "{label:<28} | {:>10.1} [{:>7.1}..{:>7.1}] | {:>8.1} [{:>6.1}..{:>6.1}] | {:>6.3} [{:.3}..{:.3}] | {:>6.3} [{:.3}..{:.3}] | {:>6.3} [{:.3}..{:.3}]",
        median_f64(&commits_s),
        c_lo,
        c_hi,
        median_f64(&files_s),
        f_lo,
        f_hi,
        median_f64(&p50s),
        p50_lo,
        p50_hi,
        median_f64(&p95s),
        p95_lo,
        p95_hi,
        median_f64(&p99s),
        p99_lo,
        p99_hi,
    );
}

fn bench_raft_3node_volume_commit_and_failover() {
    const TRIALS: usize = 3;
    const N_FILES: usize = 200;

    if let Some(endpoints) = parse_remote_endpoints() {
        run_remote_bench(endpoints, TRIALS, N_FILES);
        return;
    }

    println!(
        "=== Local Loopback VolumeLog Benchmark (trials={TRIALS}, n={N_FILES} files/trial x 4 WAL commits/file = {} commits/trial, 4 KiB extent/file) ===",
        N_FILES * 4
    );

    let mut wal_results = Vec::with_capacity(TRIALS);
    let mut raft_results = Vec::with_capacity(TRIALS);
    let mut failover_ms_all = Vec::with_capacity(TRIALS);

    // Interleave trials: [LocalWal, Raft3Node] x 3 so host jitter is balanced.
    for trial in 1..=TRIALS {
        let wal_m = measure_local_wal_trial(trial, N_FILES);
        println!(
            "trial {trial} LocalWalVolumeLog (1-node fsync)   : wall={:.1}ms files/s={:.1} commits/s={:.1} p50={:.3}ms p95={:.3}ms p99={:.3}ms",
            wal_m.wall_ms,
            wal_m.files_per_sec,
            wal_m.commits_per_sec,
            wal_m.p50_ms,
            wal_m.p95_ms,
            wal_m.p99_ms
        );
        wal_results.push(wal_m);

        let (raft_m, failover_ms) = measure_raft_trial_and_failover(trial, N_FILES);
        println!(
            "trial {trial} RaftVolumeLog (3-node Fdatasync)   : wall={:.1}ms files/s={:.1} commits/s={:.1} p50={:.3}ms p95={:.3}ms p99={:.3}ms | failover={:.1}ms",
            raft_m.wall_ms,
            raft_m.files_per_sec,
            raft_m.commits_per_sec,
            raft_m.p50_ms,
            raft_m.p95_ms,
            raft_m.p99_ms,
            failover_ms
        );
        raft_results.push(raft_m);
        failover_ms_all.push(failover_ms);
    }

    println!();
    println!(
        "{:<28} | {:<29} | {:<25} | {:<22} | {:<22} | {:<22}",
        "Backend",
        "commits/s med [min..max]",
        "files/s med [min..max]",
        "file p50 ms [min..max]",
        "file p95 ms [min..max]",
        "file p99 ms [min..max]"
    );
    println!("{}", "-".repeat(160));
    print_summary_table("LocalWalVolumeLog (1-node)", &wal_results);
    print_summary_table("RaftVolumeLog (3-node)", &raft_results);

    let (fo_lo, fo_hi) = min_max_f64(&failover_ms_all);
    println!();
    println!(
        "3-Node Leader Failover (kill -> elect -> read_index -> VolumeService::open): median={:.1}ms [min={:.1}ms .. max={:.1}ms] (raw={:?})",
        median_f64(&failover_ms_all),
        fo_lo,
        fo_hi,
        failover_ms_all
            .iter()
            .map(|v| format!("{v:.1}ms"))
            .collect::<Vec<_>>()
    );
}

fn main() {
    bench_raft_3node_volume_commit_and_failover();
}
