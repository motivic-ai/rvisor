#![forbid(unsafe_code)]

//! Direct and live-worker integration tests for [`FamilyRegistrySnapshotHook`],
//! wiring `rvisor-worker::SnapshotCommittedHook` into storage's durable
//! `rvisor_infra_registry::FamilyRegistry`.

use std::fs::{self, File};
use std::io::{ErrorKind, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Barrier};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_blob::{
    BlobStore, ENVELOPE_VERSION, FamilyArenaStore, IndexEnvelope, IndexKind, LocalDirStore,
};
use rvisor_infra_registry::{
    FamilyRegistry, MAX_LEASE_TTL_MS, ManualClock, RegistryError, SystemClock,
};
use rvisor_protocol::{
    Attempt, BlobClass, BlobId, BlobTag, ExitReason, ExitRecord, FrameHeader, HashAlgorithm, JobId,
    JobLimits, JobRuntime, JoinResponse, LeaderTerm, LeaseTerm, PlacementEpoch, RECORD_VERSION,
    ReadyOutcome, SnapshotMode, SnapshotParts, SnapshotRequest, SnapshotStatus, SpawnBatch,
    SpawnItem, SpawnMode, SpawnSource, TerminateRequest, TerminateStatus, WorkerMessage,
};
use rvisor_warden_control::{ControlCommand, RuntimeSnapshotCommitted, WardenControlServer};
use rvisor_worker::{
    DEFAULT_SNAPSHOT_LEASE_TTL_MS, FamilyRegistrySnapshotHook, SnapshotCommitEvent,
    SnapshotCommittedHook, WorkerConfig,
};

fn new_temp_dir(prefix: &str) -> tempfile::TempDir {
    tempfile::Builder::new()
        .prefix(&format!("{prefix}-"))
        .tempdir()
        .expect("create temp dir")
}

fn manifest_id(seed: u8) -> BlobId {
    BlobId::new(
        BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index),
        [seed; 32],
    )
}

fn make_commit_event(
    job_id: JobId,
    snapshot_id: u64,
    mode: SnapshotMode,
    manifest_blob_id: BlobId,
) -> SnapshotCommitEvent {
    SnapshotCommitEvent {
        job_id,
        snapshot_id,
        epoch: PlacementEpoch(1),
        mode,
        manifest_blob_id,
        captured_parts: SnapshotParts::FS_AND_MEMORY,
        duration_ms: 12,
    }
}

#[test]
fn constructor_rejects_invalid_ttl_and_default_ttl_succeeds() {
    let clock = Arc::new(ManualClock::new(1_000_000));
    let registry = Arc::new(FamilyRegistry::new(clock));

    assert!(matches!(
        FamilyRegistrySnapshotHook::new(Arc::clone(&registry), 0),
        Err(RegistryError::InvalidInput(_))
    ));
    assert!(matches!(
        FamilyRegistrySnapshotHook::new(Arc::clone(&registry), MAX_LEASE_TTL_MS + 1),
        Err(RegistryError::InvalidInput(_))
    ));

    let hook = FamilyRegistrySnapshotHook::with_default_ttl(Arc::clone(&registry));
    assert!(Arc::ptr_eq(hook.registry(), &registry));
    assert_eq!(hook.stats().registered, 0);
    assert_eq!(hook.stats().errors, 0);
    assert_eq!(hook.stats().last_error, None);
}

