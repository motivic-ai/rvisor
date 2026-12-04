#![forbid(unsafe_code)]

//! Release-mode hot-path benchmarks for `rvisor-infra-log`:
//! - In-memory append ops/sec (creates, full lifecycles, idempotent dedup hits)
//! - Buffered WAL append ops/sec
//! - Group-committed fsync WAL ops/sec across batch sizes (1, 16, 64, 256, 1024, 4096)
//! - `SharedShardLog` concurrent group-commit (`SyncMode::Always` on real files):
//!   concurrent creates, full lifecycles, concurrent reader latency during writes,
//!   and batched `append_placements` vs per-record `append_placement` loops
//! - O(1) placement lookup latency (comparing `FastBuildHasher` compact map vs `RandomState`
//!   and fat entry map across 1k, 10k, 100k live jobs)
//! - Control-plane RPC frame encode/decode latency
//!
//! Run with: `cargo run --release -p rvisor-infra-log --example bench_log`

use std::collections::HashMap;
use std::collections::hash_map::RandomState;
use std::fs;
use std::hint::black_box;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Barrier};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_infra_log::rpc::ControlMessage;
use rvisor_infra_log::{
    CreateOutcome, FastBuildHasher, JobEntry, ShardLog, ShardLogConfig, SharedShardLog, SyncMode,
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
        gpu_count: 0,
        gpu_kind: rvisor_protocol::GpuKind::ANY,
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
        origin_request_id: [0; 16],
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

fn unescape_mountinfo_field(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\' && i + 3 < bytes.len() {
            let d0 = bytes[i + 1];
            let d1 = bytes[i + 2];
            let d2 = bytes[i + 3];
            if (b'0'..=b'7').contains(&d0)
                && (b'0'..=b'7').contains(&d1)
                && (b'0'..=b'7').contains(&d2)
            {
                let val = ((d0 - b'0') << 6) | ((d1 - b'0') << 3) | (d2 - b'0');
                out.push(val as char);
                i += 4;
                continue;
            }
        }
        let ch = s[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn detect_tempdir_filesystem(path: &Path) -> Option<String> {
    let canonical = fs::canonicalize(path).ok()?;
    let target = canonical.to_str()?;
    let mountinfo = fs::read_to_string("/proc/self/mountinfo").ok()?;
    let mut best: Option<(usize, String)> = None;
    for line in mountinfo.lines() {
        let Some((left, right)) = line.split_once(" - ") else {
            continue;
        };
        let Some(mount_point_raw) = left.split_whitespace().nth(4) else {
            continue;
        };
        let mount_point = unescape_mountinfo_field(mount_point_raw);
        let matches = if mount_point == "/" {
            target.starts_with('/')
        } else {
            target == mount_point
                || (target.starts_with(&mount_point)
                    && target.as_bytes().get(mount_point.len()) == Some(&b'/'))
        };
        if !matches {
            continue;
        }
        let Some(fs_type) = right.split_whitespace().next() else {
            continue;
        };
        let len = mount_point.len();
        if best.as_ref().is_none_or(|(best_len, _)| len >= *best_len) {
            best = Some((len, fs_type.to_string()));
        }
    }
    best.map(|(_, fs_type)| fs_type)
}

fn percentiles_us(samples_ns: &mut [u64]) -> (f64, f64) {
    if samples_ns.is_empty() {
        return (0.0, 0.0);
    }
    samples_ns.sort_unstable();
    let n = samples_ns.len();
    let pct = |p: f64| -> f64 {
        let idx = ((n as f64 - 1.0) * p).round() as usize;
        samples_ns[idx.min(n - 1)] as f64 / 1_000.0
    };
    (pct(0.50), pct(0.99))
}

fn open_shared_always(dir: &Path, term: LeaderTerm) -> SharedShardLog {
    let mut cfg = ShardLogConfig::persistent(dir, 0, term);
    cfg.sync_mode = SyncMode::Always;
    SharedShardLog::new(ShardLog::open_with_config(cfg).expect("open shared shard log"))
}

fn seed_jobs(dir: &Path, term: LeaderTerm, count: u64, place: bool) -> Vec<JobId> {
    let mut cfg = ShardLogConfig::persistent(dir, 0, term);
    cfg.sync_mode = SyncMode::Buffered;
    let mut log = ShardLog::open_with_config(cfg).expect("open seed shard log");
    let mut job_ids = Vec::with_capacity(count as usize);
    for i in 0..count {
        let jid = log
            .append_create(term, make_create(i), 1_000)
            .expect("seed create")
            .job_id;
        if place {
            log.append_placement(
                term,
                PlacementRecord::assigned(
                    jid,
                    (i & 63) + 1,
                    Attempt(1),
                    PlacementEpoch(1),
                    1,
                    i,
                    1_000,
                ),
            )
            .expect("seed placement");
        }
        job_ids.push(jid);
    }
    log.sync().expect("sync seed log");
    drop(log);
    job_ids
}

fn print_shared_row(
    label: &str,
    ops_sec: f64,
    syncs: u64,
    rec_per_sync: Option<f64>,
    p50_us: f64,
    p99_us: f64,
    note: &str,
) {
    match rec_per_sync {
        Some(v) => println!(
            "{label:<32} {:>10.0} {:>8} {:>8.2} {:>11.2} {:>11.2}  {note}",
            ops_sec, syncs, v, p50_us, p99_us,
        ),
        None => println!(
            "{label:<32} {:>10.0} {:>8}        - {:>11.2} {:>11.2}  {note}",
            ops_sec, syncs, p50_us, p99_us,
        ),
    }
}

fn bench_shared_creates(term: LeaderTerm, writers: usize, ops_per_thread: u64) {
    let tmp = TempDir::new("rvisor-bench-shared-create");
    let shared = open_shared_always(&tmp.0, term);
    let syncs_before = shared.wal_sync_count();
    let barrier = Arc::new(Barrier::new(writers + 1));
    let mut handles = Vec::with_capacity(writers);

    for tid in 0..writers {
        let log = shared.clone();
        let b = Arc::clone(&barrier);
        handles.push(thread::spawn(move || {
            let mut lats = Vec::with_capacity(ops_per_thread as usize);
            b.wait();
            for i in 0..ops_per_thread {
                let key = ((tid as u64) << 32) | i;
                let t = Instant::now();
                let out = log
                    .append_create(Some(term), make_create(key), 1_000)
                    .expect("shared append_create");
                lats.push(t.elapsed().as_nanos() as u64);
                assert!(!out.deduplicated);
                black_box(out);
            }
            lats
        }));
    }

    barrier.wait();
    let t0 = Instant::now();
    let mut all_lats = Vec::with_capacity(writers * ops_per_thread as usize);
    for h in handles {
        all_lats.extend(h.join().expect("create writer join"));
    }
    let dt = t0.elapsed();
    let syncs = shared.wal_sync_count().saturating_sub(syncs_before);
    let total_ops = (writers as u64) * ops_per_thread;
    let (p50, p99) = percentiles_us(&mut all_lats);
    let label = format!("shared create (W={writers:>2})");
    let note = format!("N={total_ops}");
    print_shared_row(
        &label,
        total_ops as f64 / dt.as_secs_f64(),
        syncs,
        Some(total_ops as f64 / syncs.max(1) as f64),
        p50,
        p99,
        &note,
    );
}

fn bench_shared_lifecycle(term: LeaderTerm, writers: usize, jobs_per_thread: u64) {
    let tmp = TempDir::new("rvisor-bench-shared-lifecycle");
    let shared = open_shared_always(&tmp.0, term);
    let syncs_before = shared.wal_sync_count();
    let barrier = Arc::new(Barrier::new(writers + 1));
    let mut handles = Vec::with_capacity(writers);

    for tid in 0..writers {
        let log = shared.clone();
        let b = Arc::clone(&barrier);
        handles.push(thread::spawn(move || {
            let mut lats = Vec::with_capacity((jobs_per_thread * 3) as usize);
            let worker_id = (tid as u64) + 1;
            b.wait();
            for j in 0..jobs_per_thread {
                let key = ((tid as u64) << 32) | j;
                let t = Instant::now();
                let out = log
                    .append_create(Some(term), make_create(key), 1_000)
                    .expect("lifecycle append_create");
                lats.push(t.elapsed().as_nanos() as u64);
                let jid = out.job_id;

                let t = Instant::now();
                let pout = log
                    .append_placement(
                        term,
                        PlacementRecord::assigned(
                            jid,
                            worker_id,
                            Attempt(1),
                            PlacementEpoch(1),
                            1,
                            j,
                            1_000,
                        ),
                    )
                    .expect("lifecycle append_placement");
                lats.push(t.elapsed().as_nanos() as u64);
                black_box(pout);

                let t = Instant::now();
                let eout = log
                    .append_exit(
                        term,
                        ExitRecord {
                            record_version: RECORD_VERSION,
                            job_id: jid,
                            reason: ExitReason::Exited,
                            worker_id,
                            epoch: PlacementEpoch(1),
                            attempt: Attempt(1),
                            exit_code: 0,
                            exited_at_unix_ms: 2_000,
                            cpu_usec_total: 0,
                            mem_byte_ms_total: 0,
                        },
                    )
                    .expect("lifecycle append_exit");
                lats.push(t.elapsed().as_nanos() as u64);
                black_box(eout);
            }
            lats
        }));
    }

    barrier.wait();
    let t0 = Instant::now();
    let mut all_lats = Vec::with_capacity(writers * (jobs_per_thread * 3) as usize);
    for h in handles {
        all_lats.extend(h.join().expect("lifecycle writer join"));
    }
    let dt = t0.elapsed();
    let syncs = shared.wal_sync_count().saturating_sub(syncs_before);
    let total_jobs = (writers as u64) * jobs_per_thread;
    let total_records = total_jobs * 3;
    let (p50, p99) = percentiles_us(&mut all_lats);
    let label = format!("shared lifecycle 3x (W={writers:>2})");
    let note = format!("N={total_records} ({total_jobs} jobs)");
    print_shared_row(
        &label,
        total_records as f64 / dt.as_secs_f64(),
        syncs,
        Some(total_records as f64 / syncs.max(1) as f64),
        p50,
        p99,
        &note,
    );
}

fn bench_shared_readers(term: LeaderTerm) {
    const SEED_JOBS: u64 = 1_000;
    const READER_WINDOW: Duration = Duration::from_millis(500);
    const BG_WRITERS: usize = 16;

    let tmp = TempDir::new("rvisor-bench-shared-readers");
    let seed_ids = seed_jobs(&tmp.0, term, SEED_JOBS, true);
    let shared = open_shared_always(&tmp.0, term);

    // 1. Baseline: 1 reader thread, 0 writers.
    {
        let mut lats = Vec::with_capacity(500_000);
        let t0 = Instant::now();
        let deadline = t0 + READER_WINDOW;
        let mut idx = 0usize;
        let mut found = 0u64;
        loop {
            let t = Instant::now();
            if t >= deadline {
                break;
            }
            let st = shared.query_job(seed_ids[idx]);
            lats.push(t.elapsed().as_nanos() as u64);
            found += u64::from(st.found);
            black_box(st);
            idx += 1;
            if idx == seed_ids.len() {
                idx = 0;
            }
        }
        let dt = t0.elapsed();
        let total = lats.len() as u64;
        assert_eq!(found, total);
        let (p50, p99) = percentiles_us(&mut lats);
        let note = format!("N={total}");
        print_shared_row(
            "shared query_job (baseline)",
            total as f64 / dt.as_secs_f64(),
            0,
            None,
            p50,
            p99,
            &note,
        );
    }

    // 2. Concurrent: 1 reader thread while W=16 writers continuously append_create.
    {
        let stop = Arc::new(AtomicBool::new(false));
        let measuring = Arc::new(AtomicBool::new(false));
        let writer_ops = Arc::new(AtomicU64::new(0));
        let barrier = Arc::new(Barrier::new(BG_WRITERS + 1));
        let mut handles = Vec::with_capacity(BG_WRITERS);

        for tid in 0..BG_WRITERS {
            let log = shared.clone();
            let stop_flag = Arc::clone(&stop);
            let meas_flag = Arc::clone(&measuring);
            let wr_ops = Arc::clone(&writer_ops);
            let b = Arc::clone(&barrier);
            handles.push(thread::spawn(move || {
                b.wait();
                let mut iter = 0u64;
                while !stop_flag.load(Ordering::Acquire) {
                    let key = ((tid as u64 + 1) << 32) | iter;
                    iter += 1;
                    let out = log
                        .append_create(Some(term), make_create(key), 1_000)
                        .expect("bg writer append_create");
                    black_box(out);
                    if meas_flag.load(Ordering::Relaxed) {
                        wr_ops.fetch_add(1, Ordering::Relaxed);
                    }
                }
            }));
        }

        let syncs_init = shared.wal_sync_count();
        barrier.wait();
        // Wait until background writers have completed several WAL syncs.
        while shared.wal_sync_count() < syncs_init + 4 {
            thread::yield_now();
        }

        let syncs_before = shared.wal_sync_count();
        measuring.store(true, Ordering::Release);
        let mut lats = Vec::with_capacity(500_000);
        let t0 = Instant::now();
        let deadline = t0 + READER_WINDOW;
        let mut idx = 0usize;
        let mut found = 0u64;
        loop {
            let t = Instant::now();
            if t >= deadline {
                break;
            }
            let st = shared.query_job(seed_ids[idx]);
            lats.push(t.elapsed().as_nanos() as u64);
            found += u64::from(st.found);
            black_box(st);
            idx += 1;
            if idx == seed_ids.len() {
                idx = 0;
            }
        }
        let dt = t0.elapsed();
        measuring.store(false, Ordering::Release);
        let syncs_after = shared.wal_sync_count();

        stop.store(true, Ordering::Release);
        for h in handles {
            h.join().expect("bg writer join");
        }

        let total = lats.len() as u64;
        assert_eq!(found, total);
        let window_syncs = syncs_after.saturating_sub(syncs_before);
        let window_writes = writer_ops.load(Ordering::Relaxed);
        let (p50, p99) = percentiles_us(&mut lats);
        let note = format!("N={total} (wr={window_writes})");
        print_shared_row(
            "shared query_job (W=16 wr)",
            total as f64 / dt.as_secs_f64(),
            window_syncs,
            Some(window_writes as f64 / window_syncs.max(1) as f64),
            p50,
            p99,
            &note,
        );
    }
}

fn bench_shared_batched_placements(term: LeaderTerm) {
    let configs: &[(usize, usize)] = &[(1, 128), (16, 16), (64, 8)];

    for &(batch_size, batches) in configs {
        let total_records = (batch_size * batches) as u64;

        // Batched: append_placements of `batch_size` records per call.
        {
            let tmp = TempDir::new("rvisor-bench-shared-place-batch");
            let job_ids = seed_jobs(&tmp.0, term, total_records, false);
            let shared = open_shared_always(&tmp.0, term);
            let syncs_before = shared.wal_sync_count();

            let chunks: Vec<Vec<(LeaderTerm, PlacementRecord)>> = job_ids
                .chunks(batch_size)
                .enumerate()
                .map(|(chunk_idx, chunk)| {
                    chunk
                        .iter()
                        .enumerate()
                        .map(|(i, &jid)| {
                            let seq = (chunk_idx * batch_size + i) as u64;
                            (
                                term,
                                PlacementRecord::assigned(
                                    jid,
                                    (seq & 63) + 1,
                                    Attempt(1),
                                    PlacementEpoch(1),
                                    1,
                                    seq,
                                    1_000,
                                ),
                            )
                        })
                        .collect()
                })
                .collect();

            let mut lats = Vec::with_capacity(batches);
            let t0 = Instant::now();
            for chunk in chunks {
                let t = Instant::now();
                let outs = shared.append_placements(chunk);
                lats.push(t.elapsed().as_nanos() as u64);
                for out in outs {
                    black_box(out.expect("append_placements"));
                }
            }
            let dt = t0.elapsed();
            let syncs = shared.wal_sync_count().saturating_sub(syncs_before);
            let (p50, p99) = percentiles_us(&mut lats);
            let label = format!("shared append_placements (B={batch_size:>2})");
            let note = format!("N={total_records} ({batches}x{batch_size})");
            print_shared_row(
                &label,
                total_records as f64 / dt.as_secs_f64(),
                syncs,
                Some(total_records as f64 / syncs.max(1) as f64),
                p50,
                p99,
                &note,
            );
        }

        // Loop: append_placement one record at a time for the same records.
        {
            let tmp = TempDir::new("rvisor-bench-shared-place-loop");
            let job_ids = seed_jobs(&tmp.0, term, total_records, false);
            let shared = open_shared_always(&tmp.0, term);
            let syncs_before = shared.wal_sync_count();

            let chunks: Vec<Vec<(LeaderTerm, PlacementRecord)>> = job_ids
                .chunks(batch_size)
                .enumerate()
                .map(|(chunk_idx, chunk)| {
                    chunk
                        .iter()
                        .enumerate()
                        .map(|(i, &jid)| {
                            let seq = (chunk_idx * batch_size + i) as u64;
                            (
                                term,
                                PlacementRecord::assigned(
                                    jid,
                                    (seq & 63) + 1,
                                    Attempt(1),
                                    PlacementEpoch(1),
                                    1,
                                    seq,
                                    1_000,
                                ),
                            )
                        })
                        .collect()
                })
                .collect();

            let mut lats = Vec::with_capacity(batches);
            let t0 = Instant::now();
            for chunk in chunks {
                let t = Instant::now();
                for (lt, rec) in chunk {
                    let out = shared.append_placement(lt, rec).expect("append_placement");
                    black_box(out);
                }
                lats.push(t.elapsed().as_nanos() as u64);
            }
            let dt = t0.elapsed();
            let syncs = shared.wal_sync_count().saturating_sub(syncs_before);
            let (p50, p99) = percentiles_us(&mut lats);
            let label = format!("shared append_placement  (B={batch_size:>2})");
            let note = format!("N={total_records} ({batches}x{batch_size})");
            print_shared_row(
                &label,
                total_records as f64 / dt.as_secs_f64(),
                syncs,
                Some(total_records as f64 / syncs.max(1) as f64),
                p50,
                p99,
                &note,
            );
        }
    }
}

fn bench_shared_group_commit() {
    let term = LeaderTerm(1);
    let probe = TempDir::new("rvisor-bench-shared-fs");
    let fs_desc =
        detect_tempdir_filesystem(&probe.0).unwrap_or_else(|| "not determined".to_string());
    drop(probe);

    println!("--- SharedShardLog group-commit (SyncMode::Always, file-backed WAL) ---");
    println!("tempdir filesystem: {fs_desc}");
    println!(
        "note: lifecycle counts 3 durable records/job as 3 ops (jobs/s = ops/s / 3); \
         placement rows report per-batch latency for B records; \
         reader rows run 1 thread over 1000 seeded jobs (syncs/rec/sync reflect background writers)"
    );
    println!(
        "{:<32} {:>10} {:>8} {:>8} {:>11} {:>11}  notes",
        "benchmark", "ops/s", "syncs", "rec/sync", "p50 us", "p99 us"
    );

    const CREATE_OPS_PER_THREAD: u64 = 200;
    for &w in &[1usize, 4, 16, 64] {
        bench_shared_creates(term, w, CREATE_OPS_PER_THREAD);
    }

    const LIFECYCLE_JOBS_PER_THREAD: u64 = 64;
    for &w in &[1usize, 4, 16, 64] {
        bench_shared_lifecycle(term, w, LIFECYCLE_JOBS_PER_THREAD);
    }

    bench_shared_readers(term);
    bench_shared_batched_placements(term);
}

fn main() {
    println!("=== rvisor-infra-log release benchmarks ===");
    bench_in_memory();
    bench_wal_buffered_and_group_commit();
    bench_placement_lookups();
    bench_rpc();
    bench_shared_group_commit();
}
