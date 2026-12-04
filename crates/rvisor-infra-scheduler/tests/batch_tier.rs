#![forbid(unsafe_code)]

//! `JobTier::Batch`: deferred on a busy fleet, placed when room appears or on an idle fleet (also
//! when another job is stuck), placed as spot at its start deadline, back in the backlog after a
//! refusal, and deferred across a scheduler restart.

use std::fs;
use std::io::{ErrorKind, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rvisor_infra_log::SharedShardLog;
use rvisor_infra_log::raft::{ClusterConfig, RaftConfig, WalDurability};
use rvisor_infra_membership::{
    GroupId, MembershipConfig, MembershipNode, MembershipServer, ReplicaEndpoint, ReplicaRole,
};
use rvisor_infra_scheduler::{
    SchedulerConfig, SchedulerServer, ShardWatermark, TelemetryReconcileOutcome,
    WorkerTelemetryBatch,
};
use rvisor_protocol::{
    AdmitDecision, AffinityHint, BlobClass, BlobId, BlobTag, CreateFlags, CreateMode, ExitReason,
    ExitRecord, ExitReport, FrameHeader, HashAlgorithm, HostArch, HostProbe, JobCreateRequest,
    JobId, JobKind, JobTier, JoinRequest, JoinResponse, PreemptionOutcome, RECORD_VERSION,
    RefusalReason, SpawnAdmitReply, SpawnItem, WorkerMessage,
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

fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(1_000, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

fn send_frame(stream: &mut TcpStream, msg: &WorkerMessage, correlation_id: u64) {
    stream
        .write_all(&msg.encode_frame(correlation_id).expect("encode frame"))
        .expect("write frame");
}

fn try_read_frame(stream: &mut TcpStream, timeout: Duration) -> Option<WorkerMessage> {
    stream.set_read_timeout(Some(timeout)).unwrap();
    let mut hdr_buf = [0u8; FrameHeader::WIRE_LEN];
    match stream.read_exact(&mut hdr_buf) {
        Ok(()) => {
            let hdr = FrameHeader::decode(&hdr_buf).expect("decode header");
            let mut full = hdr_buf.to_vec();
            let mut payload = vec![0u8; hdr.payload_len as usize];
            stream.read_exact(&mut payload).expect("read payload");
            full.extend_from_slice(&payload);
            Some(WorkerMessage::decode_frame(&full).expect("decode").1)
        }
        Err(err) if matches!(err.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => None,
        Err(err) => panic!("unexpected read error: {err}"),
    }
}

/// Spawn items received within `window`.
fn spawns_within(stream: &mut TcpStream, window: Duration) -> Vec<SpawnItem> {
    let deadline = Instant::now() + window;
    let mut items = Vec::new();
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return items;
        }
        match try_read_frame(stream, left) {
            Some(WorkerMessage::SpawnBatch(b)) => items.extend(b.items),
            Some(_) => {}
            None => return items,
        }
    }
}

/// Wait until every job in `job_ids` is spawned on `stream`, in that order, with arrival times.
fn wait_spawns(
    stream: &mut TcpStream,
    job_ids: &[JobId],
    timeout: Duration,
) -> Vec<(SpawnItem, u64)> {
    let deadline = Instant::now() + timeout;
    let mut seen: Vec<(SpawnItem, u64)> = Vec::new();
    while !job_ids
        .iter()
        .all(|j| seen.iter().any(|(i, _)| i.job_id == *j))
    {
        let left = deadline.saturating_duration_since(Instant::now());
        assert!(
            !left.is_zero(),
            "{job_ids:?} not all spawned within {timeout:?}"
        );
        if let Some(WorkerMessage::SpawnBatch(b)) = try_read_frame(stream, left) {
            let at = now_unix_ms();
            seen.extend(b.items.into_iter().map(|i| (i, at)));
        }
    }
    job_ids
        .iter()
        .map(|j| *seen.iter().find(|(i, _)| i.job_id == *j).unwrap())
        .collect()
}

fn wait_spawn(stream: &mut TcpStream, job_id: JobId, timeout: Duration) -> (SpawnItem, u64) {
    wait_spawns(stream, &[job_id], timeout)[0]
}

fn probe(reclaimable: bool) -> HostProbe {
    HostProbe {
        arch: HostArch::X86_64,
        cpu_feature_fingerprint: [0x11; 32],
        total_memory_mib: 8192,
        total_cpu_millis: 4000,
        has_kvm: false,
        vivid: false,
        vivid_partial_restore: false,
        reclaimable,
        reclaim_notice_ms: if reclaimable { 30_000 } else { 0 },
        gpu_count: 0,
        gpu_classes: Vec::new(),
        kernel_major: 6,
        kernel_minor: 12,
        page_size_bytes: 4096,
        user_va_bits: 47,
        warden_build_digest: [0x22; 32],
    }
}

fn join(sched: &SchedulerServer, identity: &str, reclaimable: bool) -> (TcpStream, JoinResponse) {
    let addr: SocketAddr = sched.local_addr();
    let mut stream = TcpStream::connect(addr).expect("connect");
    let _ = stream.set_nodelay(true);
    stream
        .set_write_timeout(Some(Duration::from_secs(3)))
        .unwrap();
    send_frame(
        &mut stream,
        &WorkerMessage::JoinRequest(JoinRequest {
            min_protocol_version: rvisor_protocol::MIN_SUPPORTED_PROTOCOL_VERSION,
            max_protocol_version: rvisor_protocol::PROTOCOL_VERSION,
            identity: identity.into(),
            listen_addr: "127.0.0.1:0".into(),
            tunnel_addr: String::new(),
            probe: probe(reclaimable),
        }),
        1,
    );
    match try_read_frame(&mut stream, Duration::from_secs(3)) {
        Some(WorkerMessage::JoinResponse(resp)) => (stream, resp),
        other => panic!("expected JoinResponse, got {other:?}"),
    }
}

fn create(
    log: &SharedShardLog,
    seed: u8,
    tier: JobTier,
    cpu_millis: u32,
    start_deadline_unix_ms: u64,
) -> JobId {
    let now = now_unix_ms();
    let req = JobCreateRequest {
        gpu_count: 0,
        gpu_kind: rvisor_protocol::GpuKind::ANY,
        record_version: RECORD_VERSION,
        blob_tag: BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index),
        kind: JobKind::Sandbox,
        shape_class: 1,
        tenant_id: 7,
        request_id: [seed; 16],
        manifest_digest: [0u8; 32],
        spec_digest: [0xCD; 32],
        cpu_millis,
        memory_mib: 256,
        deadline_unix_ms: now + 60_000,
        flags: CreateFlags::new(CreateMode::Create, tier, PreemptionOutcome::Move, false),
        policy_id: 1,
        affinity_hint: AffinityHint::default(),
        job_id: JobId::ZERO,
        runtime: rvisor_protocol::JobRuntime::Rvisor,
        batch_start_deadline_unix_ms: start_deadline_unix_ms,
        expected_incarnation: 0,
        environment_id: 0,
        mesh_ids: [0; 4],
        attribution_id: [0; 16],
        origin_request_id: [0; 16],
    };
    log.append_create(None, req, now).expect("create").job_id
}

fn wait_deferred(sched: &SchedulerServer, job_id: JobId, timeout: Duration) -> u64 {
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(&(_, d)) = sched
            .deferred_batch_jobs()
            .iter()
            .find(|(j, _)| *j == job_id)
        {
            return d;
        }
        assert!(Instant::now() < deadline, "{job_id:?} never deferred");
        thread::sleep(Duration::from_millis(5));
    }
}