#[test]
fn first_snapshot_creates_family_and_persists_lease_across_reload() {
    let tmp = new_temp_dir("rvisor-family-hook-persist");
    let state_dir = tmp.path().join("registry");
    let now_ms = 10_000_000u64;
    let clock = Arc::new(ManualClock::new(now_ms));

    let registry = Arc::new(FamilyRegistry::open_or_create(&state_dir, clock.clone()).unwrap());
    let ttl_ms = 60_000u64;
    let hook = FamilyRegistrySnapshotHook::new(Arc::clone(&registry), ttl_ms).unwrap();

    let job_id = JobId::new(1, 42);
    let snap_id = manifest_id(0x11);
    assert_eq!(hook.family_for_job(job_id), None);

    hook.on_snapshot_committed(make_commit_event(job_id, 1, SnapshotMode::Pass, snap_id));

    let family_id = hook
        .family_for_job(job_id)
        .expect("first snapshot must allocate and record a FamilyId");
    let stats = hook.stats();
    assert_eq!(stats.registered, 1);
    assert_eq!(stats.errors, 0);
    assert_eq!(stats.last_error, None);

    // Reload durable FamilyRegistry from disk and verify family + lease survived.
    let reloaded = FamilyRegistry::open_or_create(&state_dir, clock).unwrap();
    let lease = reloaded
        .get_snapshot_lease(&snap_id)
        .expect("durable SnapshotLease must survive reload");
    assert_eq!(lease.snapshot_id, snap_id);
    assert_eq!(lease.family_id, Some(family_id));
    assert!(!lease.pinned);
    assert_eq!(lease.lease_expires_ms, now_ms + ttl_ms);
    assert!(lease.is_live_at(now_ms));

    let family = reloaded
        .get_family(family_id)
        .expect("FamilyRecord must survive reload");
    assert!(family.live_snapshots.contains(&snap_id));
    assert!(reloaded.global_roots().contains(&snap_id));
}

#[test]
fn subsequent_snapshots_across_all_modes_attach_to_same_family() {
    let tmp = new_temp_dir("rvisor-family-hook-modes");
    let state_dir = tmp.path().join("registry");
    let clock = Arc::new(ManualClock::new(20_000_000));
    let registry = Arc::new(FamilyRegistry::open_or_create(&state_dir, clock.clone()).unwrap());
    let hook = FamilyRegistrySnapshotHook::with_default_ttl(Arc::clone(&registry));

    let job_id = JobId::new(2, 7);
    let cases = [
        (1, SnapshotMode::Fork, manifest_id(0x21)),
        (2, SnapshotMode::Pass, manifest_id(0x22)),
        (3, SnapshotMode::Stop, manifest_id(0x23)),
        (4, SnapshotMode::Move, manifest_id(0x24)),
    ];

    for (seq, mode, snap) in cases {
        hook.on_snapshot_committed(make_commit_event(job_id, seq, mode, snap));
    }

    let family_id = hook
        .family_for_job(job_id)
        .expect("job must be bound to one family");
    assert_eq!(hook.stats().registered, 4);
    assert_eq!(hook.stats().errors, 0);
    assert_eq!(registry.family_count(), 1);

    let reloaded = FamilyRegistry::open_or_create(&state_dir, clock).unwrap();
    let family = reloaded.get_family(family_id).expect("family exists");
    assert_eq!(family.live_snapshots.len(), 4);
    for (_, _, snap) in cases {
        let lease = reloaded.get_snapshot_lease(&snap).expect("lease exists");
        assert_eq!(lease.family_id, Some(family_id));
        assert_eq!(
            lease.lease_expires_ms,
            20_000_000 + DEFAULT_SNAPSHOT_LEASE_TTL_MS
        );
        assert!(family.live_snapshots.contains(&snap));
    }
}

#[test]
fn prebound_family_attaches_directly_for_clone_or_resume() {
    let clock = Arc::new(ManualClock::new(30_000_000));
    let registry = Arc::new(FamilyRegistry::new(clock));
    let existing_family = registry.try_create_family(None).unwrap();

    let hook = FamilyRegistrySnapshotHook::with_default_ttl(Arc::clone(&registry));
    let resumed_job = JobId::new(3, 99);
    hook.bind_job_family(resumed_job, existing_family);
    assert_eq!(hook.family_for_job(resumed_job), Some(existing_family));

    let snap = manifest_id(0x31);
    hook.on_snapshot_committed(make_commit_event(resumed_job, 1, SnapshotMode::Fork, snap));

    assert_eq!(hook.stats().registered, 1);
    assert_eq!(hook.stats().errors, 0);
    assert_eq!(
        registry.family_count(),
        1,
        "pre-bound job must reuse existing family rather than creating a new one"
    );
    let lease = registry.get_snapshot_lease(&snap).unwrap();
    assert_eq!(lease.family_id, Some(existing_family));
}

