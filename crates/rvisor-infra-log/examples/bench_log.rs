#![forbid(unsafe_code)]

//! Release-mode hot-path benchmarks for `rvisor-infra-log`:
//! - In-memory append ops/sec (creates, full lifecycles, idempotent dedup hits)
//! - Buffered WAL append ops/sec
//! - Group-committed fsync WAL ops/sec across batch sizes (1, 16, 64, 256, 1024, 4096)
//! - O(1) placement lookup latency (comparing `FastBuildHasher` compact map vs `RandomState`
//!   and fat entry map across 1k, 10k, 100k live jobs)
//! - Control-plane RPC frame encode/decode latency
//!
//! Run with: `cargo run --release -p rvisor-infra-log --example bench_log`

use std::collections::HashMap;
use std::collections::hash_map::RandomState;
use std::fs;
use std::hint::black_box;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

use rvisor_infra_log::rpc::ControlMessage;
use rvisor_infra_log::{
    CreateOutcome, FastBuildHasher, JobEntry, ShardLog, ShardLogConfig, SyncMode,
};
use rvisor_protocol::{
    AffinityHint, Attempt, BlobClass, BlobTag, CreateFlags, CreateMode, ExitReason, ExitRecord,
    HashAlgorithm, JobCreateRequest, JobId, JobKind, JobTier, LeaderTerm, PlacementEpoch,
    PlacementRecord, PreemptionOutcome, RECORD_VERSION, RequestId,
};

struct TempDir(PathBuf);