fn refuse(stream: &mut TcpStream, item: &SpawnItem, corr: u64) {
    send_frame(
        stream,
        &WorkerMessage::SpawnAdmitReply(SpawnAdmitReply {
            request_id: item.request_id,
            job_id: item.job_id,
            attempt: item.attempt,
            decision: AdmitDecision::Refused(RefusalReason::NoCapacity),
        }),
        corr,
    );
}

fn exit(stream: &mut TcpStream, join: &JoinResponse, item: &SpawnItem, corr: u64) {
    send_frame(
        stream,
        &WorkerMessage::SpawnAdmitReply(SpawnAdmitReply {
            request_id: item.request_id,
            job_id: item.job_id,
            attempt: item.attempt,
            decision: AdmitDecision::Admitted,
        }),
        corr,
    );
    send_frame(
        stream,
        &WorkerMessage::ExitReport(ExitReport {
            lease_term: join.lease_term,
            record: ExitRecord {
                record_version: RECORD_VERSION,
                job_id: item.job_id,
                reason: ExitReason::Exited,
                worker_id: join.worker_id,
                epoch: item.epoch,
                attempt: item.attempt,
                exit_code: 0,
                exited_at_unix_ms: now_unix_ms(),
                cpu_usec_total: 0,
                mem_byte_ms_total: 0,
            },
            result: BlobId::ZERO,
        }),
        corr + 1,
    );
}