#[test]
fn unbind_job_clears_tracking_without_dropping_registry_leases() {
    let clock = Arc::new(ManualClock::new(40_000_000));
    let registry = Arc::new(FamilyRegistry::new(clock));
    let hook = FamilyRegistrySnapshotHook::with_default_ttl(Arc::clone(&registry));

    let job_id = JobId::new(4, 15);
    let snap = manifest_id(0x41);
    hook.on_snapshot_committed(make_commit_event(job_id, 1, SnapshotMode::Stop, snap));

    let family_id = hook.family_for_job(job_id).expect("family allocated");
    assert_eq!(hook.unbind_job(job_id), Some(family_id));
    assert_eq!(hook.family_for_job(job_id), None);
    assert_eq!(hook.unbind_job(job_id), None);

    // Existing lease and family record in FamilyRegistry remain intact.
    let lease = registry
        .get_snapshot_lease(&snap)
        .expect("unbind_job must not remove existing SnapshotLease");
    assert_eq!(lease.family_id, Some(family_id));
    let family = registry
        .get_family(family_id)
        .expect("unbind_job must not remove FamilyRecord");
    assert!(family.live_snapshots.contains(&snap));
}

#[test]
fn error_resilience_with_root_stores_records_error_without_panicking() {
    let tmp = new_temp_dir("rvisor-family-hook-err");
    let blob_dir = tmp.path().join("blobs");
    let arena_dir = tmp.path().join("arenas");
    let state_dir = tmp.path().join("registry");

    let store: Arc<dyn BlobStore> = Arc::new(LocalDirStore::open(&blob_dir).unwrap());
    let arena = Arc::new(FamilyArenaStore::open(&arena_dir).unwrap());
    let clock = Arc::new(ManualClock::new(50_000_000));
    let registry = Arc::new(
        FamilyRegistry::open_or_create(&state_dir, clock)
            .unwrap()
            .with_root_stores(store, arena),
    );
    let hook = FamilyRegistrySnapshotHook::with_default_ttl(Arc::clone(&registry));

    // Unknown BlobId not uploaded to `blob_dir` or `arena_dir`.
    let missing_blob = manifest_id(0x55);
    let job_id = JobId::new(5, 1);
    hook.on_snapshot_committed(make_commit_event(
        job_id,
        1,
        SnapshotMode::Pass,
        missing_blob,
    ));

    let stats = hook.stats();
    assert_eq!(stats.registered, 0);
    assert_eq!(stats.errors, 1);
    let err_msg = stats
        .last_error
        .as_deref()
        .expect("last_error must be populated on RegistryError");
    assert!(
        err_msg.contains("job-002g000000000001"),
        "expected job_id in error message, got: {err_msg}"
    );
    assert!(
        registry.get_snapshot_lease(&missing_blob).is_none(),
        "failed registration must not leave a dangling lease"
    );
}

#[test]
fn concurrent_first_snapshots_for_same_job_converge_to_single_family() {
    let clock = Arc::new(ManualClock::new(60_000_000));
    let registry = Arc::new(FamilyRegistry::new(clock));
    let hook = Arc::new(FamilyRegistrySnapshotHook::with_default_ttl(Arc::clone(
        &registry,
    )));

    let job_id = JobId::new(6, 1);
    let threads = 4usize;
    let barrier = Arc::new(Barrier::new(threads));
    let snaps: Vec<BlobId> = (0..threads).map(|i| manifest_id(0x60 + i as u8)).collect();

    let mut handles = Vec::with_capacity(threads);
    for (i, &snap) in snaps.iter().enumerate() {
        let h = Arc::clone(&hook);
        let b = Arc::clone(&barrier);
        handles.push(thread::spawn(move || {
            b.wait();
            h.on_snapshot_committed(make_commit_event(
                job_id,
                (i + 1) as u64,
                SnapshotMode::Fork,
                snap,
            ));
        }));
    }
    for handle in handles {
        handle.join().expect("worker thread must not panic");
    }

    let stats = hook.stats();
    assert_eq!(stats.registered, threads as u64);
    assert_eq!(stats.errors, 0);

    let family_id = hook.family_for_job(job_id).expect("family assigned");
    for snap in snaps {
        let lease = registry.get_snapshot_lease(&snap).expect("lease recorded");
        assert_eq!(
            lease.family_id,
            Some(family_id),
            "all concurrent first snapshots must converge onto one FamilyId"
        );
    }
}