impl TempDir {
    fn new(prefix: &str) -> Self {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("{prefix}-{}-{n}", std::process::id()));
        fs::create_dir_all(&dir).expect("create temp dir");
        Self(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[inline]
fn req_id_from_u64(i: u64) -> RequestId {
    let mut id = [0u8; 16];
    id[0..8].copy_from_slice(&i.to_le_bytes());
    id[8..16].copy_from_slice(&i.wrapping_mul(0x9E37_79B9_7F4A_7C15).to_le_bytes());
    id
}

#[inline]
fn make_create(i: u64) -> JobCreateRequest {
    JobCreateRequest {
        record_version: RECORD_VERSION,
        blob_tag: BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index),
        kind: JobKind::Sandbox,
        runtime: rvisor_protocol::JobRuntime::Rvisor,
        shape_class: 1,
        tenant_id: (i & 0xFF) + 1,
        request_id: req_id_from_u64(i),
        manifest_digest: [0u8; 32],
        spec_digest: [0xAB; 32],
        cpu_millis: 1000,
        memory_mib: 512,
        deadline_unix_ms: 10_000_000,
        flags: CreateFlags::new(
            CreateMode::Create,
            JobTier::OnDemand,
            PreemptionOutcome::Move,
            false,
        ),
        policy_id: 1,
        affinity_hint: AffinityHint::default(),
        job_id: JobId::ZERO,
        batch_start_deadline_unix_ms: 0,
        expected_incarnation: 0,
        environment_id: 0,
        mesh_ids: [0; 4],
        attribution_id: [0; 16],
    }
}

fn bench_in_memory() {
    let term = LeaderTerm(1);

    // 1. In-memory creates.
    let n = 200_000u64;
    let mut log = ShardLog::in_memory(0, term);
    let t0 = Instant::now();
    for i in 0..n {
        let out = log.append_create(term, make_create(i), 1_000).unwrap();
        black_box(out);
    }
    let dt = t0.elapsed();
    let ops_sec = n as f64 / dt.as_secs_f64();
    let ns_op = dt.as_nanos() as f64 / n as f64;
    println!(
        "in-memory create:              {:>10.0} ops/s  ({:>6.1} ns/op, N={n})",
        ops_sec, ns_op
    );

    // 2. Idempotent dedup hits.
    let dedup_iters = 500_000u64;
    let t0 = Instant::now();
    for i in 0..dedup_iters {
        let req = make_create(i % n);
        let out = log.append_create(term, req, 2_000).unwrap();
        black_box(out);
    }
    let dt = t0.elapsed();
    println!(
        "in-memory create dedup hit:    {:>10.0} ops/s  ({:>6.1} ns/op, N={dedup_iters})",
        dedup_iters as f64 / dt.as_secs_f64(),
        dt.as_nanos() as f64 / dedup_iters as f64
    );

    // 3. Full job lifecycle (create + placement + exit = 3 records/job).
    let cycles = 100_000u64;
    let mut log2 = ShardLog::in_memory(0, term);
    let t0 = Instant::now();
    for i in 0..cycles {
        let sid = log2
            .append_create(term, make_create(i), 1_000)
            .unwrap()
            .job_id;
        log2.append_placement(
            term,
            PlacementRecord::assigned(
                sid,
                (i & 63) + 1,
                Attempt(1),
                PlacementEpoch(1),
                1,
                i,
                1_000,
            ),
        )
        .unwrap();
        log2.append_exit(
            term,
            ExitRecord {
                record_version: RECORD_VERSION,
                job_id: sid,
                reason: ExitReason::Exited,
                worker_id: (i & 63) + 1,
                epoch: PlacementEpoch(1),
                attempt: Attempt(1),
                exit_code: 0,
                exited_at_unix_ms: 2_000,
                cpu_usec_total: 0,
                mem_byte_ms_total: 0,
            },
        )
        .unwrap();
    }
    let dt = t0.elapsed();
    let total_records = cycles * 3;
    println!(
        "in-memory full lifecycle (3x): {:>10.0} rec/s  ({:>6.1} ns/rec, {:>10.0} jobs/s, N={cycles})",
        total_records as f64 / dt.as_secs_f64(),
        dt.as_nanos() as f64 / total_records as f64,
        cycles as f64 / dt.as_secs_f64(),
    );
}

fn bench_wal_buffered_and_group_commit() {
    let term = LeaderTerm(1);

    // 1. Buffered WAL (flush at end, no fsync).
    let n = 200_000u64;
    {
        let tmp = TempDir::new("rvisor-bench-wal-buf");
        let mut cfg = ShardLogConfig::persistent(&tmp.0, 0, term);
        cfg.sync_mode = SyncMode::Buffered;
        cfg.wal_buffer_bytes = 256 * 1024;
        let mut log = ShardLog::open_with_config(cfg).unwrap();
        let t0 = Instant::now();
        for i in 0..n {
            let out = log.append_create(term, make_create(i), 1_000).unwrap();
            black_box(out);
        }
        log.flush().unwrap();
        let dt = t0.elapsed();
        println!(
            "WAL buffered (no fsync):       {:>10.0} ops/s  ({:>6.1} ns/op, N={n})",
            n as f64 / dt.as_secs_f64(),
            dt.as_nanos() as f64 / n as f64
        );
    }

    // 2. Group-committed fsync WAL across batch sizes.
    let batch_configs: &[(u64, u64)] = &[
        (1, 200),
        (16, 200),
        (64, 200),
        (256, 200),
        (1024, 100),
        (4096, 50),
    ];

    for &(batch_size, batches) in batch_configs {
        let tmp = TempDir::new("rvisor-bench-wal-sync");
        let mut cfg = ShardLogConfig::persistent(&tmp.0, 0, term);
        cfg.sync_mode = if batch_size == 1 {
            SyncMode::Always
        } else {
            SyncMode::Buffered
        };
        cfg.wal_buffer_bytes = (batch_size as usize * 256).max(64 * 1024);
        let mut log = ShardLog::open_with_config(cfg).unwrap();

        let total_ops = batch_size * batches;
        let t0 = Instant::now();
        let mut seq = 0u64;
        for _ in 0..batches {
            for _ in 0..batch_size {
                let out = log.append_create(term, make_create(seq), 1_000).unwrap();
                black_box(out);
                seq += 1;
            }
            if batch_size > 1 {
                log.sync().unwrap();
            }
        }
        let dt = t0.elapsed();
        let ops_sec = total_ops as f64 / dt.as_secs_f64();
        let us_per_sync = (dt.as_secs_f64() * 1e6) / batches as f64;
        println!(
            "WAL group-commit (B={:>4}):     {:>10.0} ops/s  ({:>7.1} us/sync, N={total_ops})",
            batch_size, ops_sec, us_per_sync
        );
    }
}

fn bench_placement_lookups() {
    let term = LeaderTerm(1);
    let lookups = 2_000_000u64;

    for &n in &[1_000u64, 10_000u64, 100_000u64] {
        let mut log = ShardLog::in_memory(0, term);
        let mut sip_map: HashMap<u64, PlacementRecord, RandomState> =
            HashMap::with_capacity_and_hasher(n as usize, RandomState::new());
        let mut fat_map: HashMap<u64, JobEntry, FastBuildHasher> =
            HashMap::with_capacity_and_hasher(n as usize, FastBuildHasher::new());

        for i in 0..n {
            let req = make_create(i);
            let sid = log.append_create(term, req, 1_000).unwrap().job_id;
            let p = PlacementRecord::assigned(
                sid,
                (i & 127) + 1,
                Attempt(1),
                PlacementEpoch(1),
                1,
                i,
                1_000,
            );
            log.append_placement(term, p).unwrap();
            sip_map.insert(sid.sequence, p);
            fat_map.insert(sid.sequence, log.job(sid).unwrap().clone());
        }

        // Precompute shuffled probe sequence using SplitMix64.
        let mut probe_ids = Vec::with_capacity(lookups as usize);
        let mut x = 0x1234_5678_9ABC_DEF0u64;
        for _ in 0..lookups {
            x = x.wrapping_add(0x9E37_79B9_7F4A_7C15);
            let mut z = x;
            z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
            z ^= z >> 31;
            probe_ids.push((z % n) + 1);
        }

        // A: ShardLog::placement (dedicated compact HashMap + FastBuildHasher).
        let t0 = Instant::now();
        let mut acc = 0u64;
        for &seq in &probe_ids {
            if let Some(p) = log.placement(JobId::new(0, seq)) {
                acc = acc.wrapping_add(p.worker_id);
            }
        }
        let dt_shard = t0.elapsed();
        black_box(acc);

        // B: std HashMap<u64, PlacementRecord, RandomState> (SipHash-1-3).
        let t0 = Instant::now();
        let mut acc = 0u64;
        for &seq in &probe_ids {
            if let Some(p) = sip_map.get(&seq) {
                acc = acc.wrapping_add(p.worker_id);
            }
        }
        let dt_sip = t0.elapsed();
        black_box(acc);

        // C: Fat HashMap<u64, JobEntry, FastBuildHasher> (without dedicated placement map).
        let t0 = Instant::now();
        let mut acc = 0u64;
        for &seq in &probe_ids {
            if let Some(e) = fat_map.get(&seq)
                && let Some(p) = e.current_placement
            {
                acc = acc.wrapping_add(p.worker_id);
            }
        }
        let dt_fat = t0.elapsed();
        black_box(acc);

        println!(
            "lookup (N={:>6}): ShardLog(Fast+compact)={:>5.1} ns  |  std::RandomState={:>5.1} ns  |  Fast+fat_entry={:>5.1} ns",
            n,
            dt_shard.as_nanos() as f64 / lookups as f64,
            dt_sip.as_nanos() as f64 / lookups as f64,
            dt_fat.as_nanos() as f64 / lookups as f64,
        );
    }
}

fn bench_rpc() {
    let iters = 500_000u64;
    let msg = ControlMessage::AppendCreate {
        leader_term: Some(LeaderTerm(1)),
        request: make_create(1),
        now_unix_ms: 5_000,
    };
    let t0 = Instant::now();
    for i in 0..iters {
        let frame = msg.encode_frame(i).unwrap();
        let decoded = ControlMessage::decode_frame(&frame).unwrap();
        black_box(decoded);
    }
    let dt = t0.elapsed();
    println!(
        "RPC AppendCreate encode+decode:{:>10.0} ops/s  ({:>6.1} ns/op, N={iters})",
        iters as f64 / dt.as_secs_f64(),
        dt.as_nanos() as f64 / iters as f64
    );

    let reply = ControlMessage::AppendCreateReply {
        outcome: Some(CreateOutcome {
            job_id: JobId::new(0, 42),
            deduplicated: false,
            log_index: 42,
        }),
        error: None,
    };
    let t0 = Instant::now();
    for i in 0..iters {
        let frame = reply.encode_frame(i).unwrap();
        let decoded = ControlMessage::decode_frame(&frame).unwrap();
        black_box(decoded);
    }
    let dt = t0.elapsed();
    println!(
        "RPC CreateReply encode+decode: {:>10.0} ops/s  ({:>6.1} ns/op, N={iters})",
        iters as f64 / dt.as_secs_f64(),
        dt.as_nanos() as f64 / iters as f64
    );
}

fn main() {
    println!("=== rvisor-infra-log release benchmarks ===");
    bench_in_memory();
    bench_wal_buffered_and_group_commit();
    bench_placement_lookups();
    bench_rpc();
}