#[test]
fn batch_waits_on_a_busy_fleet_while_later_jobs_place_past_it_and_starts_when_room_appears() {
    let sched =
        SchedulerServer::start(SchedulerConfig::embedded_in_memory("127.0.0.1:0")).expect("start");
    let log = sched.shared_log().expect("embedded log").clone();
    let (mut w, wj) = join(&sched, "busy-1", false);

    let big_a = create(&log, 1, JobTier::OnDemand, 1500, 0);
    let big_b = create(&log, 2, JobTier::OnDemand, 1500, 0);
    let bigs = wait_spawns(&mut w, &[big_a, big_b], Duration::from_secs(3));
    let (item_a, item_b) = (bigs[0].0, bigs[1].0);

    let start_deadline = now_unix_ms() + 60_000;
    let batch = create(&log, 3, JobTier::Batch, 1000, start_deadline);
    assert_eq!(
        wait_deferred(&sched, batch, Duration::from_secs(3)),
        start_deadline
    );

    let spot = create(&log, 4, JobTier::Spot, 500, 0);
    let on_demand = create(&log, 5, JobTier::OnDemand, 500, 0);
    let mut placed: Vec<JobId> = spawns_within(&mut w, Duration::from_millis(600))
        .iter()
        .map(|i| i.job_id)
        .collect();
    placed.sort();
    assert_eq!(
        placed,
        vec![spot, on_demand],
        "later jobs place past the waiting batch job"
    );
    assert_eq!(sched.deferred_batch_jobs(), vec![(batch, start_deadline)]);

    let t0 = Instant::now();
    exit(&mut w, &wj, &item_a, 10);
    exit(&mut w, &wj, &item_b, 20);
    let (item, _) = wait_spawn(&mut w, batch, Duration::from_secs(3));
    assert_eq!(item.job_id, batch);
    assert!(t0.elapsed() < Duration::from_secs(2), "{:?}", t0.elapsed());
    assert!(sched.deferred_batch_jobs().is_empty());
}

#[test]
fn batch_starts_at_once_on_an_idle_fleet() {
    let sched =
        SchedulerServer::start(SchedulerConfig::embedded_in_memory("127.0.0.1:0")).expect("start");
    let log = sched.shared_log().expect("embedded log").clone();
    let (mut w, _) = join(&sched, "idle-1", false);

    let t0 = Instant::now();
    let batch = create(&log, 1, JobTier::Batch, 1000, now_unix_ms() + 600_000);
    wait_spawn(&mut w, batch, Duration::from_secs(2));
    assert!(t0.elapsed() < Duration::from_secs(2), "{:?}", t0.elapsed());
}