// =============================================================================
// Live rvisor-worker end-to-end test (reusing fake-warden loopback pattern)
// =============================================================================

fn write_fake_warden_launcher(dir: &Path) -> PathBuf {
    let exe = std::env::current_exe().expect("current_exe");
    let script_path = dir.join("fake-warden-family-hook.sh");
    let script = format!(
        "#!/bin/sh\n\
         SOCK=\"\"\n\
         BLOB=\"\"\n\
         JOURNAL=\"\"\n\
         while [ $# -gt 0 ]; do\n\
           case \"$1\" in\n\
             --control-socket) SOCK=\"$2\"; shift 2 ;;\n\
             --blob-dir) BLOB=\"$2\"; shift 2 ;;\n\
             --exit-journal) JOURNAL=\"$2\"; shift 2 ;;\n\
             *) shift ;;\n\
           esac\n\
         done\n\
         export RVISOR_FAMILY_HOOK_WARDEN_SOCK=\"$SOCK\"\n\
         export RVISOR_FAMILY_HOOK_WARDEN_BLOB=\"$BLOB\"\n\
         export RVISOR_FAMILY_HOOK_WARDEN_EXIT=\"$JOURNAL\"\n\
         exec \"{}\" --exact family_hook_warden_helper --nocapture\n",
        exe.display()
    );
    fs::write(&script_path, script).expect("write launcher");
    let mut perms = fs::metadata(&script_path).unwrap().permissions();
    perms.set_mode(0o755);
    fs::set_permissions(&script_path, perms).expect("chmod launcher");
    script_path
}

fn now_unix_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn write_exit_journal_atomic(path: &Path, rec: &ExitRecord) {
    if path.as_os_str().is_empty() {
        return;
    }
    let tmp = path.with_extension("exit.tmp");
    if let Ok(bytes) = rec.encode()
        && let Ok(mut f) = File::create(&tmp)
        && f.write_all(&bytes).is_ok()
    {
        let _ = fs::rename(&tmp, path);
    }
}

#[test]
fn family_hook_warden_helper() {
    let Ok(sock_path) = std::env::var("RVISOR_FAMILY_HOOK_WARDEN_SOCK") else {
        return;
    };
    let blob_dir =
        PathBuf::from(std::env::var("RVISOR_FAMILY_HOOK_WARDEN_BLOB").unwrap_or_default());
    let exit_journal =
        PathBuf::from(std::env::var("RVISOR_FAMILY_HOOK_WARDEN_EXIT").unwrap_or_default());

    let helper_start = Instant::now();
    let server = WardenControlServer::bind(&sock_path).expect("bind WardenControlServer");

    let start = match server.recv_command_timeout(Duration::from_secs(20)) {
        Ok(Some(ControlCommand::StartColdBoot(s))) => s,
        _ => return,
    };
    server.notify_ready().expect("notify_ready");

    loop {
        if helper_start.elapsed() >= Duration::from_secs(20) {
            break;
        }
        if server.lease_fence().is_some_and(|fence| fence.is_expired()) {
            break;
        }
        match server.recv_command_timeout(Duration::from_millis(10)) {
            Ok(Some(ControlCommand::Terminate(t))) => {
                let (reason, exit_code) = if t.grace_ms == 0 {
                    (ExitReason::Killed, 9)
                } else {
                    (ExitReason::Exited, 0)
                };
                let rec = ExitRecord {
                    record_version: RECORD_VERSION,
                    job_id: start.job_id,
                    reason,
                    worker_id: start.worker_id,
                    epoch: start.epoch,
                    attempt: start.attempt,
                    exit_code,
                    exited_at_unix_ms: now_unix_ms(),
                    cpu_usec_total: 0,
                    mem_byte_ms_total: 0,
                };
                write_exit_journal_atomic(&exit_journal, &rec);
                let _ = server.notify_exited(rec);
                thread::sleep(Duration::from_millis(15));
                break;
            }
            Ok(Some(ControlCommand::Snapshot {
                request,
                client_id,
                correlation_id,
            })) => {
                let store = LocalDirStore::open(&blob_dir).expect("open helper blob dir");
                let mut payload = b"RVSM".to_vec();
                payload.extend_from_slice(&start.job_id.to_le_bytes());
                payload.extend_from_slice(&request.epoch.0.to_le_bytes());
                payload.extend_from_slice(&correlation_id.to_le_bytes());
                payload.extend_from_slice(&now_unix_ms().to_le_bytes());
                let (manifest, _) = store
                    .put_index(&IndexEnvelope {
                        version: ENVELOPE_VERSION,
                        kind: IndexKind::Manifest,
                        refs: Vec::new(),
                        payload,
                    })
                    .expect("persist helper manifest");
                let _ = server.notify_snapshot_result(
                    client_id,
                    correlation_id,
                    Ok(RuntimeSnapshotCommitted {
                        manifest,
                        captured_parts: request.parts,
                        bytes_written: 0,
                    }),
                );
            }
            Ok(Some(_)) | Ok(None) => continue,
            Err(_) => break,
        }
    }
}

