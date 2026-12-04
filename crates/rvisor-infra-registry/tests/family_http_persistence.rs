#![forbid(unsafe_code)]

//! Integration tests for durable `FamilyRegistry` persistence (`families.bin`),
//! `CompositeLiveRootSource`, global GC protection of family base images & `BlobProfile`s,
//! `RegistryHttpServer` family/profile routes, and `ShardLogLiveRootSource` family protection.

use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rvisor_blob::{
    BlobId, BlobStore, ColdBootSpec, DEFAULT_BLOB_CAP, ExtentTree, FamilyArenaStore, FamilyId,
    IndexEnvelope, IndexKind, LocalDirStore, SnapshotKind, SnapshotManifest, SnapshotMode,
    SnapshotParts, format_key, hash_data, hash_index, hex_encode,
};
use rvisor_infra_log::{ShardLog, SharedShardLog};
use rvisor_infra_registry::{
    Clock, CompositeLiveRootSource, FAMILY_STATE_FILE_NAME, FAMILY_STATE_MAGIC,
    FAMILY_STATE_VERSION, FamilyCollector, FamilyRegistry, GarbageCollector, GcConfig, HttpRequest,
    InMemoryLiveRootSource, InMemoryVolumeRootSource, LiveRootSource, LocalStagingTier,
    MAX_LEASE_TTL_MS, ManifestRegistry, ManualClock, ProfileHintKey, RegistryError,
    RegistryHttpHandler, RegistryHttpServer, STATE_FILE_NAME, ShardLogLiveRootSource,
    StagingGarbageCollector, StagingGcConfig, open_unified_registries, verify_reachable_closure,
};
use rvisor_protocol::{
    AffinityHint, Attempt, CreateFlags, ExitReason, ExitRecord, JobCreateRequest, JobId, JobKind,
    JobRuntime, LeaderTerm, PlacementEpoch, PlacementRecord, RECORD_VERSION,
};

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "rvisor-reg-fam-http-{label}-{}-{n}",
            std::process::id()
        ));
        fs::create_dir_all(&path).expect("create temp dir");
        Self(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct ChildGuard(Child);

impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn fill_bytes(seed: u64, len: usize) -> Vec<u8> {
    let mut out = vec![0u8; len];
    let mut s = seed.wrapping_add(0x9e37_79b9_7f4a_7c15);
    for (i, b) in out.iter_mut().enumerate() {
        if i % 8 == 0 {
            s ^= s << 13;
            s ^= s >> 7;
            s ^= s << 17;
        }
        *b = ((s >> ((i & 7) * 8)) & 0xff) as u8;
    }
    out
}

fn http_request(addr: SocketAddr, method: &str, path: &str, body: &str) -> (u16, String) {
    let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(5)).expect("connect");
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .expect("read timeout");
    let req = format!(
        "{method} {path} HTTP/1.1\r\nHost: {addr}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(req.as_bytes()).expect("write request");
    let mut raw = String::new();
    stream.read_to_string(&mut raw).expect("read response");
    let status_line = raw.lines().next().unwrap_or("");
    let code = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse::<u16>().ok())
        .expect("parse HTTP status");
    let resp_body = raw
        .split_once("\r\n\r\n")
        .map(|(_, b)| b.to_owned())
        .unwrap_or_default();
    (code, resp_body)
}