#[test]
fn batch_is_placed_as_spot_at_its_start_deadline_on_a_busy_fleet() {
    let sched =
        SchedulerServer::start(SchedulerConfig::embedded_in_memory("127.0.0.1:0")).expect("start");
    let log = sched.shared_log().expect("embedded log").clone();
    let (mut steady, _) = join(&sched, "steady", false);
    let (mut reclaimable, _) = join(&sched, "reclaimable", true);

    let filler = create(&log, 1, JobTier::OnDemand, 3000, 0);
    wait_spawn(&mut steady, filler, Duration::from_secs(3));

    let start_deadline = now_unix_ms() + 4_000;
    let batch = create(&log, 2, JobTier::Batch, 1500, start_deadline);
    wait_deferred(&sched, batch, Duration::from_secs(3));
    let quiet = Duration::from_millis(start_deadline.saturating_sub(now_unix_ms() + 500));
    assert!(spawns_within(&mut reclaimable, quiet).is_empty());
    assert!(spawns_within(&mut steady, Duration::from_millis(1)).is_empty());

    let (_, spawned_at) = wait_spawn(&mut reclaimable, batch, Duration::from_secs(3));
    assert!(
        spawned_at >= start_deadline,
        "spawned {}ms early",
        start_deadline - spawned_at
    );
    assert!(
        spawned_at < start_deadline + 2_000,
        "spawned {}ms late",
        spawned_at - start_deadline
    );
    assert!(sched.deferred_batch_jobs().is_empty());
}

#[test]
fn deferral_survives_a_scheduler_restart_with_the_record_deadline() {
    let tmp = TempDir::new("rvisor-sched-batch-restart");
    let start_deadline = now_unix_ms() + 5_000;
    let batch = {
        let mut sched =
            SchedulerServer::start(SchedulerConfig::embedded("127.0.0.1:0", tmp.0.clone()))
                .expect("start first");
        let log = sched.shared_log().expect("embedded log").clone();
        let batch = create(&log, 1, JobTier::Batch, 3000, start_deadline);
        assert_eq!(
            wait_deferred(&sched, batch, Duration::from_secs(3)),
            start_deadline
        );
        sched.shutdown();
        batch
    };

    thread::sleep(Duration::from_millis(300));
    let sched = SchedulerServer::start(SchedulerConfig::embedded("127.0.0.1:0", tmp.0.clone()))
        .expect("start second");
    assert_eq!(
        wait_deferred(&sched, batch, Duration::from_secs(3)),
        start_deadline
    );
    let (mut w, _) = join(&sched, "after-restart", false);
    let (_, spawned_at) = wait_spawn(&mut w, batch, Duration::from_secs(5));
    assert!(
        spawned_at >= start_deadline,
        "spawned {}ms early",
        start_deadline - spawned_at
    );
    assert!(
        spawned_at < start_deadline + 2_000,
        "spawned {}ms late",
        spawned_at - start_deadline
    );
}

/// Starts within 2 s although `blocker` stays waiting on the shard.
fn batch_starts_past(sched: &SchedulerServer, log: &SharedShardLog, w: &mut TcpStream, seed: u8) {
    let t0 = Instant::now();
    let batch = create(log, seed, JobTier::Batch, 100, now_unix_ms() + 60_000);
    wait_spawn(w, batch, Duration::from_secs(3));
    assert!(t0.elapsed() < Duration::from_secs(2), "{:?}", t0.elapsed());
    assert!(sched.deferred_batch_jobs().is_empty());
}

#[test]
fn a_job_larger_than_every_worker_does_not_hold_back_batch_on_an_idle_fleet() {
    let sched =
        SchedulerServer::start(SchedulerConfig::embedded_in_memory("127.0.0.1:0")).expect("start");
    let log = sched.shared_log().expect("embedded log").clone();
    let (mut w, _) = join(&sched, "idle", false);
    create(&log, 1, JobTier::OnDemand, 100_000, 0);
    assert!(spawns_within(&mut w, Duration::from_millis(300)).is_empty());
    batch_starts_past(&sched, &log, &mut w, 2);
}

#[test]
fn a_refused_job_in_backoff_does_not_hold_back_batch() {
    let sched =
        SchedulerServer::start(SchedulerConfig::embedded_in_memory("127.0.0.1:0")).expect("start");
    let log = sched.shared_log().expect("embedded log").clone();
    let (mut w, _) = join(&sched, "refuser", false);
    let stuck = create(&log, 1, JobTier::OnDemand, 500, 0);
    let (item, _) = wait_spawn(&mut w, stuck, Duration::from_secs(3));
    refuse(&mut w, &item, 10);
    batch_starts_past(&sched, &log, &mut w, 2);
}