fn accept_with_timeout(listener: &TcpListener, timeout: Duration) -> TcpStream {
    listener.set_nonblocking(true).unwrap();
    let deadline = Instant::now() + timeout;
    loop {
        match listener.accept() {
            Ok((stream, _)) => {
                stream.set_nonblocking(false).unwrap();
                stream.set_nodelay(true).unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(5)))
                    .unwrap();
                stream
                    .set_write_timeout(Some(Duration::from_secs(5)))
                    .unwrap();
                return stream;
            }
            Err(e) if e.kind() == ErrorKind::WouldBlock && Instant::now() < deadline => {
                thread::sleep(Duration::from_millis(5));
            }
            Err(e) => panic!("worker did not connect within {timeout:?}: {e}"),
        }
    }
}

fn read_frame_raw(stream: &mut TcpStream) -> std::io::Result<(FrameHeader, WorkerMessage)> {
    let mut hdr_buf = [0u8; FrameHeader::WIRE_LEN];
    stream.read_exact(&mut hdr_buf)?;
    let hdr = FrameHeader::decode(&hdr_buf)
        .map_err(|e| std::io::Error::new(ErrorKind::InvalidData, e.to_string()))?;
    let mut full = Vec::with_capacity(FrameHeader::WIRE_LEN + hdr.payload_len as usize);
    full.extend_from_slice(&hdr_buf);
    let mut payload = vec![0u8; hdr.payload_len as usize];
    stream.read_exact(&mut payload)?;
    full.extend_from_slice(&payload);
    WorkerMessage::decode_frame(&full)
        .map_err(|e| std::io::Error::new(ErrorKind::InvalidData, e.to_string()))
}

fn write_msg_ver(stream: &mut TcpStream, version: u16, msg: &WorkerMessage, corr: u64) {
    let bytes = msg.encode_frame_with_version(version, corr).unwrap();
    stream.write_all(&bytes).unwrap();
}

fn make_in_process_worker_config(
    cp_addr: SocketAddr,
    blob_dir: &Path,
    journal_dir: &Path,
    warden_bin: &Path,
) -> WorkerConfig {
    WorkerConfig {
        control_plane: cp_addr.to_string(),
        listen: "127.0.0.1:0".into(),
        blob_dir: blob_dir.to_path_buf(),
        journal_dir: journal_dir.to_path_buf(),
        warden_bin: Some(warden_bin.to_path_buf()),
        identity: Some("family-hook-worker".into()),
        reclaimable: false,
        reclaim_notice_ms: 0,
        addr_file: None,
        region_id: 0,
        az_id: 0,
        vpc_id: 0,
        imds_endpoint: None,
        imds_poll_interval_ms: rvisor_worker::DEFAULT_IMDS_POLL_INTERVAL_MS,
        warden_pool_size: 0,
        exposure_reserve_ms: None,
        initial_drain_rate_bps: None,
        pass_interval_ms: 0,
        inherit_warden_stdout: false,
        peer_key_file: None,
        cgroup_root: None,
        pager_admin_sock: None,
        pager_sock: None,
        data_socket: None,
        data_worker_socket: None,
        data_namespace_prefix: None,
        gpu_scrub_command: None,
        gpu_scrub_timeout_ms: 60_000,
        gpu_broker_cgroup_parent: None,
        gpu_broker_uid: None,
        gpu_broker_gid: None,
        nvidia_driver_layer: None,
        spec_validator: None,
        snapshot_committed_hook: None,
        net: None,
        vivid: None,
        tls: None,
        upgrade_handover_sock: None,
        drain_sock: None,
        drain_control: None,
        job_lifecycle_hooks: Vec::new(),
        gpu_broker_manager: None,
        gpu_scrub_adapter: None,
        egress_proxy_admin_socket: None,
        egress_proxy_gateway_addr: None,
        secrets_seal_key_file: None,
        bucket_credential_resolver: None,
    }
}