fn job_create_req(
    manifest: Option<BlobId>,
    spec: Option<BlobId>,
    req_seq: u64,
    now_ms: u64,
) -> JobCreateRequest {
    let tag = manifest
        .or(spec)
        .expect("at least one of manifest/spec")
        .tag;
    JobCreateRequest {
        gpu_count: 0,
        gpu_kind: rvisor_protocol::GpuKind::ANY,
        record_version: RECORD_VERSION,
        blob_tag: tag,
        kind: JobKind::Sandbox,
        runtime: JobRuntime::Rvisor,
        shape_class: 1,
        tenant_id: 42,
        request_id: [req_seq as u8; 16],
        manifest_digest: manifest.map_or([0u8; 32], |b| b.digest),
        spec_digest: spec.map_or([0u8; 32], |b| b.digest),
        cpu_millis: 1000,
        memory_mib: 256,
        deadline_unix_ms: now_ms + 60_000,
        flags: CreateFlags(0),
        policy_id: 0,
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

fn resign_state_checksum(buf: &mut [u8]) {
    let body_len = buf.len() - 32;
    let digest = hash_data(&buf[..body_len]).digest;
    buf[body_len..].copy_from_slice(&digest);
}

#[test]
fn family_registry_persistence_reload_and_corruption_rejection() {
    let tmp = TempDir::new("persist");
    let state_dir = tmp.path().join("state");
    let clock = Arc::new(ManualClock::new(50_000));

    let base_a = hash_index(b"base-image-a");
    let base_b = hash_index(b"base-image-b");
    let snap_pinned = hash_index(b"snap-pinned");
    let snap_leased = hash_index(b"snap-leased");
    let snap_dropped = hash_index(b"snap-dropped");
    let snap_standalone = hash_index(b"snap-standalone");
    let prof_t1 = hash_index(b"profile-tenant-1");
    let hot_t1 = hash_index(b"hotset-tenant-1");
    let prof_t2 = hash_index(b"profile-tenant-2");

    let (f1, f2, f3, writes_before) = {
        let reg = FamilyRegistry::open_or_create(&state_dir, clock.clone()).unwrap();
        assert_eq!(reg.next_family_id(), 1);
        assert_eq!(reg.family_count(), 0);

        let f1 = reg.try_create_family(Some(base_a)).unwrap();
        let f2 = reg.try_create_family(Some(base_b)).unwrap();
        let f3 = reg.try_create_family(None).unwrap();
        assert_eq!(f1, FamilyId(1));
        assert_eq!(f2, FamilyId(2));
        assert_eq!(f3, FamilyId(3));

        // Multi-pinned snapshot (pin_count == 2 -> drop once -> pin_count == 1).
        reg.register_pinned_snapshot(snap_pinned, Some(f1), 8192)
            .unwrap();
        reg.register_pinned_snapshot(snap_pinned, Some(f1), 8192)
            .unwrap();
        assert!(reg.try_drop_snapshot(&snap_pinned).unwrap());

        // Leased snapshot + dropped snapshot to populate dead_snapshot_bytes & death timestamps.
        reg.register_leased_snapshot(snap_leased, Some(f1), 20_000, 12_288)
            .unwrap();
        reg.register_leased_snapshot(snap_dropped, Some(f1), 5_000, 4_096)
            .unwrap();
        clock.advance(1_500);
        assert!(reg.try_drop_family_snapshot(f1, &snap_dropped).unwrap());

        // Non-family standalone snapshot (protected by global_roots).
        reg.register_leased_snapshot(snap_standalone, None, 30_000, 0)
            .unwrap();

        // Tenant-isolated profile hints (with and without hot_set_hint_blob_id).
        reg.try_put_profile_hint(
            ProfileHintKey {
                target_blob: base_a,
                workload_key: "fn:infer".into(),
                tenant_id: 1,
            },
            prof_t1,
            Some(hot_t1),
            3,
            40_000,
        )
        .unwrap();
        reg.try_put_profile_hint(
            ProfileHintKey {
                target_blob: base_a,
                workload_key: "fn:infer".into(),
                tenant_id: 2,
            },
            prof_t2,
            None,
            1,
            40_000,
        )
        .unwrap();

        // Explicit save() is idempotent and ensures families.bin exists beside registry state.
        reg.save().unwrap();
        assert!(state_dir.join(FAMILY_STATE_FILE_NAME).exists());
        (f1, f2, f3, reg.total_registry_writes())
    };

    // Reopen from disk and verify every single record survived intact.
    let reloaded = FamilyRegistry::open_or_create(&state_dir, clock.clone()).unwrap();
    assert_eq!(reloaded.next_family_id(), 4);
    assert_eq!(reloaded.family_count(), 3);
    assert_eq!(reloaded.total_registry_writes(), writes_before);

    // Monotonic next_family_id across restart.
    let f4 = reloaded.try_create_family(None).unwrap();
    assert_eq!(f4, FamilyId(4));
    assert_eq!(reloaded.next_family_id(), 5);

    let rec1 = reloaded.get_family(f1).expect("f1 reloaded");
    assert_eq!(rec1.base_image, Some(base_a));
    assert_eq!(rec1.live_snapshots.len(), 2);
    assert!(rec1.live_snapshots.contains(&snap_pinned));
    assert!(rec1.live_snapshots.contains(&snap_leased));
    assert_eq!(rec1.total_written_bytes, 8192 + 12_288 + 4_096);
    assert_eq!(rec1.dead_snapshot_bytes, 4_096);
    assert_eq!(rec1.created_unix_ms, 50_000);
    assert_eq!(rec1.earliest_death_unix_ms, Some(51_500));
    assert_eq!(rec1.last_death_unix_ms, Some(51_500));

    let rec2 = reloaded.get_family(f2).expect("f2 reloaded");
    assert_eq!(rec2.base_image, Some(base_b));
    let rec3 = reloaded.get_family(f3).expect("f3 reloaded");
    assert_eq!(rec3.base_image, None);

    let lease_pinned = reloaded
        .get_snapshot_lease(&snap_pinned)
        .expect("pinned lease reloaded");
    assert!(lease_pinned.pinned);
    assert_eq!(lease_pinned.pin_count, 1);
    assert_eq!(lease_pinned.lease_expires_ms, u64::MAX);
    assert_eq!(lease_pinned.added_delta_bytes, 8192);
    assert_eq!(lease_pinned.family_id, Some(f1));

    let lease_ephemeral = reloaded
        .get_snapshot_lease(&snap_leased)
        .expect("leased snapshot reloaded");
    assert!(!lease_ephemeral.pinned);
    assert_eq!(lease_ephemeral.pin_count, 0);
    assert_eq!(lease_ephemeral.lease_expires_ms, 70_000);
    assert_eq!(lease_ephemeral.added_delta_bytes, 12_288);

    // Profile hints & tenant isolation preserved across reload.
    let h1 = reloaded
        .get_profile_hint(&ProfileHintKey {
            target_blob: base_a,
            workload_key: "fn:infer".into(),
            tenant_id: 1,
        })
        .expect("tenant 1 hint");
    assert_eq!(h1.profile_blob_id, prof_t1);
    assert_eq!(h1.hot_set_hint_blob_id, Some(hot_t1));
    assert_eq!(h1.generation, 3);
    assert_eq!(h1.lease_expires_unix_ms, 91_500);

    let h2 = reloaded
        .get_profile_hint(&ProfileHintKey {
            target_blob: base_a,
            workload_key: "fn:infer".into(),
            tenant_id: 2,
        })
        .expect("tenant 2 hint");
    assert_eq!(h2.profile_blob_id, prof_t2);
    assert_eq!(h2.hot_set_hint_blob_id, None);
    assert!(
        reloaded
            .get_profile_hint(&ProfileHintKey {
                target_blob: base_a,
                workload_key: "fn:infer".into(),
                tenant_id: 999,
            })
            .is_none()
    );

    // global_roots() returns family base_images, active profiles + hot hints, and every live
    // snapshot, family-scoped ones included (they reach shared blobs nothing else roots).
    let groots = reloaded.global_roots();
    for expected in [
        base_a,
        base_b,
        prof_t1,
        hot_t1,
        prof_t2,
        snap_standalone,
        snap_pinned,
        snap_leased,
    ] {
        assert!(
            groots.contains(&expected),
            "global_roots must include {expected:?}"
        );
    }
    assert!(
        !groots.contains(&snap_dropped),
        "a dropped snapshot is not a root"
    );

    // Corrupt file rejection tests.
    let file_path = state_dir.join(FAMILY_STATE_FILE_NAME);
    let valid_bytes = fs::read(&file_path).expect("read families.bin");
    assert_eq!(&valid_bytes[0..4], &FAMILY_STATE_MAGIC);
    assert_eq!(
        u16::from_le_bytes([valid_bytes[4], valid_bytes[5]]),
        FAMILY_STATE_VERSION
    );

    // 1. Single bit-flip -> checksum mismatch.
    let mut flipped = valid_bytes.clone();
    flipped[12] ^= 0x01;
    fs::write(&file_path, &flipped).unwrap();
    assert!(matches!(
        FamilyRegistry::open_or_create(&state_dir, clock.clone()),
        Err(RegistryError::StateFormat(_))
    ));

    // 2. Truncated file.
    fs::write(&file_path, &valid_bytes[..16]).unwrap();
    assert!(matches!(
        FamilyRegistry::open_or_create(&state_dir, clock.clone()),
        Err(RegistryError::StateFormat(_))
    ));

    // 3. Bad magic with recomputed checksum.
    let mut bad_magic = valid_bytes.clone();
    bad_magic[0..4].copy_from_slice(b"NOPE");
    resign_state_checksum(&mut bad_magic);
    fs::write(&file_path, &bad_magic).unwrap();
    assert!(matches!(
        FamilyRegistry::open_or_create(&state_dir, clock.clone()),
        Err(RegistryError::StateFormat(_))
    ));

    // 4. Unsupported version with recomputed checksum.
    let mut bad_ver = valid_bytes.clone();
    bad_ver[4..6].copy_from_slice(&99u16.to_le_bytes());
    resign_state_checksum(&mut bad_ver);
    fs::write(&file_path, &bad_ver).unwrap();
    assert!(matches!(
        FamilyRegistry::open_or_create(&state_dir, clock.clone()),
        Err(RegistryError::StateFormat(_))
    ));

    // 5. Non-zero reserved flags with recomputed checksum.
    let mut bad_flags = valid_bytes.clone();
    bad_flags[6..8].copy_from_slice(&1u16.to_le_bytes());
    resign_state_checksum(&mut bad_flags);
    fs::write(&file_path, &bad_flags).unwrap();
    assert!(matches!(
        FamilyRegistry::open_or_create(&state_dir, clock.clone()),
        Err(RegistryError::StateFormat(_))
    ));

    // 6. Trailing garbage bytes before checksum with recomputed checksum.
    let mut trailing = Vec::with_capacity(valid_bytes.len() + 4);
    trailing.extend_from_slice(&valid_bytes[..valid_bytes.len() - 32]);
    trailing.extend_from_slice(&[0xDE, 0xAD, 0xBE, 0xEF]);
    trailing.extend_from_slice(&[0u8; 32]);
    resign_state_checksum(&mut trailing);
    fs::write(&file_path, &trailing).unwrap();
    assert!(matches!(
        FamilyRegistry::open_or_create(&state_dir, clock),
        Err(RegistryError::StateFormat(_))
    ));
}

#[test]
fn composite_live_root_source_merges_dedupes_and_fails_closed() {
    let tmp = TempDir::new("composite");
    let store = Arc::new(LocalDirStore::open(tmp.path().join("blobs")).unwrap());
    let reg_dir = tmp.path().join("registry");

    let (data_job, _) = store.put_data(b"job-rootfs-bytes").unwrap();
    let spec = ColdBootSpec {
        image: data_job,
        argv: vec!["/bin/fn".into()],
        env: vec![],
        tty: false,
        options: Default::default(),
    };
    let (spec_id, _) = store.put_cold_boot_spec(&spec).unwrap();
    let (data_spilled, _) = store.put_data(b"data-service-spilled-blob").unwrap();
    let (orphan_1, _) = store.put_data(b"orphan-1").unwrap();

    // Source 1: real SharedShardLog holding a live job referencing `spec_id`.
    let term = LeaderTerm(1);
    let shared_log = SharedShardLog::new(ShardLog::in_memory(0, term));
    shared_log
        .append_create(
            Some(term),
            job_create_req(None, Some(spec_id), 1, 1_000),
            1_000,
        )
        .expect("append_create");
    let log_src = Arc::new(ShardLogLiveRootSource::single(shared_log));

    // Source 2: extra root provider holding `data_spilled` AND a duplicate of `spec_id`.
    let extra_src = Arc::new(InMemoryLiveRootSource::new());
    extra_src.set_job_roots(JobId::new(9, 1), vec![spec_id, data_spilled]);

    let composite = Arc::new(
        CompositeLiveRootSource::new(vec![log_src])
            .with_source(Arc::clone(&extra_src) as Arc<dyn LiveRootSource>),
    );
    assert_eq!(composite.len(), 2);
    assert!(!composite.is_empty());

    // Direct query deduplicates overlapping roots across both sources.
    let merged = composite.live_job_roots().unwrap();
    assert_eq!(merged, vec![spec_id, data_spilled]);

    // Global GC preserves roots from BOTH providers and deletes orphan_1.
    let future_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64
        + 10_000_000;
    let clock = Arc::new(ManualClock::new(future_ms));
    let registry = Arc::new(ManifestRegistry::open_with_clock(&reg_dir, clock.clone()).unwrap());
    let vol_roots = Arc::new(InMemoryVolumeRootSource::new());
    let gc = GarbageCollector::new(
        GcConfig::new(100, 100, 100, 1_000).unwrap(),
        registry,
        store.clone(),
        composite,
        vol_roots,
        clock,
    )
    .unwrap();

    let report = gc.run_cycle().unwrap();
    assert_eq!(report.root_count, 2);
    assert_eq!(report.deleted_count, 1);
    assert!(store.head(&orphan_1).unwrap().is_none());
    assert!(store.head(&spec_id).unwrap().is_some());
    assert!(store.head(&data_job).unwrap().is_some());
    assert!(store.head(&data_spilled).unwrap().is_some());

    // Fail-closed: if ANY underlying source returns an error, composite fails closed and GC
    // deletes zero blobs!
    let (orphan_2, _) = store.put_data(b"must-survive-outage").unwrap();
    extra_src.set_error(Some("spilled-root provider unreachable".into()));
    let err = gc.run_cycle().unwrap_err();
    assert!(
        matches!(err, RegistryError::RootSource { .. }),
        "expected fail-closed RootSource error, got {err:?}"
    );
    assert!(store.head(&orphan_2).unwrap().is_some());

    // Once the outage clears, orphan_2 is collected cleanly.
    extra_src.set_error(None);
    let report2 = gc.run_cycle().unwrap();
    assert_eq!(report2.deleted_count, 1);
    assert!(store.head(&orphan_2).unwrap().is_none());
}

#[test]
fn http_server_family_profile_global_gc_and_shard_log_lifecycle() {
    let tmp = TempDir::new("e2e-http");
    let arena = Arc::new(FamilyArenaStore::open(tmp.path().join("arena")).unwrap());
    let shared = arena.shared_store();
    let state_dir = tmp.path().join("state");

    // Populate base image + profile + hot-set hint + orphan in the global shared store.
    let (base_data, _) = shared.put_data(b"python-runtime-base-image-bytes").unwrap();
    let base_mem = fill_bytes(7, 64 * 1024);
    let (base_tree, _) =
        ExtentTree::write_full(shared.as_ref(), &base_mem, DEFAULT_BLOB_CAP, &[]).unwrap();
    let (base_image, _) = shared
        .put_index(&IndexEnvelope::new(
            IndexKind::ImageIndex,
            vec![base_data, base_tree.root_blob()],
            b"RVIM-base".to_vec(),
        ))
        .unwrap();
    let (profile_blob, _) = shared
        .put_index(&IndexEnvelope::new(
            IndexKind::WorkingSetList,
            vec![],
            b"RVBP-payload".to_vec(),
        ))
        .unwrap();
    let (hot_data, _) = shared.put_data(b"contiguous-hot-working-set").unwrap();
    let (hot_hint_blob, _) = shared
        .put_index(&IndexEnvelope::new(
            IndexKind::WorkingSetList,
            vec![hot_data],
            b"RVHS-payload".to_vec(),
        ))
        .unwrap();
    let (shared_orphan, _) = shared.put_data(b"unreferenced-shared-orphan").unwrap();

    // Place clock strictly past filesystem mtimes + GC grace.
    let start_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64
        + 10_000_000;
    let clock = Arc::new(ManualClock::new(start_ms));

    let manifest_reg =
        Arc::new(ManifestRegistry::open_with_clock(&state_dir, clock.clone()).unwrap());
    let family_reg = Arc::new(FamilyRegistry::open_or_create(&state_dir, clock.clone()).unwrap());

    let term = LeaderTerm(1);
    let shared_log = SharedShardLog::new(ShardLog::in_memory(0, term));
    let live_roots: Arc<dyn LiveRootSource> =
        Arc::new(ShardLogLiveRootSource::single(shared_log.clone()));
    let vol_roots = Arc::new(InMemoryVolumeRootSource::new());

    let gc = Arc::new(
        GarbageCollector::new(
            GcConfig::new(100, 100, 100, 1_000).unwrap(),
            Arc::clone(&manifest_reg),
            shared.clone(),
            Arc::clone(&live_roots),
            vol_roots,
            clock.clone(),
        )
        .unwrap()
        .with_family_registry(Arc::clone(&family_reg), Arc::clone(&arena)),
    );

    let family_collector = Arc::new(
        FamilyCollector::new(
            Arc::clone(&family_reg),
            Arc::clone(&arena),
            clock.clone(),
            500,
            0.20,
        )
        .unwrap()
        .with_live_roots(Arc::clone(&live_roots)),
    );

    let server = RegistryHttpServer::bind("127.0.0.1:0", manifest_reg, gc)
        .unwrap()
        .with_families(Arc::clone(&family_reg), family_collector);
    let addr = server.local_addr().unwrap();
    thread::spawn(move || {
        let _ = server.serve_forever();
    });

    // 1. POST /v1/families with base_image -> returns family_id: 1.
    let base_key = format_key(&base_image).unwrap();
    let (code, body) = http_request(
        addr,
        "POST",
        "/v1/families",
        &format!("{{\"base_image\":\"{base_key}\"}}"),
    );
    assert_eq!(code, 200, "POST /v1/families body: {body}");
    assert!(body.contains("\"family_id\":1"), "body: {body}");

    let (code, body) = http_request(addr, "GET", "/v1/families", "");
    assert_eq!(code, 200, "GET /v1/families body: {body}");
    assert!(
        body.contains("\"count\":1") && body.contains(&base_key),
        "body: {body}"
    );

    // 2. Write pinned template snapshot & leased invocation delta snapshot into Family 1's arena.
    let fam_id = FamilyId(1);
    let overlay = arena.overlay_store(fam_id).unwrap();
    let (tpl_tree, tpl_stats) = base_tree
        .write_delta(
            overlay.as_ref(),
            &[(0, &fill_bytes(11, 4096))],
            None,
            DEFAULT_BLOB_CAP,
        )
        .unwrap();
    let tpl_manifest = SnapshotManifest {
        parts: SnapshotParts::FILESYSTEM.union(SnapshotParts::MEMORY),
        mode: SnapshotMode::Delta,
        kind: SnapshotKind::Durable,
        family_id: Some(fam_id),
        parent_snapshot: None,
        base_image: Some(base_image),
        fs_root: base_image,
        memory_tree_root: Some(tpl_tree.root_blob()),
        memory_size: base_mem.len() as u64,
        gpu_tree_root: None,
        gpu_size: 0,
        schema_epoch: 1,
        arch: 1,
        created_unix_ms: start_ms,
    };
    let (tpl_snap_id, _) = tpl_manifest.store_to(overlay.as_ref()).unwrap();

    let (inv_tree, inv_stats) = tpl_tree
        .write_delta(
            overlay.as_ref(),
            &[(4096, &fill_bytes(22, 4096))],
            None,
            DEFAULT_BLOB_CAP,
        )
        .unwrap();
    let inv_manifest = SnapshotManifest {
        parts: SnapshotParts::FILESYSTEM.union(SnapshotParts::MEMORY),
        mode: SnapshotMode::Delta,
        kind: SnapshotKind::Durable,
        family_id: Some(fam_id),
        parent_snapshot: Some(tpl_snap_id),
        base_image: Some(base_image),
        fs_root: base_image,
        memory_tree_root: Some(inv_tree.root_blob()),
        memory_size: base_mem.len() as u64,
        gpu_tree_root: None,
        gpu_size: 0,
        schema_epoch: 1,
        arch: 1,
        created_unix_ms: start_ms,
    };
    let (inv_snap_id, _) = inv_manifest.store_to(overlay.as_ref()).unwrap();

    // Register pinned template snapshot via POST /v1/families/1/snapshots.
    let tpl_key = format_key(&tpl_snap_id).unwrap();
    let (code, body) = http_request(
        addr,
        "POST",
        "/v1/families/1/snapshots",
        &format!(
            "{{\"snapshot_id\":\"{tpl_key}\",\"pinned\":true,\"added_delta_bytes\":{}}}",
            tpl_stats.total_bytes_written()
        ),
    );
    assert_eq!(code, 200, "pin template body: {body}");
    assert!(
        body.contains("\"pinned\":true") && body.contains("\"pin_count\":1"),
        "body: {body}"
    );

    // Register leased invocation snapshot via POST /v1/families/1/snapshots.
    let inv_key = format_key(&inv_snap_id).unwrap();
    let (code, body) = http_request(
        addr,
        "POST",
        "/v1/families/1/snapshots",
        &format!(
            "{{\"snapshot_id\":\"{inv_key}\",\"pinned\":false,\"ttl_ms\":500,\"added_delta_bytes\":{}}}",
            inv_stats.total_bytes_written()
        ),
    );
    assert_eq!(code, 200, "lease invocation body: {body}");
    assert!(body.contains("\"pinned\":false"), "body: {body}");

    // 3. Attach tenant-isolated BlobProfile via PUT /v1/profiles.
    let prof_key = format_key(&profile_blob).unwrap();
    let hot_key = format_key(&hot_hint_blob).unwrap();
    let (code, body) = http_request(
        addr,
        "PUT",
        "/v1/profiles",
        &format!(
            "{{\"target_blob\":\"{base_key}\",\"workload_key\":\"fn:predict\",\"tenant_id\":42,\"profile_blob_id\":\"{prof_key}\",\"hot_set_hint_blob_id\":\"{hot_key}\",\"generation\":2,\"ttl_ms\":5000}}"
        ),
    );
    assert_eq!(code, 200, "PUT /v1/profiles body: {body}");
    assert!(
        body.contains(&prof_key) && body.contains(&hot_key) && body.contains("\"generation\":2"),
        "body: {body}"
    );

    // GET /v1/profiles returns the profile for owning tenant 42 (works with BOTH percent-encoded
    // key format and 66-char lowercase wire hex!).
    let base_hex66 = hex_encode(&base_image.to_bytes());
    let (code, body) = http_request(
        addr,
        "GET",
        &format!("/v1/profiles?target_blob={base_hex66}&workload_key=fn%3Apredict&tenant_id=42"),
        "",
    );
    assert_eq!(code, 200, "GET /v1/profiles tenant 42 body: {body}");
    assert!(
        body.contains(&prof_key) && body.contains(&hot_key),
        "body: {body}"
    );

    // Strict tenant isolation: tenant 99 MUST receive 404!
    let (code, body) = http_request(
        addr,
        "GET",
        &format!("/v1/profiles?target_blob={base_hex66}&workload_key=fn%3Apredict&tenant_id=99"),
        "",
    );
    assert_eq!(code, 404, "different tenant must get 404, got: {body}");

    // 4. Global GC (POST /v1/gc/run) MUST preserve family base_image (+ base_data) and attached
    //    BlobProfile (+ HotSetHintIndex + hot_data), while deleting shared_orphan!
    let (code, body) = http_request(addr, "POST", "/v1/gc/run", "");
    assert_eq!(code, 200, "POST /v1/gc/run body: {body}");
    assert!(
        body.contains("\"dangling_ref_count\":0"),
        "global GC must have 0 dangling refs: {body}"
    );
    assert!(
        shared.head(&shared_orphan).unwrap().is_none(),
        "unreferenced shared orphan must be deleted"
    );
    for protected in [base_image, base_data, profile_blob, hot_hint_blob, hot_data] {
        assert!(
            shared.head(&protected).unwrap().is_some(),
            "global GC must preserve {protected:?}"
        );
    }

    // 5. Drop the pinned template snapshot via DELETE /v1/families/1/snapshots/<blob_id>.
    //    First check wrong family returns 404 without dropping from family 1.
    let (code, _) = http_request(
        addr,
        "DELETE",
        &format!("/v1/families/999/snapshots/{tpl_key}"),
        "",
    );
    assert_eq!(code, 404);
    let (code, body) = http_request(
        addr,
        "DELETE",
        &format!("/v1/families/1/snapshots/{tpl_key}"),
        "",
    );
    assert_eq!(code, 200, "DELETE family snapshot body: {body}");
    assert!(body.contains("\"dropped\":true"), "body: {body}");

    // 6. Place an active running job in SharedShardLog referencing `inv_snap_id`, then advance
    //    clock well past BOTH the 500 ms snapshot TTL and 500 ms family grace!
    let create_out = shared_log
        .append_create(
            Some(term),
            job_create_req(Some(inv_snap_id), None, 7, start_ms),
            start_ms,
        )
        .expect("append_create");
    let job_id = create_out.job_id;
    let placement =
        PlacementRecord::assigned(job_id, 1, Attempt(1), PlacementEpoch(1), 1, 0, 1_000);
    shared_log
        .append_placement(term, placement)
        .expect("append_placement");

    clock.advance(20_000); // far past 500 ms TTL, 500 ms grace, and 5_000 ms profile TTL!

    // Expired profile must now return 404.
    let (code, _) = http_request(
        addr,
        "GET",
        &format!("/v1/profiles?target_blob={base_hex66}&workload_key=fn%3Apredict&tenant_id=42"),
        "",
    );
    assert_eq!(code, 404, "expired profile hint must return 404");

    // POST /v1/gc/families/run MUST NOT purge Family 1 while the job in ShardLog is live!
    let (code, body) = http_request(addr, "POST", "/v1/gc/families/run", "");
    assert_eq!(code, 200, "POST /v1/gc/families/run while job live: {body}");
    assert!(
        body.contains("\"dead_families_purged\":0"),
        "active job in ShardLog must pin family arena: {body}"
    );
    assert!(arena.family_dir(fam_id).exists());

    // 7. Job exits in SharedShardLog -> POST /v1/gc/families/run purges dead Family 1 in O(1)
    //    with 0 index blobs read!
    shared_log
        .append_exit(
            term,
            ExitRecord {
                record_version: RECORD_VERSION,
                job_id,
                reason: ExitReason::Exited,
                worker_id: 1,
                epoch: PlacementEpoch(1),
                attempt: Attempt(1),
                exit_code: 0,
                exited_at_unix_ms: start_ms + 20_000,
                cpu_usec_total: 0,
                mem_byte_ms_total: 0,
            },
        )
        .expect("append_exit");

    let (code, body) = http_request(addr, "POST", "/v1/gc/families/run", "");
    assert_eq!(code, 200, "POST /v1/gc/families/run after exit: {body}");
    assert!(
        body.contains("\"dead_families_purged\":1")
            && body.contains("\"index_blobs_read\":0")
            && body.contains("\"metadata_bytes_read\":0"),
        "dead family must be prefix-purged in O(1) with 0 index reads: {body}"
    );
    assert!(!arena.family_dir(fam_id).exists());

    let (code, body) = http_request(addr, "GET", "/v1/families", "");
    assert_eq!(code, 200);
    assert!(body.contains("\"count\":0"), "body: {body}");

    // 8. Now that Family 1 is purged and the profile expired, global GC reclaims base_image and
    //    profile blobs cleanly!
    let (code, body) = http_request(addr, "POST", "/v1/gc/run", "");
    assert_eq!(code, 200, "final global GC body: {body}");
    assert!(shared.head(&base_image).unwrap().is_none());
    assert!(shared.head(&profile_blob).unwrap().is_none());
    assert!(shared.head(&hot_hint_blob).unwrap().is_none());
}

#[test]
fn http_input_validation_and_binary_family_restart_persistence() {
    let tmp = TempDir::new("val-bin");
    let arena = Arc::new(FamilyArenaStore::open(tmp.path().join("arena")).unwrap());
    let state_dir = tmp.path().join("state");
    let clock = Arc::new(ManualClock::new(100_000));

    let manifest_reg =
        Arc::new(ManifestRegistry::open_with_clock(&state_dir, clock.clone()).unwrap());
    let family_reg = Arc::new(FamilyRegistry::open_or_create(&state_dir, clock.clone()).unwrap());
    let gc = Arc::new(
        GarbageCollector::new(
            GcConfig::new(100, 100, 100, 1_000).unwrap(),
            Arc::clone(&manifest_reg),
            arena.shared_store(),
            Arc::new(InMemoryLiveRootSource::new()),
            Arc::new(InMemoryVolumeRootSource::new()),
            clock.clone(),
        )
        .unwrap(),
    );
    let collector =
        Arc::new(FamilyCollector::new(Arc::clone(&family_reg), arena, clock, 500, 0.20).unwrap());

    // Handler WITHOUT with_families returns 503 cleanly.
    let no_fam_handler = RegistryHttpHandler::new(Arc::clone(&manifest_reg), Arc::clone(&gc));
    let resp = no_fam_handler.handle(&HttpRequest {
        method: "GET".into(),
        path: "/v1/families".into(),
        query: None,
        body: vec![],
        peer_role: None,
    });
    assert_eq!(resp.status, 503);

    // Handler WITH families strictly rejects all malformed inputs with 400/405 and never panics.
    let handler = RegistryHttpHandler::new(manifest_reg, gc).with_families(family_reg, collector);
    let valid_blob = format_key(&hash_index(b"valid")).unwrap();
    struct BadRequestCase<'a> {
        method: &'a str,
        path: &'a str,
        query: Option<&'a str>,
        body: &'a [u8],
        expected_status: u16,
    }
    let bad_requests = [
        BadRequestCase {
            method: "POST",
            path: "/v1/families",
            query: None,
            body: b"not-json",
            expected_status: 400,
        },
        BadRequestCase {
            method: "POST",
            path: "/v1/families",
            query: None,
            body: b"{\"base_image\":\"not-a-blob\"}",
            expected_status: 400,
        },
        BadRequestCase {
            method: "POST",
            path: "/v1/families",
            query: None,
            body: b"{\"base_image\":\"i/0000000000000000000000000000000000000000000000000000000000000000\"}",
            expected_status: 400,
        },
        BadRequestCase {
            method: "DELETE",
            path: "/v1/families",
            query: None,
            body: b"",
            expected_status: 405,
        },
        BadRequestCase {
            method: "POST",
            path: "/v1/families/0/snapshots",
            query: None,
            body: b"{}",
            expected_status: 400,
        },
        BadRequestCase {
            method: "POST",
            path: "/v1/families/abc/snapshots",
            query: None,
            body: b"{}",
            expected_status: 400,
        },
        BadRequestCase {
            method: "POST",
            path: "/v1/families/1/snapshots",
            query: None,
            body: b"{\"snapshot_id\":\"bad\"}",
            expected_status: 400,
        },
        BadRequestCase {
            method: "DELETE",
            path: "/v1/families/1/snapshots/../../etc/passwd",
            query: None,
            body: b"",
            expected_status: 400,
        },
        BadRequestCase {
            method: "DELETE",
            path: "/v1/families/1/snapshots/i%2",
            query: None,
            body: b"",
            expected_status: 400,
        },
        BadRequestCase {
            method: "PUT",
            path: "/v1/profiles",
            query: None,
            body: b"{}",
            expected_status: 400,
        },
        BadRequestCase {
            method: "PUT",
            path: "/v1/profiles",
            query: None,
            body: b"{\"target_blob\":\"i/ZZZZ\",\"workload_key\":\"x\",\"tenant_id\":1,\"profile_blob_id\":\"i/ZZZZ\",\"ttl_ms\":10}",
            expected_status: 400,
        },
        BadRequestCase {
            method: "GET",
            path: "/v1/profiles",
            query: None,
            body: b"",
            expected_status: 400,
        },
        BadRequestCase {
            method: "GET",
            path: "/v1/profiles",
            query: Some("target_blob=bad&workload_key=fn&tenant_id=1"),
            body: b"",
            expected_status: 400,
        },
        BadRequestCase {
            method: "GET",
            path: "/v1/profiles",
            query: Some("target_blob=i%2F00&workload_key=&tenant_id=1"),
            body: b"",
            expected_status: 400,
        },
        BadRequestCase {
            method: "GET",
            path: "/v1/profiles",
            query: Some("target_blob=bad&workload_key=fn&tenant_id=not-u64"),
            body: b"",
            expected_status: 400,
        },
        BadRequestCase {
            method: "GET",
            path: "/v1/gc/families/run",
            query: None,
            body: b"",
            expected_status: 405,
        },
        BadRequestCase {
            method: "POST",
            path: "/v1/families/1/snapshots",
            query: None,
            body: &[0xFF, 0xFE],
            expected_status: 400,
        },
    ];
    for case in &bad_requests {
        let resp = handler.handle(&HttpRequest {
            method: case.method.into(),
            path: case.path.into(),
            query: case.query.map(str::to_owned),
            body: case.body.to_vec(),
            peer_role: None,
        });
        assert_eq!(
            resp.status,
            case.expected_status,
            "request {} {} query={:?} expected {}, got {} ({})",
            case.method,
            case.path,
            case.query,
            case.expected_status,
            resp.status,
            String::from_utf8_lossy(&resp.body)
        );
    }

    // Missing ttl_ms for unpinned snapshot -> 400.
    let resp = handler.handle(&HttpRequest {
        method: "POST".into(),
        path: "/v1/families/1/snapshots".into(),
        query: None,
        body: format!("{{\"snapshot_id\":\"{valid_blob}\",\"pinned\":false}}").into_bytes(),
        peer_role: None,
    });
    assert_eq!(resp.status, 400);

    // Duplicate tenant_id query param -> 400 (parameter pollution rejected).
    let resp = handler.handle(&HttpRequest {
        method: "GET".into(),
        path: "/v1/profiles".into(),
        query: Some(format!(
            "target_blob={valid_blob}&workload_key=fn&tenant_id=1&tenant_id=2"
        )),
        body: vec![],
        peer_role: None,
    });
    assert_eq!(resp.status, 400);

    // Spawn the REAL `rvisor-infra-registry` binary, create family + profile, restart it, and
    // verify durable reload via `families.bin`!
    let bin = env!("CARGO_BIN_EXE_rvisor-infra-registry");
    let bin_blob_dir = tmp.path().join("bin-blobs");
    let bin_state_dir = tmp.path().join("bin-state");
    let bin_store = LocalDirStore::open(&bin_blob_dir).unwrap();
    let (img_id, _) = bin_store
        .put_index(&IndexEnvelope::new(
            IndexKind::ImageIndex,
            vec![],
            b"bin-base".to_vec(),
        ))
        .unwrap();
    let (prof_id, _) = bin_store
        .put_index(&IndexEnvelope::new(
            IndexKind::WorkingSetList,
            vec![],
            b"bin-prof".to_vec(),
        ))
        .unwrap();
    let img_key = format_key(&img_id).unwrap();
    let prof_key = format_key(&prof_id).unwrap();
    let img_hex66 = hex_encode(&img_id.to_bytes());

    let spawn_registry = |addr_file: &Path| -> (ChildGuard, SocketAddr) {
        let mut child = Command::new(bin)
            .args([
                "--listen",
                "127.0.0.1:0",
                "--blob-dir",
                bin_blob_dir.to_str().unwrap(),
                "--state-dir",
                bin_state_dir.to_str().unwrap(),
                "--addr-file",
                addr_file.to_str().unwrap(),
                "--freshness-ms",
                "10",
                "--max-commit-ms",
                "10",
                "--clock-slack-ms",
                "10",
                "--grace-ms",
                "50",
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .expect("spawn rvisor-infra-registry");
        let stdout = child.stdout.take().expect("piped stdout");
        let guard = ChildGuard(child);
        let mut reader = BufReader::new(stdout);
        let mut line = String::new();
        reader.read_line(&mut line).expect("read listening");
        let bound: SocketAddr = line
            .trim()
            .strip_prefix("listening=")
            .expect("listening prefix")
            .parse()
            .expect("parse SocketAddr");
        let deadline = Instant::now() + Duration::from_secs(5);
        while !addr_file.exists() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(10));
        }
        (guard, bound)
    };

    // Run 1: create family and attach profile.
    {
        let (_guard, bound) = spawn_registry(&tmp.path().join("reg1.addr"));
        let (code, body) = http_request(
            bound,
            "POST",
            "/v1/families",
            &format!("{{\"base_image\":\"{img_key}\"}}"),
        );
        assert_eq!(code, 200, "run1 POST /v1/families: {body}");
        assert!(body.contains("\"family_id\":1"));

        let (code, body) = http_request(
            bound,
            "PUT",
            "/v1/profiles",
            &format!(
                "{{\"target_blob\":\"{img_key}\",\"workload_key\":\"fn:boot\",\"tenant_id\":7,\"profile_blob_id\":\"{prof_key}\",\"generation\":1,\"ttl_ms\":60000}}"
            ),
        );
        assert_eq!(code, 200, "run1 PUT /v1/profiles: {body}");
        assert!(bin_state_dir.join(STATE_FILE_NAME).exists());
        assert!(!bin_state_dir.join(FAMILY_STATE_FILE_NAME).exists());
    }

    // Run 2: restart against same --state-dir -> family & profile survive and next family_id == 2!
    {
        let (_guard, bound) = spawn_registry(&tmp.path().join("reg2.addr"));
        let (code, body) = http_request(bound, "GET", "/v1/families", "");
        assert_eq!(code, 200, "run2 GET /v1/families: {body}");
        assert!(
            body.contains("\"count\":1") && body.contains(&img_key),
            "reloaded families: {body}"
        );

        let (code, body) = http_request(
            bound,
            "GET",
            &format!("/v1/profiles?target_blob={img_hex66}&workload_key=fn%3Aboot&tenant_id=7"),
            "",
        );
        assert_eq!(code, 200, "run2 GET /v1/profiles: {body}");
        assert!(body.contains(&prof_key), "reloaded profile: {body}");

        let (code, body) = http_request(bound, "POST", "/v1/families", "{}");
        assert_eq!(code, 200);
        assert!(
            body.contains("\"family_id\":2"),
            "next_family_id must remain monotonic across restart: {body}"
        );
    }
}

fn put_profile_body(target: &str, workload_key: &str, profile: &str, ttl_ms: u64) -> String {
    format!(
        "{{\"target_blob\":\"{target}\",\"workload_key\":\"{workload_key}\",\"tenant_id\":7,\"profile_blob_id\":\"{profile}\",\"ttl_ms\":{ttl_ms}}}"
    )
}

fn call(
    handler: &RegistryHttpHandler,
    method: &str,
    path: &str,
    query: Option<&str>,
    body: &str,
) -> u16 {
    handler
        .handle(&HttpRequest {
            method: method.into(),
            path: path.into(),
            query: query.map(str::to_owned),
            body: body.as_bytes().to_vec(),
            peer_role: None,
        })
        .status
}

/// Review finding (critical): global mark must trace a live job's family-scoped snapshot (and a
/// profile hint stored in a family arena) through the arena instead of aborting with 409.
#[test]
fn global_gc_with_live_job_on_family_snapshot_succeeds_and_keeps_reachable_blobs() {
    let tmp = TempDir::new("gc-live-family");
    let arena = Arc::new(FamilyArenaStore::open(tmp.path().join("arena")).unwrap());
    let shared = arena.shared_store();
    let state_dir = tmp.path().join("state");

    let base_mem = fill_bytes(3, 64 * 1024);
    let (base_tree, _) =
        ExtentTree::write_full(shared.as_ref(), &base_mem, DEFAULT_BLOB_CAP, &[]).unwrap();
    let (base_image, _) = shared
        .put_index(&IndexEnvelope::new(
            IndexKind::ImageIndex,
            vec![base_tree.root_blob()],
            b"RVIM-base".to_vec(),
        ))
        .unwrap();
    let (prof_data, _) = shared.put_data(b"profile-referenced-shared-data").unwrap();
    let (orphan, _) = shared.put_data(b"shared-orphan").unwrap();

    let start_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64
        + 10_000_000;
    let clock = Arc::new(ManualClock::new(start_ms));
    let manifest_reg =
        Arc::new(ManifestRegistry::open_with_clock(&state_dir, clock.clone()).unwrap());
    let family_reg = Arc::new(FamilyRegistry::open_or_create(&state_dir, clock.clone()).unwrap());
    let fam_id = family_reg.try_create_family(Some(base_image)).unwrap();

    // Family-scoped delta snapshot: its tree nodes live in the family arena and reach the
    // shared base tree's blobs.
    let overlay = arena.overlay_store(fam_id).unwrap();
    let (delta_tree, _) = base_tree
        .write_delta(
            overlay.as_ref(),
            &[(4096, &fill_bytes(5, 4096))],
            None,
            DEFAULT_BLOB_CAP,
        )
        .unwrap();
    let manifest = SnapshotManifest {
        parts: SnapshotParts::FILESYSTEM.union(SnapshotParts::MEMORY),
        mode: SnapshotMode::Delta,
        kind: SnapshotKind::Durable,
        family_id: Some(fam_id),
        parent_snapshot: None,
        base_image: Some(base_image),
        fs_root: base_image,
        memory_tree_root: Some(delta_tree.root_blob()),
        memory_size: base_mem.len() as u64,
        gpu_tree_root: None,
        gpu_size: 0,
        schema_epoch: 1,
        arch: 1,
        created_unix_ms: start_ms,
    };
    let (snap_id, _) = manifest.store_to(overlay.as_ref()).unwrap();
    family_reg
        .register_leased_snapshot(snap_id, Some(fam_id), 500, 4096)
        .unwrap();

    // Profile hint stored in the family arena, referencing a shared data blob.
    let fam_store = arena.family_store(fam_id).unwrap();
    let (profile_blob, _) = fam_store
        .put_index(&IndexEnvelope::new(
            IndexKind::WorkingSetList,
            vec![prof_data],
            b"RVBP-family".to_vec(),
        ))
        .unwrap();
    family_reg
        .try_put_profile_hint(
            ProfileHintKey {
                target_blob: snap_id,
                workload_key: "fn:family".into(),
                tenant_id: 42,
            },
            profile_blob,
            None,
            1,
            60_000,
        )
        .unwrap();

    // Live job running from the family snapshot; its lease then expires.
    let term = LeaderTerm(1);
    let shared_log = SharedShardLog::new(ShardLog::in_memory(0, term));
    let job_id = shared_log
        .append_create(
            Some(term),
            job_create_req(Some(snap_id), None, 3, start_ms),
            start_ms,
        )
        .unwrap()
        .job_id;
    shared_log
        .append_placement(
            term,
            PlacementRecord::assigned(job_id, 1, Attempt(1), PlacementEpoch(1), 1, 0, 1_000),
        )
        .unwrap();
    clock.advance(5_000);
    let live_roots: Arc<dyn LiveRootSource> = Arc::new(ShardLogLiveRootSource::single(shared_log));

    let gc = Arc::new(
        GarbageCollector::new(
            GcConfig::new(100, 100, 100, 1_000).unwrap(),
            Arc::clone(&manifest_reg),
            shared.clone(),
            Arc::clone(&live_roots),
            Arc::new(InMemoryVolumeRootSource::new()),
            clock.clone(),
        )
        .unwrap()
        .with_family_registry(Arc::clone(&family_reg), Arc::clone(&arena)),
    );
    let collector = Arc::new(
        FamilyCollector::new(
            Arc::clone(&family_reg),
            Arc::clone(&arena),
            clock.clone(),
            500,
            0.20,
        )
        .unwrap()
        .with_live_roots(Arc::clone(&live_roots)),
    );
    let server = RegistryHttpServer::bind("127.0.0.1:0", Arc::clone(&manifest_reg), gc)
        .unwrap()
        .with_families(Arc::clone(&family_reg), collector);
    let addr = server.local_addr().unwrap();
    thread::spawn(move || {
        let _ = server.serve_forever();
    });

    let (code, body) = http_request(addr, "POST", "/v1/gc/run", "");
    assert_eq!(code, 200, "POST /v1/gc/run with a live family job: {body}");
    assert!(body.contains("\"dangling_ref_count\":0"), "body: {body}");
    assert!(
        shared.head(&orphan).unwrap().is_none(),
        "orphan must be swept"
    );
    let dangling = verify_reachable_closure(overlay.as_ref(), &[snap_id, profile_blob]).unwrap();
    assert!(dangling.is_empty(), "reachable blobs deleted: {dangling:?}");

    // The staging collector shares the same mark and must also resolve the family arena.
    let tier = Arc::new(LocalStagingTier::new(
        shared.clone(),
        Arc::new(LocalDirStore::open(tmp.path().join("staging")).unwrap()),
    ));
    let staging_gc = StagingGarbageCollector::new(
        StagingGcConfig::default(),
        manifest_reg,
        tier,
        live_roots,
        Arc::new(InMemoryVolumeRootSource::new()),
        clock,
    )
    .unwrap()
    .with_family_registry(family_reg, Arc::clone(&arena));
    let mark = staging_gc
        .mark()
        .expect("staging mark with a live family job");
    for run in base_tree.all_runs() {
        if let rvisor_blob::ExtentSource::Blob { blob_id, .. } = run.source {
            assert!(mark.marked.contains(&blob_id), "base tree blob unmarked");
        }
    }
    assert!(mark.marked.contains(&prof_data));
}

/// Review finding (high): Phase A must fail closed when a family arena `head` errors instead of
/// treating the error as "not pinned" and purging the family.
#[test]
fn family_gc_phase_a_propagates_arena_head_errors() {
    let tmp = TempDir::new("phase-a-head-err");
    let arena = Arc::new(FamilyArenaStore::open(tmp.path().join("arena")).unwrap());
    let clock = Arc::new(ManualClock::new(1_000_000));
    let family_reg = Arc::new(FamilyRegistry::new(clock.clone()));
    let fid = family_reg.try_create_family(None).unwrap();
    let fam_store = arena.family_store(fid).unwrap();
    let (job_blob, _) = fam_store.put_data(b"job-pinned-family-blob").unwrap();
    family_reg
        .register_leased_snapshot(hash_index(b"short-lived"), Some(fid), 100, 0)
        .unwrap();
    clock.advance(10_000);

    let live = Arc::new(InMemoryLiveRootSource::new());
    live.set_job_roots(JobId::new(1, 1), vec![job_blob]);
    let collector = FamilyCollector::new(
        Arc::clone(&family_reg),
        Arc::clone(&arena),
        clock,
        500,
        0.20,
    )
    .unwrap()
    .with_live_roots(live);

    // Make `head` on the family's data directory fail with ENOTDIR.
    let data_dir = arena.family_dir(fid).join("d");
    fs::remove_dir_all(&data_dir).unwrap();
    fs::write(&data_dir, b"not a directory").unwrap();

    let res = collector.collect_direct();
    assert!(res.is_err(), "head I/O error must abort, got {res:?}");
    assert!(family_reg.get_family(fid).is_some(), "family must survive");
    assert!(arena.family_dir(fid).exists(), "family arena must survive");
}

/// Review finding (high): with `--family-arena-dir` separate from `--blob-dir`, the family
/// collector must still find base images in `--blob-dir`.
#[test]
fn daemon_split_family_arena_dir_family_gc_resolves_blob_dir_base() {
    let tmp = TempDir::new("split-arena");
    let blob_dir = tmp.path().join("blobs");
    let arena_dir = tmp.path().join("arena");
    let state_dir = tmp.path().join("state");
    let store = LocalDirStore::open(&blob_dir).unwrap();
    let (base_data, _) = store.put_data(b"split-base-bytes").unwrap();
    let (base_image, _) = store
        .put_index(&IndexEnvelope::new(
            IndexKind::ImageIndex,
            vec![base_data],
            b"split-base".to_vec(),
        ))
        .unwrap();
    let arena = FamilyArenaStore::open(&arena_dir).unwrap();
    let fam_store = arena.family_store(FamilyId(1)).unwrap();
    let (live_snap, _) = fam_store
        .put_index(&IndexEnvelope::new(
            IndexKind::ImageIndex,
            vec![base_image],
            b"live-snap".to_vec(),
        ))
        .unwrap();
    let (dead_snap, _) = fam_store
        .put_index(&IndexEnvelope::new(
            IndexKind::ImageIndex,
            vec![],
            b"dead-snap".to_vec(),
        ))
        .unwrap();

    let addr_file = tmp.path().join("reg.addr");
    let mut child = Command::new(env!("CARGO_BIN_EXE_rvisor-infra-registry"))
        .args([
            "--listen",
            "127.0.0.1:0",
            "--blob-dir",
            blob_dir.to_str().unwrap(),
            "--family-arena-dir",
            arena_dir.to_str().unwrap(),
            "--state-dir",
            state_dir.to_str().unwrap(),
            "--addr-file",
            addr_file.to_str().unwrap(),
            "--freshness-ms",
            "10",
            "--max-commit-ms",
            "10",
            "--clock-slack-ms",
            "10",
            "--grace-ms",
            "50",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .expect("spawn rvisor-infra-registry");
    let stdout = child.stdout.take().unwrap();
    let _guard = ChildGuard(child);
    let mut line = String::new();
    BufReader::new(stdout).read_line(&mut line).unwrap();
    let addr: SocketAddr = line
        .trim()
        .strip_prefix("listening=")
        .unwrap()
        .parse()
        .unwrap();

    let base_key = format_key(&base_image).unwrap();
    let (code, body) = http_request(
        addr,
        "POST",
        "/v1/families",
        &format!("{{\"base_image\":\"{base_key}\"}}"),
    );
    assert_eq!(code, 200, "{body}");
    for snap in [live_snap, dead_snap] {
        let key = format_key(&snap).unwrap();
        let (code, body) = http_request(
            addr,
            "POST",
            "/v1/families/1/snapshots",
            &format!("{{\"snapshot_id\":\"{key}\",\"pinned\":true,\"added_delta_bytes\":100}}"),
        );
        assert_eq!(code, 200, "{body}");
    }
    let dead_key = format_key(&dead_snap).unwrap();
    let (code, body) = http_request(
        addr,
        "DELETE",
        &format!("/v1/families/1/snapshots/{dead_key}"),
        "",
    );
    assert_eq!(code, 200, "{body}");

    let (code, body) = http_request(addr, "POST", "/v1/gc/families/run", "");
    assert_eq!(code, 200, "family GC with split arena dir: {body}");
    assert!(body.contains("\"live_families_swept\":1"), "body: {body}");
    assert!(fam_store.head(&live_snap).unwrap().is_some());
    assert!(store.head(&base_image).unwrap().is_some());
}

/// Review finding (high): JSON string parsing must be linear in the body size and
/// `workload_key` must be capped.
#[test]
fn put_profile_large_workload_key_parses_linearly_and_is_capped() {
    let r = rig("wk-cap");
    let handler = r.handler;
    let target = format_key(&hash_index(b"target")).unwrap();
    let profile = format_key(&put_index_blob(&r.shared, vec![], b"profile")).unwrap();

    let at_cap = "k".repeat(4096);
    assert_eq!(
        call(
            &handler,
            "PUT",
            "/v1/profiles",
            None,
            &put_profile_body(&target, &at_cap, &profile, 1_000)
        ),
        200
    );
    let over_cap = "k".repeat(4097);
    assert_eq!(
        call(
            &handler,
            "PUT",
            "/v1/profiles",
            None,
            &put_profile_body(&target, &over_cap, &profile, 1_000)
        ),
        400
    );

    let huge = put_profile_body(&target, &"é".repeat(1024 * 1024), &profile, 1_000);
    let handler = Arc::new(handler);
    let (tx, rx) = std::sync::mpsc::channel();
    let h = Arc::clone(&handler);
    thread::spawn(move || {
        let _ = tx.send(call(&h, "PUT", "/v1/profiles", None, &huge));
    });
    let status = rx
        .recv_timeout(Duration::from_secs(30))
        .expect("2 MiB JSON body must parse in linear time");
    assert_eq!(status, 400);
}

/// Review finding (medium): `/v1/profiles` query and JSON bodies are parsed strictly.
#[test]
fn profile_query_and_json_parsing_is_strict() {
    let r = rig("strict-parse");
    let handler = &r.handler;
    let target = format_key(&hash_index(b"target")).unwrap();
    let target_q = target.replace('/', "%2F");
    let profile = format_key(&put_index_blob(&r.shared, vec![], b"profile")).unwrap();
    assert_eq!(
        call(
            handler,
            "PUT",
            "/v1/profiles",
            None,
            &put_profile_body(&target, "fn", &profile, 60_000)
        ),
        200
    );

    let ok = format!("target_blob={target_q}&workload_key=fn&tenant_id=7");
    assert_eq!(call(handler, "GET", "/v1/profiles", Some(&ok), ""), 200);
    for bad in [
        format!("{ok}&flag"),
        format!("{ok}&bogus=1"),
        format!("{ok}&tenant%5Fid=7"),
        format!("{ok}&tenant_id=7"),
        format!("target_blob={target_q}&workload_key=fn&tenant_id=+7"),
        format!("target_blob={target_q}&workload_key=fn"),
    ] {
        assert_eq!(
            call(handler, "GET", "/v1/profiles", Some(&bad), ""),
            400,
            "query {bad}"
        );
    }

    let dup = format!(
        "{{\"target_blob\":\"{target}\",\"workload_key\":\"fn\",\"tenant_id\":7,\"tenant_id\":8,\"profile_blob_id\":\"{profile}\",\"ttl_ms\":1000}}"
    );
    assert_eq!(call(handler, "PUT", "/v1/profiles", None, &dup), 400);
    let bad_escape = put_profile_body(&target, "fn\\u+041", &profile, 1_000);
    assert_eq!(call(handler, "PUT", "/v1/profiles", None, &bad_escape), 400);
}

/// Review finding (low): zero TTLs and non-index profile / hot-set blob ids are rejected.
#[test]
fn zero_ttl_and_non_index_profile_ids_rejected() {
    let r = rig("zero-ttl");
    let handler = &r.handler;
    let fid = r.families.try_create_family(None).unwrap();
    let target = format_key(&hash_index(b"target")).unwrap();
    let profile = format_key(&hash_index(b"profile")).unwrap();
    let data_blob = format_key(&hash_data(b"data")).unwrap();

    assert_eq!(
        call(
            handler,
            "PUT",
            "/v1/profiles",
            None,
            &put_profile_body(&target, "fn", &profile, 0)
        ),
        400
    );
    assert_eq!(
        call(
            handler,
            "PUT",
            "/v1/profiles",
            None,
            &put_profile_body(&target, "fn", &data_blob, 1_000)
        ),
        400
    );
    let hot_data = format!(
        "{{\"target_blob\":\"{target}\",\"workload_key\":\"fn\",\"tenant_id\":7,\"profile_blob_id\":\"{profile}\",\"hot_set_hint_blob_id\":\"{data_blob}\",\"ttl_ms\":1000}}"
    );
    assert_eq!(call(handler, "PUT", "/v1/profiles", None, &hot_data), 400);

    let snap = put_index_blob(&r.arena.family_store(fid).unwrap(), vec![], b"snap");
    let snap = format_key(&snap).unwrap();
    let path = format!("/v1/families/{}/snapshots", fid.0);
    let zero = format!("{{\"snapshot_id\":\"{snap}\",\"pinned\":false,\"ttl_ms\":0}}");
    assert_eq!(call(handler, "POST", &path, None, &zero), 400);
    let one = format!("{{\"snapshot_id\":\"{snap}\",\"pinned\":false,\"ttl_ms\":1}}");
    assert_eq!(call(handler, "POST", &path, None, &one), 200);
}

fn encode_family_state(body_after_header: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(&FAMILY_STATE_MAGIC);
    out.extend_from_slice(&FAMILY_STATE_VERSION.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(body_after_header);
    let digest = hash_data(&out).digest;
    out.extend_from_slice(&digest);
    out
}

fn family_record_bytes(earliest: u64, last: u64) -> Vec<u8> {
    let mut b = Vec::new();
    b.extend_from_slice(&2u64.to_le_bytes()); // next_family_id
    b.extend_from_slice(&0u64.to_le_bytes()); // registry_writes
    b.extend_from_slice(&1u32.to_le_bytes()); // families
    b.extend_from_slice(&1u64.to_le_bytes());
    b.push(0); // base_image
    b.extend_from_slice(&0u32.to_le_bytes()); // live snapshots
    b.extend_from_slice(&[0u8; 24]); // total, dead, created
    b.push(1);
    b.extend_from_slice(&earliest.to_le_bytes());
    b.push(1);
    b.extend_from_slice(&last.to_le_bytes());
    b.extend_from_slice(&0u32.to_le_bytes()); // snapshots
    b.extend_from_slice(&0u32.to_le_bytes()); // profiles
    b
}

/// Review finding (low): `families.bin` with an empty `workload_key` or inverted death
/// timestamps is rejected on load.
#[test]
fn family_state_decode_rejects_empty_workload_key_and_inverted_deaths() {
    let tmp = TempDir::new("decode-strict");
    let clock = Arc::new(ManualClock::new(1));
    let path = tmp.path().join(FAMILY_STATE_FILE_NAME);
    let load = |bytes: &[u8]| {
        fs::write(&path, bytes).unwrap();
        FamilyRegistry::open_or_create(tmp.path(), clock.clone())
    };

    assert!(load(&encode_family_state(&family_record_bytes(5, 10))).is_ok());
    assert!(matches!(
        load(&encode_family_state(&family_record_bytes(10, 5))),
        Err(RegistryError::StateFormat(_))
    ));

    let mut b = Vec::new();
    b.extend_from_slice(&1u64.to_le_bytes());
    b.extend_from_slice(&0u64.to_le_bytes());
    b.extend_from_slice(&0u32.to_le_bytes()); // families
    b.extend_from_slice(&0u32.to_le_bytes()); // snapshots
    b.extend_from_slice(&1u32.to_le_bytes()); // profiles
    b.extend_from_slice(&hash_index(b"target").to_bytes());
    b.extend_from_slice(&0u32.to_le_bytes()); // empty workload_key
    b.extend_from_slice(&7u64.to_le_bytes());
    b.extend_from_slice(&hash_index(b"profile").to_bytes());
    b.push(0);
    b.extend_from_slice(&1u32.to_le_bytes());
    b.extend_from_slice(&u64::MAX.to_le_bytes());
    assert!(matches!(
        load(&encode_family_state(&b)),
        Err(RegistryError::StateFormat(_))
    ));
}

/// Review finding (low): global mark evaluates family root leases at `mark_start_ms`, not at a
/// later clock read.
#[test]
fn global_gc_evaluates_family_roots_at_mark_start() {
    let tmp = TempDir::new("roots-at");
    let store = Arc::new(LocalDirStore::open(tmp.path().join("blobs")).unwrap());
    let arena = Arc::new(FamilyArenaStore::open(tmp.path().join("arena")).unwrap());
    let (profile, _) = store
        .put_index(&IndexEnvelope::new(
            IndexKind::WorkingSetList,
            vec![],
            b"RVBP".to_vec(),
        ))
        .unwrap();

    let gc_clock = Arc::new(ManualClock::new(100_000));
    let family_clock = Arc::new(ManualClock::new(99_000));
    let family_reg = Arc::new(FamilyRegistry::new(family_clock.clone()));
    family_reg
        .try_put_profile_hint(
            ProfileHintKey {
                target_blob: hash_index(b"target"),
                workload_key: "fn".into(),
                tenant_id: 1,
            },
            profile,
            None,
            1,
            1_500,
        )
        .unwrap();
    // The hint expires at 100_500: live at mark start (100_000), expired by 101_000.
    family_clock.advance(2_000);
    assert!(family_reg.global_roots_at(100_000).contains(&profile));
    assert!(!family_reg.global_roots().contains(&profile));

    let gc = GarbageCollector::new(
        GcConfig::new(100, 100, 100, 1_000).unwrap(),
        Arc::new(
            ManifestRegistry::open_with_clock(tmp.path().join("state"), gc_clock.clone()).unwrap(),
        ),
        store,
        Arc::new(InMemoryLiveRootSource::new()),
        Arc::new(InMemoryVolumeRootSource::new()),
        gc_clock,
    )
    .unwrap()
    .with_family_registry(family_reg, arena);
    assert!(gc.mark().unwrap().marked.contains(&profile));
}

struct Rig {
    _tmp: TempDir,
    clock: Arc<ManualClock>,
    arena: Arc<FamilyArenaStore>,
    shared: Arc<LocalDirStore>,
    families: Arc<FamilyRegistry>,
    gc: Arc<GarbageCollector>,
    handler: RegistryHttpHandler,
}

/// Handler, collectors and stores wired as the daemon wires them. The clock runs ahead of the
/// wall clock, so every blob a test writes is already older than the grace period.
fn rig(label: &str) -> Rig {
    let tmp = TempDir::new(label);
    let arena = Arc::new(FamilyArenaStore::open(tmp.path().join("arena")).unwrap());
    let shared = arena.shared_store();
    let state_dir = tmp.path().join("state");
    let wall_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64;
    let clock = Arc::new(ManualClock::new(wall_ms + 10_000_000));
    let manifest_reg =
        Arc::new(ManifestRegistry::open_with_clock(&state_dir, clock.clone()).unwrap());
    let families = Arc::new(
        FamilyRegistry::open_or_create(&state_dir, clock.clone())
            .unwrap()
            .with_root_stores(shared.clone(), Arc::clone(&arena)),
    );
    let gc = Arc::new(
        GarbageCollector::new(
            GcConfig::new(100, 100, 100, 1_000).unwrap(),
            Arc::clone(&manifest_reg),
            shared.clone(),
            Arc::new(InMemoryLiveRootSource::new()),
            Arc::new(InMemoryVolumeRootSource::new()),
            clock.clone(),
        )
        .unwrap()
        .with_family_registry(Arc::clone(&families), Arc::clone(&arena)),
    );
    let collector = Arc::new(
        FamilyCollector::new(
            Arc::clone(&families),
            Arc::clone(&arena),
            clock.clone(),
            500,
            0.20,
        )
        .unwrap(),
    );
    let handler = RegistryHttpHandler::new(manifest_reg, Arc::clone(&gc))
        .with_families(Arc::clone(&families), collector);
    Rig {
        _tmp: tmp,
        clock,
        arena,
        shared,
        families,
        gc,
        handler,
    }
}

fn call_body(
    handler: &RegistryHttpHandler,
    method: &str,
    path: &str,
    query: Option<&str>,
    body: &str,
) -> (u16, String) {
    let resp = handler.handle(&HttpRequest {
        method: method.into(),
        path: path.into(),
        query: query.map(str::to_owned),
        body: body.as_bytes().to_vec(),
        peer_role: None,
    });
    (resp.status, String::from_utf8(resp.body).unwrap())
}

fn put_index_blob(store: &LocalDirStore, refs: Vec<BlobId>, payload: &[u8]) -> BlobId {
    store
        .put_index(&IndexEnvelope::new(
            IndexKind::WorkingSetList,
            refs,
            payload.to_vec(),
        ))
        .unwrap()
        .0
}

/// Round-2 review B1: shared blobs reachable only through a live family snapshot survive global
/// GC, and are reclaimed once the snapshot is dropped.
#[test]
fn global_gc_keeps_shared_blobs_reachable_only_from_a_family_snapshot() {
    let r = rig("b1-family-root");
    let (data, _) = r.shared.put_data(b"shared-data-under-parent").unwrap();
    let parent = put_index_blob(&r.shared, vec![data], b"parent");
    let (orphan, _) = r.shared.put_data(b"shared-orphan").unwrap();

    let fid = r.families.try_create_family(None).unwrap();
    let fam_store = r.arena.family_store(fid).unwrap();
    let snap = put_index_blob(&fam_store, vec![parent], b"family-snapshot");
    r.families
        .register_pinned_snapshot(snap, Some(fid), 0)
        .unwrap();

    let report = r.gc.collect().unwrap();
    assert_eq!(report.deleted_count, 1, "only the orphan goes: {report:?}");
    assert!(r.shared.head(&orphan).unwrap().is_none());
    assert!(r.shared.head(&parent).unwrap().is_some(), "parent index");
    assert!(r.shared.head(&data).unwrap().is_some(), "parent's data");

    assert!(r.families.try_drop_snapshot(&snap).unwrap());
    r.gc.collect().unwrap();
    assert!(r.shared.head(&parent).unwrap().is_none());
    assert!(r.shared.head(&data).unwrap().is_none());
}

/// Round-2 review B2: a registration naming a blob that was never uploaded is refused, so it
/// cannot become a dangling root that aborts every later mark.
#[test]
fn registering_a_missing_blob_is_refused_and_gc_keeps_running() {
    let r = rig("b2-missing");
    let h = &r.handler;
    let target = format_key(&hash_index(b"target")).unwrap();
    let missing = format_key(&hash_index(b"never-uploaded")).unwrap();
    let present = format_key(&put_index_blob(&r.shared, vec![], b"RVBP")).unwrap();
    let fid = r.families.try_create_family(None).unwrap();
    let snap_path = format!("/v1/families/{}/snapshots", fid.0);
    let with_hot = |hot: &str| {
        format!(
            "{{\"target_blob\":\"{target}\",\"workload_key\":\"fn\",\"tenant_id\":7,\"profile_blob_id\":\"{present}\",\"hot_set_hint_blob_id\":\"{hot}\",\"ttl_ms\":60000}}"
        )
    };
    let pinned = |id: &str| format!("{{\"snapshot_id\":\"{id}\",\"pinned\":true}}");
    let leased =
        |id: &str| format!("{{\"snapshot_id\":\"{id}\",\"pinned\":false,\"ttl_ms\":60000}}");
    let base = |id: &str| format!("{{\"base_image\":\"{id}\"}}");

    let profile_missing = put_profile_body(&target, "fn", &missing, 60_000);
    for (method, path, body) in [
        ("PUT", "/v1/profiles", profile_missing),
        ("PUT", "/v1/profiles", with_hot(&missing)),
        ("POST", "/v1/families", base(&missing)),
        ("POST", snap_path.as_str(), pinned(&missing)),
        ("POST", snap_path.as_str(), leased(&missing)),
    ] {
        let (status, resp) = call_body(h, method, path, None, &body);
        assert_eq!(status, 409, "{method} {path} {body}: {resp}");
    }
    assert!(r.families.list_profile_hints().is_empty());
    assert_eq!(r.families.family_count(), 1);
    r.gc.collect().expect("nothing was registered");

    // That collection swept the still unregistered blob; upload it again.
    put_index_blob(&r.shared, vec![], b"RVBP");
    let snap = put_index_blob(&r.arena.family_store(fid).unwrap(), vec![], b"snapshot");
    let snap = format_key(&snap).unwrap();
    for (method, path, body) in [
        ("PUT", "/v1/profiles", with_hot(&present)),
        ("POST", "/v1/families", base(&present)),
        ("POST", snap_path.as_str(), pinned(&snap)),
    ] {
        let (status, resp) = call_body(h, method, path, None, &body);
        assert_eq!(status, 200, "{method} {path} {body}: {resp}");
    }
    r.gc.collect().expect("every registered root exists");
}

/// Round-2 review B2: lease TTLs are capped, so no registration is a root for ever.
#[test]
fn lease_ttl_is_capped() {
    let r = rig("b2-ttl");
    let target = format_key(&hash_index(b"target")).unwrap();
    let profile = format_key(&put_index_blob(&r.shared, vec![], b"RVBP")).unwrap();
    let fid = r.families.try_create_family(None).unwrap();
    let snap = put_index_blob(&r.arena.family_store(fid).unwrap(), vec![], b"snapshot");
    let snap_key = format_key(&snap).unwrap();
    let snap_path = format!("/v1/families/{}/snapshots", fid.0);
    let leased =
        |ttl: u64| format!("{{\"snapshot_id\":\"{snap_key}\",\"pinned\":false,\"ttl_ms\":{ttl}}}");

    for ttl in [MAX_LEASE_TTL_MS + 1, u64::MAX] {
        let body = put_profile_body(&target, "fn", &profile, ttl);
        assert_eq!(call(&r.handler, "PUT", "/v1/profiles", None, &body), 400);
        assert_eq!(
            call(&r.handler, "POST", &snap_path, None, &leased(ttl)),
            400
        );
    }
    assert!(r.families.list_profile_hints().is_empty());

    let body = put_profile_body(&target, "fn", &profile, MAX_LEASE_TTL_MS);
    assert_eq!(call(&r.handler, "PUT", "/v1/profiles", None, &body), 200);
    let at_cap = leased(MAX_LEASE_TTL_MS);
    assert_eq!(call(&r.handler, "POST", &snap_path, None, &at_cap), 200);
    assert!(
        r.families
            .try_renew_snapshot_lease(&snap, u64::MAX)
            .is_err()
    );
    r.clock.advance(MAX_LEASE_TTL_MS);
    assert!(r.families.global_roots().is_empty());
}

/// Round-2 review B2: `DELETE /v1/profiles` removes a hint whose blob was lost, which is what
/// lets global GC run again.
#[test]
fn delete_profile_unblocks_gc_after_its_blob_is_lost() {
    let r = rig("b2-delete");
    let target = format_key(&hash_index(b"target")).unwrap();
    let profile = put_index_blob(&r.shared, vec![], b"RVBP");
    let body = put_profile_body(&target, "fn", &format_key(&profile).unwrap(), 60_000);
    assert_eq!(call(&r.handler, "PUT", "/v1/profiles", None, &body), 200);

    assert!(r.shared.delete(&profile, None).unwrap());
    assert!(matches!(
        r.gc.collect(),
        Err(RegistryError::MarkAborted { .. })
    ));

    let query = format!(
        "target_blob={}&workload_key=fn&tenant_id=7",
        target.replace('/', "%2F")
    );
    let q = Some(query.as_str());
    assert_eq!(call(&r.handler, "DELETE", "/v1/profiles", q, ""), 200);
    assert_eq!(call(&r.handler, "GET", "/v1/profiles", q, ""), 404);
    r.gc.collect().expect("the dangling hint is gone");
    assert_eq!(call(&r.handler, "DELETE", "/v1/profiles", q, ""), 404);
    let bad = format!("{query}&bogus=1");
    assert_eq!(
        call(&r.handler, "DELETE", "/v1/profiles", Some(&bad), ""),
        400
    );
}

/// Round-2 review H1: a family whose mark fails is reported and left alone; the other families
/// are still swept. Round-3 review F8: the run then answers 500, with the report as its body.
#[test]
fn family_gc_sweeps_healthy_families_past_a_broken_one() {
    let r = rig("h1-bad-family");
    let mut orphans = Vec::new();
    for n in 0..2u8 {
        let fid = r.families.try_create_family(None).unwrap();
        let fam_store = r.arena.family_store(fid).unwrap();
        let live = put_index_blob(&fam_store, vec![], &[b'l', n]);
        r.families
            .register_pinned_snapshot(live, Some(fid), 100)
            .unwrap();
        let dead = put_index_blob(&fam_store, vec![], &[b'd', n]);
        r.families
            .register_leased_snapshot(dead, Some(fid), 1, 100)
            .unwrap();
        let (orphan, _) = fam_store.put_data(&[b'o', n]).unwrap();
        orphans.push((fid, fam_store, orphan));
    }
    let (bad, good) = (&orphans[0], &orphans[1]);
    let lost = put_index_blob(&bad.1, vec![], b"lost");
    r.families
        .register_pinned_snapshot(lost, Some(bad.0), 0)
        .unwrap();
    assert!(bad.1.delete(&lost, None).unwrap());
    r.clock.advance(10_000);

    let (status, body) = call_body(&r.handler, "POST", "/v1/gc/families/run", None, "");
    assert_eq!(status, 500, "{body}");
    let failed = format!("\"failed_families\":[{{\"family_id\":{},", bad.0.0);
    assert!(body.contains(&failed), "{body}");
    assert!(body.contains("\"live_families_swept\":1"), "{body}");
    assert!(
        good.1.head(&good.2).unwrap().is_none(),
        "healthy family swept"
    );
    assert!(
        bad.1.head(&bad.2).unwrap().is_some(),
        "broken family untouched"
    );
}

/// Round-3 review F1: a snapshot whose lease lapsed, and whose shared closure global GC then
/// swept, is not registered again (leased or pinned) until that closure is uploaded again.
#[test]
fn a_lapsed_snapshot_is_not_revived_over_a_swept_closure() {
    let r = rig("f1-swept");
    let h = &r.handler;
    let parent = put_index_blob(&r.shared, vec![], b"parent");
    let fid = r.families.try_create_family(None).unwrap();
    let fam_store = r.arena.family_store(fid).unwrap();
    let snap = put_index_blob(&fam_store, vec![parent], b"family-snapshot");
    let path = format!("/v1/families/{}/snapshots", fid.0);
    let key = format_key(&snap).unwrap();
    let leased = format!("{{\"snapshot_id\":\"{key}\",\"pinned\":false,\"ttl_ms\":1000}}");
    let pinned = format!("{{\"snapshot_id\":\"{key}\",\"pinned\":true}}");
    assert_eq!(call(h, "POST", &path, None, &leased), 200);

    r.clock.advance(2_000);
    r.gc.collect().unwrap();
    assert!(
        r.shared.head(&parent).unwrap().is_none(),
        "lapsed closure swept"
    );
    assert!(
        fam_store.head(&snap).unwrap().is_some(),
        "snapshot still in its arena"
    );

    // The first refusal prunes the lapsed lease; the next registration is new and finds the
    // swept parent.
    for (body, why) in [(&leased, "lapsed"), (&pinned, "not in the store")] {
        let (status, resp) = call_body(h, "POST", &path, None, body);
        assert_eq!(status, 409, "{body}: {resp}");
        assert!(resp.contains(why), "{resp}");
    }
    assert!(r.families.get_snapshot_lease(&snap).is_none());
    r.gc.collect().expect("nothing dangling was registered");

    put_index_blob(&r.shared, vec![], b"parent");
    assert_eq!(call(h, "POST", &path, None, &pinned), 200);
    r.gc.collect().expect("the closure is whole again");
    assert!(r.shared.head(&parent).unwrap().is_some());
}

/// Round-3 review F1: a lapsed lease is refused even while its closure is still there (a mark
/// that did not root it may be sweeping it), and the retry registers it as new.
#[test]
fn a_lapsed_lease_is_refused_once_then_registers_as_new() {
    let r = rig("f1-lapsed");
    let fid = r.families.try_create_family(None).unwrap();
    let snap = put_index_blob(&r.arena.family_store(fid).unwrap(), vec![], b"snapshot");
    r.families
        .register_leased_snapshot(snap, Some(fid), 1_000, 0)
        .unwrap();
    r.clock.advance(1_000);
    assert!(matches!(
        r.families.register_pinned_snapshot(snap, Some(fid), 0),
        Err(RegistryError::LeaseLapsed(id)) if id == snap
    ));
    assert!(r.families.get_snapshot_lease(&snap).is_none());
    assert!(
        r.families
            .get_family(fid)
            .unwrap()
            .live_snapshots
            .is_empty()
    );
    r.families
        .register_pinned_snapshot(snap, Some(fid), 0)
        .unwrap();
    assert!(r.families.get_snapshot_lease(&snap).unwrap().pinned);
}

/// Round-3 review F3: a lost base image can be unpinned, which is what lets global GC run again.
/// A whole one is refused, with or without live snapshots (the pin keeps it for snapshots not
/// yet registered), and an error while deciding "lost" is an error.
#[test]
fn delete_base_image_unblocks_gc_after_it_is_lost() {
    let r = rig("f3-base");
    let h = &r.handler;
    let base = put_index_blob(&r.shared, vec![], b"base");
    let fid = r.families.try_create_family(Some(base)).unwrap();
    let snap = put_index_blob(&r.arena.family_store(fid).unwrap(), vec![], b"snapshot");
    r.families
        .register_pinned_snapshot(snap, Some(fid), 0)
        .unwrap();
    let path = format!("/v1/families/{}/base_image", fid.0);

    assert_eq!(call(h, "DELETE", &path, None, ""), 409);
    r.gc.collect().unwrap();
    assert!(r.shared.head(&base).unwrap().is_some(), "still pinned");

    assert!(r.shared.delete(&base, None).unwrap());
    assert!(matches!(
        r.gc.collect(),
        Err(RegistryError::MarkAborted { .. })
    ));
    let (status, body) = call_body(h, "DELETE", &path, None, "");
    assert_eq!(status, 200, "{body}");
    assert_eq!(
        body,
        format!("{{\"family_id\":{},\"base_image\":null}}\n", fid.0)
    );
    assert_eq!(r.families.get_family(fid).unwrap().base_image, None);
    r.gc.collect().expect("the lost base is no longer a root");
    assert!(r.families.get_snapshot_lease(&snap).is_some());
    assert_eq!(call(h, "DELETE", &path, None, ""), 200);

    let idle_base = put_index_blob(&r.shared, vec![], b"idle-base");
    let idle = r.families.try_create_family(Some(idle_base)).unwrap();
    let idle_path = format!("/v1/families/{}/base_image", idle.0);
    assert_eq!(call(h, "DELETE", &idle_path, None, ""), 409);
    r.gc.collect().unwrap();
    assert!(
        r.shared.head(&idle_base).unwrap().is_some(),
        "idle base pinned"
    );

    let tree = put_index_blob(&r.shared, vec![], b"tree");
    let broken_base = put_index_blob(&r.shared, vec![tree], b"broken-base");
    let broken = r.families.try_create_family(Some(broken_base)).unwrap();
    assert!(r.shared.delete(&tree, None).unwrap());
    let broken_path = format!("/v1/families/{}/base_image", broken.0);
    assert_eq!(
        call(h, "DELETE", &broken_path, None, ""),
        200,
        "lost below the root"
    );
    assert_eq!(r.families.get_family(broken).unwrap().base_image, None);

    for (method, path, want) in [
        ("GET", path.as_str(), 405),
        ("POST", path.as_str(), 405),
        ("DELETE", "/v1/families/99/base_image", 404),
        ("DELETE", "/v1/families/0/base_image", 400),
        ("DELETE", "/v1/families/+1/base_image", 400),
        ("DELETE", "/v1/families/1/base_image/x", 404),
    ] {
        assert_eq!(call(h, method, path, None, ""), want, "{method} {path}");
    }

    // Not in the shared store, and every stat of a family directory fails: an error, still pinned.
    assert!(r.shared.delete(&idle_base, None).unwrap());
    let families_dir = r.arena.family_dir(fid).parent().unwrap().to_path_buf();
    fs::remove_dir_all(&families_dir).unwrap();
    fs::write(&families_dir, b"not a directory").unwrap();
    assert_eq!(call(h, "DELETE", &idle_path, None, ""), 500);
    assert_eq!(
        r.families.get_family(idle).unwrap().base_image,
        Some(idle_base)
    );
}

/// Round-3 review F4: a stat error on a family arena directory is an error, never "absent". With
/// `abort_on_missing_index` off, treating it as absent left a live snapshot's shared closure
/// unmarked, and it was swept.
#[test]
fn stat_errors_on_a_family_arena_fail_closed() {
    let r = rig("f4-stat");
    let parent = put_index_blob(&r.shared, vec![], b"parent");
    let fid = r.families.try_create_family(None).unwrap();
    let snap = put_index_blob(
        &r.arena.family_store(fid).unwrap(),
        vec![parent],
        b"snapshot",
    );
    r.families
        .register_pinned_snapshot(snap, Some(fid), 0)
        .unwrap();
    let mut config = GcConfig::new(100, 100, 100, 1_000).unwrap();
    config.abort_on_missing_index = false;
    let gc = GarbageCollector::new(
        config,
        Arc::new(
            ManifestRegistry::open_with_clock(r._tmp.path().join("f4-state"), r.clock.clone())
                .unwrap(),
        ),
        r.shared.clone(),
        Arc::new(InMemoryLiveRootSource::new()),
        Arc::new(InMemoryVolumeRootSource::new()),
        r.clock.clone(),
    )
    .unwrap()
    .with_family_registry(Arc::clone(&r.families), Arc::clone(&r.arena));

    // Every stat of a family directory now fails with ENOTDIR.
    let families_dir = r.arena.family_dir(fid).parent().unwrap().to_path_buf();
    fs::remove_dir_all(&families_dir).unwrap();
    fs::write(&families_dir, b"not a directory").unwrap();

    assert!(gc.collect().is_err());
    assert!(r.shared.head(&parent).unwrap().is_some(), "closure kept");
    let other = hash_index(b"not-uploaded");
    assert!(matches!(
        r.families.register_pinned_snapshot(other, Some(fid), 0),
        Err(RegistryError::Io(_))
    ));

    // Phase A: a dead family whose arena holds a running job's blob is not purged either.
    let tmp = TempDir::new("f4-phase-a");
    let arena = Arc::new(FamilyArenaStore::open(tmp.path().join("arena")).unwrap());
    let clock = Arc::new(ManualClock::new(1_000_000));
    let family_reg = Arc::new(FamilyRegistry::new(clock.clone()));
    let dead = family_reg.try_create_family(None).unwrap();
    let (job_blob, _) = arena.family_store(dead).unwrap().put_data(b"job").unwrap();
    clock.advance(10_000);
    let live = Arc::new(InMemoryLiveRootSource::new());
    live.set_job_roots(JobId::new(1, 1), vec![job_blob]);
    let collector =
        FamilyCollector::new(Arc::clone(&family_reg), Arc::clone(&arena), clock, 500, 0.2)
            .unwrap()
            .with_live_roots(live);
    let families_dir = arena.family_dir(dead).parent().unwrap().to_path_buf();
    fs::remove_dir_all(&families_dir).unwrap();
    fs::write(&families_dir, b"not a directory").unwrap();
    assert!(collector.collect_direct().is_err());
    assert!(family_reg.get_family(dead).is_some(), "family must survive");
}

/// Round-3 review F8: `DELETE /v1/profiles` answers an expired hint as `GET` does, with 404.
#[test]
fn delete_profile_of_an_expired_hint_is_not_found() {
    let r = rig("f8-expired");
    let target = format_key(&hash_index(b"target")).unwrap();
    let profile = format_key(&put_index_blob(&r.shared, vec![], b"RVBP")).unwrap();
    let body = put_profile_body(&target, "fn", &profile, 1_000);
    assert_eq!(call(&r.handler, "PUT", "/v1/profiles", None, &body), 200);
    r.clock.advance(1_000);
    let query = format!(
        "target_blob={}&workload_key=fn&tenant_id=7",
        target.replace('/', "%2F")
    );
    let q = Some(query.as_str());
    assert_eq!(call(&r.handler, "GET", "/v1/profiles", q, ""), 404);
    assert_eq!(call(&r.handler, "DELETE", "/v1/profiles", q, ""), 404);
}

/// Advances by `step` on every read, so that a lease can lapse between two reads of one call.
struct SteppingClock {
    now: AtomicU64,
    step: AtomicU64,
}

impl SteppingClock {
    fn set(&self, now: u64, step: u64) {
        self.now.store(now, Ordering::SeqCst);
        self.step.store(step, Ordering::SeqCst);
    }
}

impl Clock for SteppingClock {
    fn now_unix_ms(&self) -> u64 {
        self.now
            .fetch_add(self.step.load(Ordering::SeqCst), Ordering::SeqCst)
    }
}

/// Round-3 follow-up FU1: a lease that lapses after a registration's first look but before it
/// takes the write lock is judged at the lock, so it is refused, not revived.
#[test]
fn a_lease_lapsing_before_the_write_lock_is_not_revived() {
    let clock = Arc::new(SteppingClock {
        now: AtomicU64::new(1_000),
        step: AtomicU64::new(0),
    });
    let families = FamilyRegistry::new(clock.clone());
    let fid = families.try_create_family(None).unwrap();
    let leased = hash_index(b"leased");
    let pinned = hash_index(b"pinned");
    for id in [leased, pinned] {
        families
            .register_leased_snapshot(id, Some(fid), 100, 0)
            .unwrap();
    }

    // A registration reads the clock before the lock (1_099: live) and under it (1_101: lapsed
    // at 1_100).
    clock.set(1_099, 2);
    assert!(matches!(
        families.register_leased_snapshot(leased, Some(fid), 100, 0),
        Err(RegistryError::LeaseLapsed(_))
    ));
    clock.set(1_099, 2);
    assert!(matches!(
        families.register_pinned_snapshot(pinned, Some(fid), 0),
        Err(RegistryError::LeaseLapsed(_))
    ));
    assert!(families.get_family(fid).unwrap().live_snapshots.is_empty());
}

/// Round-3 follow-up FU3: registering into an unknown family is refused before anything is
/// checked, not reported as checked.
#[test]
fn registering_into_an_unknown_family_is_refused() {
    let r = rig("fu3-unknown");
    let snap = put_index_blob(&r.shared, vec![], b"snapshot");
    for res in [
        r.families
            .register_leased_snapshot(snap, Some(FamilyId(42)), 1_000, 0),
        r.families
            .register_pinned_snapshot(snap, Some(FamilyId(42)), 0),
    ] {
        assert!(
            matches!(res, Err(RegistryError::InvalidInput(_))),
            "{res:?}"
        );
    }
    let (status, _) = call_body(
        &r.handler,
        "POST",
        "/v1/families/42/snapshots",
        None,
        &format!(
            "{{\"snapshot_id\":\"{}\",\"pinned\":true}}",
            format_key(&snap).unwrap()
        ),
    );
    assert_eq!(status, 400);
}

struct CountingBlobStore {
    inner: Arc<dyn BlobStore>,
    heads: AtomicU64,
    gets: AtomicU64,
}

impl CountingBlobStore {
    fn new(inner: Arc<dyn BlobStore>) -> Self {
        Self {
            inner,
            heads: AtomicU64::new(0),
            gets: AtomicU64::new(0),
        }
    }

    fn reset(&self) {
        self.heads.store(0, Ordering::SeqCst);
        self.gets.store(0, Ordering::SeqCst);
    }

    fn counts(&self) -> (u64, u64) {
        (
            self.heads.load(Ordering::SeqCst),
            self.gets.load(Ordering::SeqCst),
        )
    }
}

impl BlobStore for CountingBlobStore {
    fn put(
        &self,
        id: &BlobId,
        bytes: &[u8],
    ) -> Result<rvisor_blob::BlobMeta, rvisor_blob::BlobError> {
        self.inner.put(id, bytes)
    }

    fn get(&self, id: &BlobId) -> Result<Vec<u8>, rvisor_blob::BlobError> {
        self.gets.fetch_add(1, Ordering::SeqCst);
        self.inner.get(id)
    }

    fn get_range(
        &self,
        id: &BlobId,
        offset: u64,
        len: usize,
    ) -> Result<Vec<u8>, rvisor_blob::BlobError> {
        self.gets.fetch_add(1, Ordering::SeqCst);
        self.inner.get_range(id, offset, len)
    }

    fn head(&self, id: &BlobId) -> Result<Option<rvisor_blob::BlobMeta>, rvisor_blob::BlobError> {
        self.heads.fetch_add(1, Ordering::SeqCst);
        self.inner.head(id)
    }

    fn delete(
        &self,
        id: &BlobId,
        version_id: Option<&str>,
    ) -> Result<bool, rvisor_blob::BlobError> {
        self.inner.delete(id, version_id)
    }

    fn list(
        &self,
        class: Option<rvisor_blob::BlobClass>,
    ) -> Result<Vec<(BlobId, rvisor_blob::BlobMeta)>, rvisor_blob::BlobError> {
        self.inner.list(class)
    }
}

/// Step 13a: incremental verified-live-closure cache makes delta registration O(delta) while
/// preserving full safety when a voucher lapses before or during registration.
#[test]
fn incremental_closure_cache_short_circuits_delta_and_catches_lapsed_voucher() {
    let tmp = TempDir::new("step13a-closure-cache");
    let raw_shared = Arc::new(LocalDirStore::open(tmp.path().join("shared")).unwrap());
    let shared = Arc::new(CountingBlobStore::new(
        Arc::clone(&raw_shared) as Arc<dyn BlobStore>
    ));
    let arena = Arc::new(FamilyArenaStore::open(tmp.path().join("arena")).unwrap());
    let now_wall_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64;
    let clock = Arc::new(ManualClock::new(now_wall_ms + 10_000));
    let families = Arc::new(FamilyRegistry::new(clock.clone()).with_root_stores(
        Arc::clone(&shared) as Arc<dyn BlobStore>,
        Arc::clone(&arena),
    ));
    let fid = families.try_create_family(None).unwrap();

    // Base tree: root -> [left_mid -> [l0, l1], right_mid -> [r0, r1]] (7 index blobs).
    let l0 = put_index_blob(&raw_shared, vec![], b"l0");
    let l1 = put_index_blob(&raw_shared, vec![], b"l1");
    let r0 = put_index_blob(&raw_shared, vec![], b"r0");
    let r1 = put_index_blob(&raw_shared, vec![], b"r1");
    let left_mid = put_index_blob(&raw_shared, vec![l0, l1], b"left_mid");
    let right_mid = put_index_blob(&raw_shared, vec![r0, r1], b"right_mid");
    let s0 = put_index_blob(&raw_shared, vec![left_mid, right_mid], b"s0");

    shared.reset();
    families
        .register_leased_snapshot(s0, Some(fid), 5_000, 0)
        .unwrap();
    assert_eq!(
        shared.counts(),
        (1, 7),
        "fresh base traces all 7 index blobs"
    );

    // Delta S1 shares `right_mid` with live `s0` and replaces `left_mid` (3 new index blobs).
    let l0_v2 = put_index_blob(&raw_shared, vec![], b"l0-v2");
    let left_mid_v2 = put_index_blob(&raw_shared, vec![l0_v2, l1], b"left_mid-v2");
    let s1 = put_index_blob(&raw_shared, vec![left_mid_v2, right_mid], b"s1");

    shared.reset();
    families
        .register_leased_snapshot(s1, Some(fid), 20_000, 0)
        .unwrap();
    // Only s1, left_mid_v2, l0_v2 are fetched; right_mid and l1 are vouched by live s0.
    assert_eq!(
        shared.counts(),
        (1, 3),
        "delta registration must short-circuit at live-vouched children"
    );

    // Expire s0 (s1 stays live!). Now `right_mid`'s voucher (s0) is dead.
    clock.advance(5_000);
    // Delete r0 from raw_shared to simulate GC sweeping an unrooted subtree if s0 lapsed.
    // Registering a new snapshot S_bad referencing `right_mid` directly must NOT trust dead s0.
    let s_bad = put_index_blob(&raw_shared, vec![right_mid], b"s-bad");
    assert!(raw_shared.delete(&r0, None).unwrap());
    assert!(matches!(
        families.register_leased_snapshot(s_bad, Some(fid), 5_000, 0),
        Err(RegistryError::BlobNotUploaded(id)) if id == r0
    ));

    // Re-upload r0, and test the TOCTOU voucher-lapse race using SteppingClock:
    // voucher expires between `checked_at` (before lock) and `now` (under write lock),
    // forcing an automatic uncached full-trace retry!
    put_index_blob(&raw_shared, vec![], b"r0");
    let step_clock = Arc::new(SteppingClock {
        now: AtomicU64::new(1_000),
        step: AtomicU64::new(0),
    });
    let step_reg = FamilyRegistry::new(step_clock.clone()).with_root_stores(
        Arc::clone(&shared) as Arc<dyn BlobStore>,
        Arc::clone(&arena),
    );
    let sfid = step_reg.try_create_family(None).unwrap();
    step_reg
        .register_leased_snapshot(s0, Some(sfid), 100, 0)
        .unwrap();

    // s0 expires at 1_100; at 1_099 s0 is live (so s1 short-circuits on s0), then under write
    // lock clock reads 1_101 (s0 lapsed!), so step_reg retries uncached (fetching all 7 blobs).
    step_clock.set(1_099, 2);
    shared.reset();
    step_reg
        .register_leased_snapshot(s1, Some(sfid), 5_000, 0)
        .unwrap();
    let (_heads, gets) = shared.counts();
    assert_eq!(
        gets,
        3 + 7,
        "voucher-lapse race must retry uncached and trace the full closure (3 cached + 7 full)"
    );
}

/// Step 13a: pinning a live leased snapshot checks only the root (its closure has been
/// continuously protected by GC since initial registration), whereas pinning or re-registering
/// a lapsed snapshot always refuses with `LeaseLapsed` first and closure-checks on retry.
#[test]
fn pinning_live_leased_snapshot_checks_only_root_while_lapsed_refuses_and_rechecks_closure() {
    let tmp = TempDir::new("step13a-pin-live-vs-lapsed");
    let raw_shared = Arc::new(LocalDirStore::open(tmp.path().join("shared")).unwrap());
    let shared = Arc::new(CountingBlobStore::new(
        Arc::clone(&raw_shared) as Arc<dyn BlobStore>
    ));
    let arena = Arc::new(FamilyArenaStore::open(tmp.path().join("arena")).unwrap());
    let now_wall_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64;
    let clock = Arc::new(ManualClock::new(now_wall_ms + 10_000));
    let families = Arc::new(FamilyRegistry::new(clock.clone()).with_root_stores(
        Arc::clone(&shared) as Arc<dyn BlobStore>,
        Arc::clone(&arena),
    ));
    let manifests =
        Arc::new(ManifestRegistry::open_with_clock(tmp.path().join("reg"), clock.clone()).unwrap());
    let gc = GarbageCollector::new(
        GcConfig::new(100, 100, 100, 1_000).unwrap(),
        manifests,
        Arc::clone(&raw_shared) as Arc<dyn BlobStore>,
        Arc::new(InMemoryLiveRootSource::new()),
        Arc::new(InMemoryVolumeRootSource::new()),
        clock.clone(),
    )
    .unwrap()
    .with_family_registry(Arc::clone(&families), Arc::clone(&arena));

    let fid = families.try_create_family(None).unwrap();
    let fam_store = arena.family_store(fid).unwrap();

    // Live snapshot with deep shared closure: snap_live (in arena) -> mid -> leaf (in shared).
    let leaf = put_index_blob(&raw_shared, vec![], b"live-leaf");
    let mid = put_index_blob(&raw_shared, vec![leaf], b"live-mid");
    let snap_live = put_index_blob(&fam_store, vec![mid], b"snap-live");

    families
        .register_leased_snapshot(snap_live, Some(fid), 5_000, 0)
        .unwrap();

    // Pin while live: checks only the root (0 shared index `get`s).
    shared.reset();
    families
        .register_pinned_snapshot(snap_live, Some(fid), 0)
        .unwrap();
    assert_eq!(
        shared.counts().1,
        0,
        "pinning a live leased snapshot must check only the root (0 index gets)"
    );
    assert!(families.get_snapshot_lease(&snap_live).unwrap().pinned);

    // Advance past original lease + GC grace: pinned snapshot and its entire closure survive GC.
    clock.advance(10_000);
    gc.collect().unwrap();
    assert!(raw_shared.head(&mid).unwrap().is_some());
    assert!(raw_shared.head(&leaf).unwrap().is_some());

    // Second snapshot whose lease lapses and whose deep leaf is swept by GC.
    let leaf2 = put_index_blob(&raw_shared, vec![], b"lapsed-leaf");
    let mid2 = put_index_blob(&raw_shared, vec![leaf2], b"lapsed-mid");
    let snap_lapsed = put_index_blob(&fam_store, vec![mid2], b"snap-lapsed");
    families
        .register_leased_snapshot(snap_lapsed, Some(fid), 1_000, 0)
        .unwrap();

    clock.advance(5_000);
    gc.collect().unwrap();
    assert!(
        raw_shared.head(&leaf2).unwrap().is_none(),
        "lapsed leaf swept"
    );

    // First pin attempt on lapsed lease MUST refuse with LeaseLapsed (and prune the entry).
    assert!(matches!(
        families.register_pinned_snapshot(snap_lapsed, Some(fid), 0),
        Err(RegistryError::LeaseLapsed(id)) if id == snap_lapsed
    ));
    // Retry MUST closure-check and refuse because mid2/leaf2 were swept.
    assert!(matches!(
        families.register_pinned_snapshot(snap_lapsed, Some(fid), 0),
        Err(RegistryError::BlobNotUploaded(id)) if id == mid2
    ));

    // Re-upload swept closure; retry now succeeds and global GC stays healthy.
    put_index_blob(&raw_shared, vec![], b"lapsed-leaf");
    put_index_blob(&raw_shared, vec![leaf2], b"lapsed-mid");
    families
        .register_pinned_snapshot(snap_lapsed, Some(fid), 0)
        .unwrap();
    gc.collect().unwrap();
    assert!(raw_shared.head(&leaf2).unwrap().is_some());
}

/// Regression test for PR #604 GC soundness review finding:
/// `verified_index_cache` must isolate family-arena closures so a snapshot in Family B, an
/// unscoped snapshot, or a `BaseImage` can never skip or cache an index blob whose transitive
/// closure depends on Family A's arena, and purging Family A must cause subsequent registrations
/// referencing those roots to fail with `BlobNotUploaded`.
#[test]
fn verified_index_cache_isolates_family_arenas_across_purge() {
    let tmp = TempDir::new("step13a-arena-isolation");
    let arena = Arc::new(FamilyArenaStore::open(tmp.path().join("arena")).unwrap());
    let shared = arena.shared_store();
    let clock = Arc::new(ManualClock::new(100_000));
    let families = Arc::new(FamilyRegistry::new(clock.clone()).with_root_stores(
        Arc::clone(&shared) as Arc<dyn BlobStore>,
        Arc::clone(&arena),
    ));
    let collector = FamilyCollector::new(
        Arc::clone(&families),
        Arc::clone(&arena),
        clock.clone(),
        500,
        0.20,
    )
    .unwrap();

    let fam_a = families.try_create_family(None).unwrap();
    let fam_b = families.try_create_family(None).unwrap();
    let fam_a_store = arena.family_store(fam_a).unwrap();
    let fam_b_store = arena.family_store(fam_b).unwrap();

    // `d_a` lives ONLY in Family A's arena; `mid_shared` lives in shared_store and points to `d_a`.
    let shared_leaf = put_index_blob(&shared, vec![], b"arena-iso-shared-leaf");
    let d_a = put_index_blob(&fam_a_store, vec![shared_leaf], b"arena-iso-d-a");
    let s_a = put_index_blob(&fam_a_store, vec![d_a], b"arena-iso-s-a");
    let mid_shared = put_index_blob(&shared, vec![d_a], b"arena-iso-mid-shared");
    let s_a_via_shared = put_index_blob(&fam_a_store, vec![mid_shared], b"arena-iso-s-a-shared");

    // Register S_A -> D_A and S_A_via_shared -> mid_shared -> D_A in Family A with short TTL.
    families
        .register_leased_snapshot(s_a, Some(fam_a), 1_000, 128)
        .unwrap();
    families
        .register_leased_snapshot(s_a_via_shared, Some(fam_a), 1_000, 128)
        .unwrap();

    // While Family A's snapshots are live, register:
    // 1. S_B -> D_A in Family B (long TTL),
    // 2. S_B_via_shared -> mid_shared (whose transitive child is D_A) in Family B (long TTL),
    // 3. S_U -> D_A unscoped (long TTL), and
    // 4. Family C with BaseImage -> D_A.
    let s_b = put_index_blob(&fam_b_store, vec![d_a], b"arena-iso-s-b");
    let s_b_via_shared = put_index_blob(&fam_b_store, vec![mid_shared], b"arena-iso-s-b-shared");
    let s_u = put_index_blob(&shared, vec![d_a], b"arena-iso-s-u");
    let base_via_da = put_index_blob(&shared, vec![d_a], b"arena-iso-base-via-da");

    families
        .register_leased_snapshot(s_b, Some(fam_b), 60_000, 128)
        .unwrap();
    families
        .register_leased_snapshot(s_b_via_shared, Some(fam_b), 60_000, 128)
        .unwrap();
    families
        .register_leased_snapshot(s_u, None, 60_000, 0)
        .unwrap();
    let fam_c = families.try_create_family(Some(base_via_da)).unwrap();
    // Keep Family C alive across the purge so its `BaseImage` voucher stays live.
    let fam_c_keepalive = put_index_blob(&shared, vec![], b"arena-iso-fam-c-keepalive");
    families
        .register_leased_snapshot(fam_c_keepalive, Some(fam_c), 60_000, 0)
        .unwrap();

    // Expire Family A's snapshots and advance past FamilyCollector's grace period, while S_B,
    // S_B_via_shared, S_U, and Family C's BaseImage remain live.
    clock.advance(2_000);
    let report = collector.collect_direct().unwrap();
    assert_eq!(
        report.dead_families_purged, 1,
        "Family A must be purged once its own snapshots expire"
    );
    assert!(
        !arena.family_dir(fam_a).exists(),
        "Family A's arena (including D_A) must be deleted"
    );

    // S_B, S_B_via_shared, S_U, and base_via_da are still live in the registry, but none of them
    // may have cached entries masking the deleted D_A! Every new registration referencing them
    // must fail closed with BlobNotUploaded(d_a).
    let s_c1 = put_index_blob(&fam_b_store, vec![s_b], b"arena-iso-s-c1");
    assert!(matches!(
        families.register_leased_snapshot(s_c1, Some(fam_b), 10_000, 0),
        Err(RegistryError::BlobNotUploaded(id)) if id == d_a
    ));

    let s_c2 = put_index_blob(&fam_b_store, vec![s_b_via_shared], b"arena-iso-s-c2");
    assert!(matches!(
        families.register_leased_snapshot(s_c2, Some(fam_b), 10_000, 0),
        Err(RegistryError::BlobNotUploaded(id)) if id == d_a
    ));

    let s_c3 = put_index_blob(&shared, vec![s_u], b"arena-iso-s-c3");
    assert!(matches!(
        families.register_leased_snapshot(s_c3, None, 10_000, 0),
        Err(RegistryError::BlobNotUploaded(id)) if id == d_a
    ));

    let s_c4 = put_index_blob(&fam_b_store, vec![base_via_da], b"arena-iso-s-c4");
    assert!(matches!(
        families.register_leased_snapshot(s_c4, Some(fam_b), 10_000, 0),
        Err(RegistryError::BlobNotUploaded(id)) if id == d_a
    ));
}

/// Verifies that same-family arena delta snapshots (`S_A1 -> D_A`, `S_A2 -> D_A` both in Family A)
/// still short-circuit cleanly while `S_A1` is live, while cross-family registrations never skip
/// `D_A` and same-family registrations still catch a lapsed voucher (including mid-registration
/// TOCTOU lapse).
#[test]
fn verified_index_cache_short_circuits_same_family_arena_and_catches_lapse() {
    let tmp = TempDir::new("step13a-same-family-cache");
    let raw_shared = Arc::new(LocalDirStore::open(tmp.path().join("shared")).unwrap());
    let shared = Arc::new(CountingBlobStore::new(
        Arc::clone(&raw_shared) as Arc<dyn BlobStore>
    ));
    let arena = Arc::new(FamilyArenaStore::open(tmp.path().join("arena")).unwrap());
    let clock = Arc::new(SteppingClock {
        now: AtomicU64::new(10_000),
        step: AtomicU64::new(0),
    });
    let families = Arc::new(FamilyRegistry::new(clock.clone()).with_root_stores(
        Arc::clone(&shared) as Arc<dyn BlobStore>,
        Arc::clone(&arena),
    ));

    let fam_a = families.try_create_family(None).unwrap();
    let fam_b = families.try_create_family(None).unwrap();
    let fam_a_store = arena.family_store(fam_a).unwrap();
    let fam_b_store = arena.family_store(fam_b).unwrap();

    // Shared subtree: shared_mid -> shared_leaf (in shared_store).
    // Arena subtree: d_a -> d_leaf (both ONLY in Family A's arena).
    let shared_leaf = put_index_blob(&raw_shared, vec![], b"sf-shared-leaf");
    let shared_mid = put_index_blob(&raw_shared, vec![shared_leaf], b"sf-shared-mid");
    let d_leaf = put_index_blob(&fam_a_store, vec![], b"sf-d-leaf");
    let d_a = put_index_blob(&fam_a_store, vec![d_leaf], b"sf-d-a");
    let s_a1 = put_index_blob(&fam_a_store, vec![d_a, shared_mid], b"sf-s-a1");

    // Register S_A1 in Family A (expires at 11_000).
    families
        .register_leased_snapshot(s_a1, Some(fam_a), 1_000, 0)
        .unwrap();

    // Delete d_leaf from Family A's arena while S_A1 is live to prove:
    // 1) Same-family delta S_A2 -> [d_a, shared_mid] short-circuits at both d_a and shared_mid
    //    (0 shared index gets, does not descend into d_a).
    // 2) Cross-family S_B -> d_a does NOT skip d_a and immediately detects missing d_leaf!
    assert!(fam_a_store.delete(&d_leaf, None).unwrap());

    let s_a2 = put_index_blob(&fam_a_store, vec![d_a, shared_mid], b"sf-s-a2");
    shared.reset();
    families
        .register_leased_snapshot(s_a2, Some(fam_a), 500, 0)
        .unwrap();
    assert_eq!(
        shared.counts().1,
        1,
        "only s_a2 misses shared_store (1 get); shared_mid and d_a must both short-circuit"
    );

    let s_b = put_index_blob(&fam_b_store, vec![d_a], b"sf-s-b");
    assert!(matches!(
        families.register_leased_snapshot(s_b, Some(fam_b), 1_000, 0),
        Err(RegistryError::BlobNotUploaded(id)) if id == d_leaf
    ));

    // TOCTOU lapse: S_A1 expires at 11_000 (S_A2 expired at 10_500). At 10_999 S_A1 is live
    // (short-circuiting d_a during trace), then under write lock clock reads 11_001 (S_A1 lapsed!),
    // forcing an uncached retry that descends into d_a and refuses with BlobNotUploaded(d_leaf).
    let s_a3 = put_index_blob(&fam_a_store, vec![d_a], b"sf-s-a3");
    clock.set(10_999, 2);
    assert!(matches!(
        families.register_leased_snapshot(s_a3, Some(fam_a), 1_000, 0),
        Err(RegistryError::BlobNotUploaded(id)) if id == d_leaf
    ));
}

#[test]
fn unified_registries_persist_manifest_and_family_state_in_single_file() {
    let tmp = TempDir::new("unified-persist");
    let state_dir = tmp.path().join("state");
    let clock = Arc::new(ManualClock::new(100_000));
    let tpl_manifest = hash_index(b"unified-tpl-manifest");
    let base_img = hash_index(b"unified-base-img");
    let snap = hash_index(b"unified-snap");

    {
        let (reg, fam) = open_unified_registries(&state_dir, clock.clone()).unwrap();
        reg.register_template("app", tpl_manifest, 3).unwrap();
        let fid = fam.try_create_family(Some(base_img)).unwrap();
        fam.register_pinned_snapshot(snap, Some(fid), 4096).unwrap();

        assert!(state_dir.join(STATE_FILE_NAME).exists());
        assert!(!state_dir.join(FAMILY_STATE_FILE_NAME).exists());
    }

    {
        let (reg, fam) = open_unified_registries(&state_dir, clock).unwrap();
        let tpl = reg.get_template("app").expect("template survived reload");
        assert_eq!(tpl.current_manifest, tpl_manifest);
        assert_eq!(tpl.schema_epoch, 3);

        let lease = fam
            .get_snapshot_lease(&snap)
            .expect("family snapshot survived reload");
        assert!(lease.is_pinned());
        assert_eq!(lease.pin_count, 1);
        assert_eq!(lease.added_delta_bytes, 4096);
    }
}