#[test]
fn on_demand_waiting_for_steady_capacity_does_not_hold_back_batch_on_idle_spot_workers() {
    let sched =
        SchedulerServer::start(SchedulerConfig::embedded_in_memory("127.0.0.1:0")).expect("start");
    let log = sched.shared_log().expect("embedded log").clone();
    let (mut steady, _) = join(&sched, "steady", false);
    let (mut spot_a, _) = join(&sched, "spot-a", true);
    let (mut spot_b, _) = join(&sched, "spot-b", true);
    let full = create(&log, 1, JobTier::OnDemand, 4000, 0);
    wait_spawn(&mut steady, full, Duration::from_secs(3));
    create(&log, 2, JobTier::OnDemand, 1000, 0);

    let t0 = Instant::now();
    let batch = create(&log, 3, JobTier::Batch, 500, now_unix_ms() + 60_000);
    let deadline = Instant::now() + Duration::from_secs(3);
    let on_spot = loop {
        assert!(Instant::now() < deadline, "batch never started");
        if spawns_within(&mut spot_a, Duration::from_millis(50))
            .iter()
            .any(|i| i.job_id == batch)
            || spawns_within(&mut spot_b, Duration::from_millis(50))
                .iter()
                .any(|i| i.job_id == batch)
        {
            break true;
        }
    };
    assert!(on_spot);
    assert!(t0.elapsed() < Duration::from_secs(2), "{:?}", t0.elapsed());
    assert!(spawns_within(&mut steady, Duration::from_millis(1)).is_empty());
}

#[test]
fn a_refused_batch_job_goes_back_to_the_backlog_with_its_deadline() {
    let sched =
        SchedulerServer::start(SchedulerConfig::embedded_in_memory("127.0.0.1:0")).expect("start");
    let log = sched.shared_log().expect("embedded log").clone();
    let (mut w, _) = join(&sched, "refuser", false);
    let start_deadline = now_unix_ms() + 60_000;
    let batch = create(&log, 1, JobTier::Batch, 100, start_deadline);
    let (item, _) = wait_spawn(&mut w, batch, Duration::from_secs(3));
    refuse(&mut w, &item, 10);
    assert_eq!(
        wait_deferred(&sched, batch, Duration::from_secs(3)),
        start_deadline
    );
}