fn make_spawn_item(req_byte: u8, shard: u16, seq: u64) -> SpawnItem {
    SpawnItem {
        gpu_count: 0,
        gpu_kind: rvisor_protocol::GpuKind::ANY,
        request_id: [req_byte; 16],
        job_id: JobId::new(shard, seq),
        attempt: Attempt(1),
        epoch: PlacementEpoch(1),
        source: SpawnSource::ColdBoot {
            spec: BlobId::new(
                BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index),
                [0xBB; 32],
            ),
        },
        mode: SpawnMode::Clone,
        runtime: JobRuntime::Warden,
        limits: JobLimits {
            cpu_millis: 100,
            memory_mib: 64,
        },
        deadline_unix_ms: 4_000_000_000_000,
        tenant_id: 0,
        environment_id: 0,
        mesh_ids: [0; 4],
        sealed_secrets: Vec::new(),
        vivid_cpu_tag: None,
    }
}

#[test]
fn live_worker_snapshot_commits_durably_into_family_registry() {
    let tmp = new_temp_dir("rvisor-live-family-hook");
    let blob_dir = tmp.path().join("blobs");
    let arena_dir = tmp.path().join("arenas");
    let registry_dir = tmp.path().join("registry");
    let journal_dir = tmp.path().join("journal");
    fs::create_dir_all(&blob_dir).unwrap();
    fs::create_dir_all(&journal_dir).unwrap();
    let warden_bin = write_fake_warden_launcher(tmp.path());

    let store: Arc<dyn BlobStore> = Arc::new(LocalDirStore::open(&blob_dir).unwrap());
    let arena = Arc::new(FamilyArenaStore::open(&arena_dir).unwrap());
    let clock = Arc::new(SystemClock);
    let registry = Arc::new(
        FamilyRegistry::open_or_create(&registry_dir, clock.clone())
            .unwrap()
            .with_root_stores(store, arena),
    );
    let hook = Arc::new(FamilyRegistrySnapshotHook::with_default_ttl(Arc::clone(
        &registry,
    )));

    let cp = TcpListener::bind("127.0.0.1:0").unwrap();
    let cp_addr = cp.local_addr().unwrap();

    let cfg = make_in_process_worker_config(cp_addr, &blob_dir, &journal_dir, &warden_bin)
        .with_snapshot_committed_hook(Arc::clone(&hook) as Arc<dyn SnapshotCommittedHook>);
    let worker_thread = thread::spawn(move || rvisor_worker::worker::run(cfg));

    let mut conn = accept_with_timeout(&cp, Duration::from_secs(3));
    let (hdr, _) = read_frame_raw(&mut conn).unwrap();
    write_msg_ver(
        &mut conn,
        rvisor_protocol::PROTOCOL_VERSION,
        &WorkerMessage::JoinResponse(JoinResponse {
            negotiated_protocol_version: rvisor_protocol::PROTOCOL_VERSION,
            worker_id: 912,
            lease_term: LeaseTerm(2),
            lease_duration_ms: 30_000,
            fence_margin_ms: 5_000,
            tunnel_key: [0x92; 32],
            telemetry_interval_ms: 5_000,
        }),
        hdr.correlation_id,
    );

    // 1. Spawn and ready a sandbox.
    let job_id = JobId::new(1, 1);
    write_msg_ver(
        &mut conn,
        rvisor_protocol::PROTOCOL_VERSION,
        &WorkerMessage::SpawnBatch(SpawnBatch {
            leader_term: LeaderTerm(3),
            lease_term: LeaseTerm(2),
            items: vec![make_spawn_item(0xC1, 1, 1)],
        }),
        100,
    );
    loop {
        let (_, m) = read_frame_raw(&mut conn).unwrap();
        if let WorkerMessage::SpawnReadyEvent(ev) = m {
            assert!(matches!(ev.outcome, ReadyOutcome::Ready { .. }));
            break;
        }
    }

    // 2. Trigger a committed SnapshotRequest (Pass) and a second one (Fork).
    write_msg_ver(
        &mut conn,
        rvisor_protocol::PROTOCOL_VERSION,
        &WorkerMessage::SnapshotRequest(SnapshotRequest {
            leader_term: LeaderTerm(3),
            lease_term: LeaseTerm(2),
            job_id,
            epoch: PlacementEpoch(1),
            mode: SnapshotMode::Pass,
            parts: SnapshotParts::FS_AND_MEMORY,
        }),
        201,
    );
    let pass_resp = loop {
        let (_, m) = read_frame_raw(&mut conn).unwrap();
        if let WorkerMessage::SnapshotResponse(r) = m {
            assert_eq!(r.status, SnapshotStatus::Committed);
            assert!(!r.manifest.is_zero());
            break r;
        }
    };

    write_msg_ver(
        &mut conn,
        rvisor_protocol::PROTOCOL_VERSION,
        &WorkerMessage::SnapshotRequest(SnapshotRequest {
            leader_term: LeaderTerm(3),
            lease_term: LeaseTerm(2),
            job_id,
            epoch: PlacementEpoch(1),
            mode: SnapshotMode::Fork,
            parts: SnapshotParts::FILESYSTEM,
        }),
        202,
    );
    let fork_resp = loop {
        let (_, m) = read_frame_raw(&mut conn).unwrap();
        if let WorkerMessage::SnapshotResponse(r) = m {
            assert_eq!(r.status, SnapshotStatus::Committed);
            assert!(!r.manifest.is_zero());
            break r;
        }
    };

    // 3. Verify hook observability & single family allocation.
    assert_ne!(
        pass_resp.manifest, fork_resp.manifest,
        "distinct snapshots should produce distinct manifest BlobIds"
    );
    let stats = hook.stats();
    assert_eq!(stats.registered, 2);
    assert_eq!(stats.errors, 0);
    assert_eq!(stats.last_error, None);
    let family_id = hook
        .family_for_job(job_id)
        .expect("worker snapshot must bind job to a FamilyId");

    // 4. Reload FamilyRegistry from disk and verify both committed manifests are
    //    durably registered and present in `global_roots()`.
    let reloaded = FamilyRegistry::open_or_create(&registry_dir, clock).unwrap();
    let global_roots = reloaded.global_roots();
    for manifest in [pass_resp.manifest, fork_resp.manifest] {
        let lease = reloaded
            .get_snapshot_lease(&manifest)
            .expect("committed manifest must be durably registered in FamilyRegistry");
        assert_eq!(lease.family_id, Some(family_id));
        assert!(
            global_roots.contains(&manifest),
            "committed manifest {manifest:?} must be present in reloaded global_roots()"
        );
    }

    // 5. Cleanly terminate sandbox and shut down worker.
    write_msg_ver(
        &mut conn,
        rvisor_protocol::PROTOCOL_VERSION,
        &WorkerMessage::TerminateRequest(TerminateRequest {
            leader_term: LeaderTerm(3),
            lease_term: LeaseTerm(2),
            job_id,
            epoch: PlacementEpoch(1),
            grace_ms: 1_000,
        }),
        300,
    );
    loop {
        let (_, m) = read_frame_raw(&mut conn).unwrap();
        if let WorkerMessage::TerminateResponse(r) = m {
            assert_eq!(r.status, TerminateStatus::Delivered);
            break;
        }
    }
    drop(conn);
    worker_thread
        .join()
        .expect("worker thread panicked")
        .expect("worker exit ok");
}