#[test]
fn telemetry_watermarks_from_multiple_shards_hold_50_percent_headroom() {
    let sched =
        SchedulerServer::start(SchedulerConfig::embedded_in_memory("127.0.0.1:0")).expect("start");
    let log = sched.shared_log().expect("embedded log").clone();
    let (mut w, wj) = join(&sched, "multi-shard-worker", false);
    let dl = Instant::now() + Duration::from_secs(3);
    while sched.worker_count() == 0 && Instant::now() < dl {
        thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(sched.worker_count(), 1);
    assert_eq!(sched.effective_batch_room_shards(), 1);

    // Worker reports a watermark from peer shard 1 -> effective divisor rises to 2 ({0, 1}) even
    // though `batch_room_shards` is still 1. Fleet total is 4000m CPU -> 50% headroom leaves 2000m
    // -> this shard's share is 1000m.
    let outcome = sched.apply_telemetry(WorkerTelemetryBatch {
        worker_id: wj.worker_id,
        lease_term: wj.lease_term,
        telemetry_seq: 1,
        observed_at_ms: now_unix_ms(),
        free_cpu_millis: 4000,
        free_memory_mib: 8192,
        active_jobs: 0,
        draining: false,
        reclaim_notice_ms: 0,
        shard_watermarks: vec![ShardWatermark {
            shard_id: 1,
            last_applied_sequence: 1,
        }],
    });
    assert!(matches!(outcome, TelemetryReconcileOutcome::Applied { .. }));
    assert_eq!(sched.effective_batch_room_shards(), 2);

    let start_deadline = now_unix_ms() + 60_000;
    let b1 = create(&log, 1, JobTier::Batch, 800, start_deadline);
    let b2 = create(&log, 2, JobTier::Batch, 800, start_deadline);
    let b3 = create(&log, 3, JobTier::Batch, 800, start_deadline);

    // Only one 800m job fits inside the 1000m per-shard share (remaining room (2000-800)/2 = 600m
    // < 800m); the other two stay deferred.
    let spawned = spawns_within(&mut w, Duration::from_millis(600));
    assert_eq!(
        spawned.len(),
        1,
        "expected only 1 batch job within 1/2 fleet room, got {spawned:?}"
    );
    assert!(matches!(spawned[0].job_id, id if id == b1 || id == b2 || id == b3));
    assert_eq!(sched.deferred_batch_jobs().len(), 2);

    // Once the worker disconnects, its shard_watermarks no longer count and divisor returns to 1.
    drop(w);
    let dl = Instant::now() + Duration::from_secs(3);
    while sched.effective_batch_room_shards() != 1 && Instant::now() < dl {
        thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(sched.effective_batch_room_shards(), 1);
}

#[test]
fn c0_membership_discovers_all_shards_at_tick_zero_and_holds_50_percent_headroom() {
    let bound = MembershipNode::bind_ephemeral().expect("bind raft");
    let cluster_cfg = ClusterConfig::voters_only(vec![(1, bound.addr)]);
    let raft_cfg = RaftConfig::new(1, cluster_cfg, WalDurability::InMemory, None);
    let node = Arc::new(
        MembershipNode::spawn(MembershipConfig::default(), raft_cfg, Some(bound))
            .expect("spawn membership"),
    );
    let dl = Instant::now() + Duration::from_secs(5);
    while !node.is_leader() && Instant::now() < dl {
        thread::sleep(Duration::from_millis(5));
    }
    assert!(node.is_leader(), "single-node C0 failed to elect leader");

    // Register 3 sparse log shard groups BEFORE starting the scheduler.
    for shard_id in [0u16, 1, 4] {
        node.set_group_replicas(
            GroupId::log_shard(shard_id),
            vec![ReplicaEndpoint {
                node_id: u64::from(shard_id) + 1,
                raft_addr: format!("127.0.0.1:{}", 11_000 + shard_id),
                client_addr: format!("127.0.0.1:{}", 21_000 + shard_id),
                region_id: "us-east-1".into(),
                az_id: "us-east-1a".into(),
                role: ReplicaRole::Voter,
            }],
        )
        .expect("register log shard");
    }

    let mb_server = MembershipServer::bind_ephemeral(Arc::clone(&node)).expect("bind membership");
    let mb_addr = mb_server.local_addr();

    let mut cfg = SchedulerConfig::embedded_in_memory("127.0.0.1:0");
    cfg.batch_room_shards = 1;
    cfg.membership_addrs = vec![mb_addr];

    let mut sched = SchedulerServer::start(cfg).expect("start scheduler");
    // Before any worker joins or any job is placed (tick 0), C0 discovery already reports 3 shards.
    assert_eq!(sched.effective_batch_room_shards(), 3);

    let log = sched.shared_log().expect("embedded log").clone();
    let (mut w, _) = join(&sched, "c0-worker", false);

    // Worker has 4000m CPU -> 50% headroom leaves 2000m -> 2000 / 3 = 666m per shard.
    // Submitting three 600m batch jobs must place at most one (600m <= 666m < 1200m).
    let start_deadline = now_unix_ms() + 60_000;
    let _b1 = create(&log, 10, JobTier::Batch, 600, start_deadline);
    let _b2 = create(&log, 11, JobTier::Batch, 600, start_deadline);
    let _b3 = create(&log, 12, JobTier::Batch, 600, start_deadline);

    let spawned = spawns_within(&mut w, Duration::from_millis(600));
    assert_eq!(
        spawned.len(),
        1,
        "expected only 1 batch job within 1/3 C0-discovered fleet room, got {spawned:?}"
    );
    assert_eq!(sched.deferred_batch_jobs().len(), 2);

    sched.shutdown();
    mb_server.shutdown();
    node.shutdown();
}
