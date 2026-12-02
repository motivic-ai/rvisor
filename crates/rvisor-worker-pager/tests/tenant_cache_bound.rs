#![forbid(unsafe_code)]

use std::fs;
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Barrier};
use std::thread;

use rvisor_blob::{
    BlobClass, BlobId, BlobStore, DEFAULT_FETCH_UNIT, DEFAULT_LEAF_SIZE, LeafManifest, MemoryStore,
};
use rvisor_protocol::{JobId, PlacementEpoch};
use rvisor_worker_pager::{
    CacheAccountingMode, CacheConfig, PagerAdminClient, PagerBlobStore, PagerCache, PagerClient,
    PagerConfig, PagerDaemon, PagerError, run_pager_main,
};

const MIB: u64 = 1024 * 1024;
const UNIT: u64 = DEFAULT_FETCH_UNIT as u64;

struct UniqueTempDir(PathBuf);

impl UniqueTempDir {
    fn new(label: &str) -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let seq = SEQ.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "rvisor-pager-tenant-bound-{label}-{}-{seq}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).expect("create temp dir");
        Self(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for UniqueTempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn make_blob(store: &MemoryStore, seed: u8, len: usize) -> (BlobId, Vec<u8>) {
    let data: Vec<u8> = (0..len)
        .map(|i| seed.wrapping_add((i.wrapping_mul(31) ^ (i >> 8)) as u8))
        .collect();
    let (id, manifest) =
        LeafManifest::compute(BlobClass::Data, &data, DEFAULT_LEAF_SIZE).expect("compute manifest");
    store.put(&id, &data).expect("put blob");
    store
        .put_leaf_manifest(&id, &manifest)
        .expect("put manifest");
    (id, data)
}

fn read_at(file: &fs::File, offset: u64, len: usize) -> Vec<u8> {
    let mut buf = vec![0u8; len];
    file.read_exact_at(&mut buf, offset).expect("read_exact_at");
    buf
}

#[test]
fn warm_pool_dedup_charges_shared_blob_once_per_tenant() {
    let tmp = UniqueTempDir::new("warm-pool-dedup");
    let store = Arc::new(MemoryStore::new());
    let (blob, data) = make_blob(&store, 0x11, MIB as usize);

    let mut cfg = CacheConfig::new(tmp.path().join("cache"));
    cfg.fetch_unit_bytes = UNIT as usize;
    cfg.max_cache_bytes = 16 * MIB;
    cfg.max_job_bytes = Some(4 * MIB);
    cfg.max_tenant_bytes = Some(MIB + MIB / 2); // 1.5 MiB: fits 1 blob, rejects 2+
    cfg.boot_id_override = Some("boot-1".into());
    let cache = PagerCache::open(cfg, store).unwrap();

    let tenant_a = 100u64;
    let jobs: Vec<JobId> = (1..=4).map(|seq| JobId::new(1, seq)).collect();
    for &job in &jobs {
        cache.register_job_tenant(job, tenant_a);
    }

    let mut handles = Vec::new();
    for &job in &jobs {
        let resolved = cache.resolve(job, blob, 0, 4096).unwrap();
        assert_eq!(read_at(&resolved.file, 0, 4096), data[..4096]);
        handles.push(resolved);
    }

    assert_eq!(
        cache.tenant_bytes(tenant_a),
        MIB,
        "4 active jobs sharing the same (BlobId, gen) must be charged once (1 MiB), not 4 MiB"
    );
    assert_eq!(cache.active_tenants(), 1);
    assert_eq!(cache.stats().tenant_budget_rejections, 0);

    // Resolving another range of the same blob from the same jobs must not change charge.
    for &job in &jobs {
        let resolved = cache.resolve(job, blob, UNIT, 4096).unwrap();
        assert_eq!(
            read_at(&resolved.file, UNIT, 4096),
            data[UNIT as usize..UNIT as usize + 4096]
        );
    }
    assert_eq!(cache.tenant_bytes(tenant_a), MIB);

    drop(handles);
    for job in jobs {
        cache.release_job(job);
    }
    assert_eq!(cache.tenant_bytes(tenant_a), 0);
    assert_eq!(cache.active_tenants(), 0);
}

#[test]
fn distinct_blob_tenant_bound_enforced_without_starving_other_tenant() {
    let tmp = UniqueTempDir::new("distinct-bound");
    let store = Arc::new(MemoryStore::new());
    let (blob_a1, _) = make_blob(&store, 0x21, MIB as usize);
    let (blob_a2, _) = make_blob(&store, 0x22, MIB as usize);
    let (blob_a3, _) = make_blob(&store, 0x23, MIB as usize);
    let (blob_b1, data_b1) = make_blob(&store, 0x31, MIB as usize);
    let (blob_b2, data_b2) = make_blob(&store, 0x32, MIB as usize);

    let mut cfg = CacheConfig::new(tmp.path().join("cache"));
    cfg.fetch_unit_bytes = UNIT as usize;
    cfg.max_cache_bytes = 16 * MIB;
    cfg.max_job_bytes = Some(8 * MIB);
    cfg.max_tenant_bytes = Some(2 * MIB);
    cfg.boot_id_override = Some("boot-2".into());
    let cache = PagerCache::open(cfg, store).unwrap();

    let tenant_a = 10u64;
    let tenant_b = 20u64;
    let job_a = JobId::new(1, 1);
    let job_b = JobId::new(1, 2);
    cache.register_job_tenant(job_a, tenant_a);
    cache.register_job_tenant(job_b, tenant_b);

    let _ra1 = cache.resolve(job_a, blob_a1, 0, 4096).unwrap();
    let _ra2 = cache.resolve(job_a, blob_a2, 0, 4096).unwrap();
    assert_eq!(cache.tenant_bytes(tenant_a), 2 * MIB);

    // Third distinct 1 MiB blob for Tenant A exceeds 2 MiB tenant budget.
    let err = cache
        .resolve(job_a, blob_a3, 0, 4096)
        .expect_err("third distinct blob should exceed Tenant A budget");
    assert!(
        matches!(err, PagerError::QuotaExceeded(_)),
        "expected QuotaExceeded, got {err:?}"
    );
    assert_eq!(cache.tenant_bytes(tenant_a), 2 * MIB);
    assert_eq!(cache.stats().tenant_budget_rejections, 1);
    assert_eq!(cache.stats().quota_denials, 1);

    // Tenant B is completely unaffected and can resolve its own 2 MiB of distinct blobs.
    let rb1 = cache.resolve(job_b, blob_b1, 0, 4096).unwrap();
    let rb2 = cache.resolve(job_b, blob_b2, 0, 4096).unwrap();
    assert_eq!(read_at(&rb1.file, 0, 4096), data_b1[..4096]);
    assert_eq!(read_at(&rb2.file, 0, 4096), data_b2[..4096]);
    assert_eq!(cache.tenant_bytes(tenant_b), 2 * MIB);
    assert_eq!(cache.active_tenants(), 2);
}

#[test]
fn refcount_release_only_refunds_when_last_job_of_tenant_releases() {
    let tmp = UniqueTempDir::new("refcount-release");
    let store = Arc::new(MemoryStore::new());
    let (blob1, _) = make_blob(&store, 0x41, MIB as usize);
    let (blob2, data2) = make_blob(&store, 0x42, MIB as usize);

    let mut cfg = CacheConfig::new(tmp.path().join("cache"));
    cfg.fetch_unit_bytes = UNIT as usize;
    cfg.max_cache_bytes = 16 * MIB;
    cfg.max_job_bytes = Some(4 * MIB);
    cfg.max_tenant_bytes = Some(MIB);
    cfg.boot_id_override = Some("boot-3".into());
    let cache = PagerCache::open(cfg, store).unwrap();

    let tenant_a = 77u64;
    let job1 = JobId::new(1, 1);
    let job2 = JobId::new(1, 2);
    let job3 = JobId::new(1, 3);
    cache.register_job_tenant(job1, tenant_a);
    cache.register_job_tenant(job2, tenant_a);
    cache.register_job_tenant(job3, tenant_a);

    let r1 = cache.resolve(job1, blob1, 0, 4096).unwrap();
    let r2 = cache.resolve(job2, blob1, 0, 4096).unwrap();
    assert_eq!(cache.tenant_bytes(tenant_a), MIB);

    // Releasing job1 leaves job2 holding blob1: charge must stay at 1 MiB.
    drop(r1);
    cache.release_job(job1);
    assert_eq!(cache.tenant_bytes(tenant_a), MIB);
    assert!(matches!(
        cache.resolve(job3, blob2, 0, 4096),
        Err(PagerError::QuotaExceeded(_))
    ));

    // Releasing job2 drops refcount to 0: charge drops to 0 and blob2 is now admitted.
    drop(r2);
    cache.release_job(job2);
    assert_eq!(cache.tenant_bytes(tenant_a), 0);
    assert_eq!(cache.active_tenants(), 0);

    let r3 = cache.resolve(job3, blob2, 0, 4096).unwrap();
    assert_eq!(read_at(&r3.file, 0, 4096), data2[..4096]);
    assert_eq!(cache.tenant_bytes(tenant_a), MIB);
}

#[test]
fn evicted_generation_stays_charged_to_tenant_until_holding_job_releases() {
    let tmp = UniqueTempDir::new("evicted-gen-retention");
    let store = Arc::new(MemoryStore::new());
    let (blob1, _) = make_blob(&store, 0x51, MIB as usize);
    let (filler, _) = make_blob(&store, 0x52, MIB as usize);
    let (blob3, _) = make_blob(&store, 0x53, MIB as usize);

    let mut cfg = CacheConfig::new(tmp.path().join("cache"));
    cfg.fetch_unit_bytes = UNIT as usize;
    // Tight global cache budget (1 MiB) so resolving `filler` evicts unpinned `blob1`.
    cfg.max_cache_bytes = MIB;
    cfg.max_job_bytes = Some(4 * MIB);
    cfg.max_tenant_bytes = Some(2 * MIB);
    cfg.boot_id_override = Some("boot-4".into());
    let cache = PagerCache::open(cfg, store).unwrap();

    let tenant_a = 88u64;
    let tenant_other = 89u64;
    let job1 = JobId::new(1, 1);
    let job2 = JobId::new(1, 2);
    let job_evictor = JobId::new(1, 3);
    cache.register_job_tenant(job1, tenant_a);
    cache.register_job_tenant(job2, tenant_a);
    cache.register_job_tenant(job_evictor, tenant_other);

    // Job 1 resolves blob1 (full 1 MiB so global cache is at 1 MiB).
    let r1 = cache.resolve(job1, blob1, 0, MIB).unwrap();
    assert_eq!(cache.tenant_bytes(tenant_a), MIB);

    // Unpin and drop handle so LRU eviction can unlink blob1's old generation, while job1 is
    // still registered (not yet released via `release_job`).
    drop(r1);
    cache.unpin_blob(job1, blob1);
    let rf = cache.resolve(job_evictor, filler, 0, MIB).unwrap();
    assert!(
        !cache.contains_blob(&blob1),
        "blob1 old generation should be evicted by global LRU"
    );
    assert_eq!(
        cache.tenant_bytes(tenant_a),
        MIB,
        "Tenant A must stay charged for (blob1, old_gen) until job1 calls release_job"
    );
    drop(rf);
    cache.release_job(job_evictor);

    // Job 2 (Tenant A) resolves blob1 again -> new generation! Tenant A is charged for BOTH.
    let r2 = cache.resolve(job2, blob1, 0, MIB).unwrap();
    assert_eq!(cache.tenant_bytes(tenant_a), 2 * MIB);

    // A third blob now hits Tenant A's 2 MiB budget.
    assert!(matches!(
        cache.resolve(job2, blob3, 0, 4096),
        Err(PagerError::QuotaExceeded(_))
    ));

    // Releasing job1 refunds old_gen -> drops to 1 MiB (new_gen held by job2).
    cache.release_job(job1);
    assert_eq!(cache.tenant_bytes(tenant_a), MIB);

    // Releasing job2 refunds new_gen -> drops to 0.
    drop(r2);
    cache.release_job(job2);
    assert_eq!(cache.tenant_bytes(tenant_a), 0);
    assert_eq!(cache.active_tenants(), 0);
}

#[test]
fn sparse_present_units_accounting_and_concurrent_fault_dedup_and_restart_recovery() {
    let tmp = UniqueTempDir::new("sparse-present-units");
    let store = Arc::new(MemoryStore::new());
    // 16 MiB sparse blob (64 fetch units of 256 KiB).
    let (big_blob, big_data) = make_blob(&store, 0x61, (16 * MIB) as usize);
    let store: Arc<dyn PagerBlobStore> = store;

    // 1. Under default FullBlob mode, a 1 MiB tenant/job budget rejects the 16 MiB blob.
    {
        let mut full_cfg = CacheConfig::new(tmp.path().join("cache-full"));
        full_cfg.fetch_unit_bytes = UNIT as usize;
        full_cfg.max_cache_bytes = 32 * MIB;
        full_cfg.max_job_bytes = Some(MIB);
        full_cfg.max_tenant_bytes = Some(MIB);
        full_cfg.accounting_mode = CacheAccountingMode::FullBlob;
        full_cfg.boot_id_override = Some("boot-sparse".into());
        let full_cache = PagerCache::open(full_cfg, Arc::clone(&store)).unwrap();
        let job = JobId::new(1, 1);
        full_cache.register_job_tenant(job, 1);
        assert!(
            matches!(
                full_cache.resolve(job, big_blob, 0, 4096),
                Err(PagerError::QuotaExceeded(_))
            ),
            "FullBlob mode must reject 16 MiB blob under 1 MiB budget"
        );
    }

    // 2. Under PresentUnits mode, faulting 1-4 units (256 KiB - 1 MiB) fits inside 1 MiB!
    let sparse_dir = tmp.path().join("cache-sparse");
    {
        let mut cfg = CacheConfig::new(&sparse_dir);
        cfg.fetch_unit_bytes = UNIT as usize;
        cfg.max_cache_bytes = 32 * MIB;
        cfg.max_job_bytes = Some(MIB);
        cfg.max_tenant_bytes = Some(MIB);
        cfg.accounting_mode = CacheAccountingMode::PresentUnits;
        cfg.boot_id_override = Some("boot-sparse".into());
        let cache = Arc::new(PagerCache::open(cfg, Arc::clone(&store)).unwrap());

        let tenant_a = 500u64;
        let job1 = JobId::new(1, 10);
        let job2 = JobId::new(1, 11);
        cache.register_job_tenant(job1, tenant_a);
        cache.register_job_tenant(job2, tenant_a);

        // Fault unit 0 -> 256 KiB charged.
        let r0 = cache.resolve(job1, big_blob, 0, 4096).unwrap();
        assert_eq!(read_at(&r0.file, 0, 4096), big_data[..4096]);
        assert_eq!(cache.tenant_bytes(tenant_a), UNIT);
        assert_eq!(cache.job_charged_bytes(job1), UNIT);

        // Fault unit 1 -> 512 KiB charged.
        let r1 = cache.resolve(job1, big_blob, UNIT, 4096).unwrap();
        assert_eq!(
            read_at(&r1.file, UNIT, 4096),
            big_data[UNIT as usize..UNIT as usize + 4096]
        );
        assert_eq!(cache.tenant_bytes(tenant_a), 2 * UNIT);
        assert_eq!(cache.job_charged_bytes(job1), 2 * UNIT);

        // Concurrent fault of unit 2 by BOTH job1 and job2 of Tenant A: zero double-counting!
        let barrier = Arc::new(Barrier::new(2));
        let c1 = Arc::clone(&cache);
        let b1 = Arc::clone(&barrier);
        let t1 = thread::spawn(move || {
            b1.wait();
            c1.resolve(job1, big_blob, 2 * UNIT, 4096).unwrap()
        });
        let c2 = Arc::clone(&cache);
        let b2 = Arc::clone(&barrier);
        let t2 = thread::spawn(move || {
            b2.wait();
            c2.resolve(job2, big_blob, 2 * UNIT, 4096).unwrap()
        });
        let r2_a = t1.join().unwrap();
        let r2_b = t2.join().unwrap();
        assert_eq!(
            read_at(&r2_a.file, 2 * UNIT, 4096),
            big_data[(2 * UNIT) as usize..(2 * UNIT) as usize + 4096]
        );
        assert_eq!(
            read_at(&r2_b.file, 2 * UNIT, 4096),
            big_data[(2 * UNIT) as usize..(2 * UNIT) as usize + 4096]
        );
        assert_eq!(
            cache.tenant_bytes(tenant_a),
            3 * UNIT,
            "concurrent fault of unit 2 by two jobs of same tenant must not double-count"
        );

        // Fault unit 3 -> reaches exact 1 MiB budget (4 units).
        let _r3 = cache.resolve(job1, big_blob, 3 * UNIT, 4096).unwrap();
        assert_eq!(cache.tenant_bytes(tenant_a), 4 * UNIT);

        // Fault unit 4 -> would require 1.25 MiB > 1 MiB budget -> rejected!
        let err = cache
            .resolve(job1, big_blob, 4 * UNIT, 4096)
            .expect_err("5th unit must exceed 1 MiB budget");
        assert!(matches!(err, PagerError::QuotaExceeded(_)));
        assert_eq!(cache.tenant_bytes(tenant_a), 4 * UNIT);
        assert!(
            !cache.is_unit_present(&big_blob, 4),
            "rejected unit 4 must not have been materialized"
        );

        drop((r0, r1, r2_a, r2_b));
    }

    // 3. Restart recovery under PresentUnits preserves accurate sparse accounting!
    {
        let mut cfg = CacheConfig::new(&sparse_dir);
        cfg.fetch_unit_bytes = UNIT as usize;
        cfg.max_cache_bytes = 32 * MIB;
        cfg.max_job_bytes = Some(2 * MIB);
        cfg.max_tenant_bytes = Some(MIB + 2 * UNIT); // 1.5 MiB
        cfg.accounting_mode = CacheAccountingMode::PresentUnits;
        cfg.boot_id_override = Some("boot-sparse".into());
        let recovered = PagerCache::open(cfg, Arc::clone(&store)).unwrap();
        assert_eq!(recovered.stats().recovered_blobs, 1);
        assert_eq!(recovered.stats().recovered_units, 4);

        let tenant_a = 500u64;
        let job_after = JobId::new(2, 1);
        recovered.register_job_tenant(job_after, tenant_a);

        // Fast hit on recovered unit 0 charges 4 present units (1 MiB), NOT 16 MiB!
        let _rhit = recovered.resolve(job_after, big_blob, 0, 4096).unwrap();
        assert_eq!(recovered.tenant_bytes(tenant_a), 4 * UNIT);

        // Faulting unit 4 increments charge to 5 units (1.25 MiB <= 1.5 MiB).
        let _r4 = recovered
            .resolve(job_after, big_blob, 4 * UNIT, 4096)
            .unwrap();
        assert_eq!(recovered.tenant_bytes(tenant_a), 5 * UNIT);
    }
}

#[test]
fn pager_daemon_end_to_end_tenant_bound_and_admin_stats() {
    let tmp = UniqueTempDir::new("daemon-e2e");
    let store = Arc::new(MemoryStore::new());
    let (blob1, data1) = make_blob(&store, 0x71, MIB as usize);
    let (blob2, data2) = make_blob(&store, 0x72, MIB as usize);
    let (blob3, data3) = make_blob(&store, 0x73, MIB as usize);
    let (blob4, data4) = make_blob(&store, 0x74, MIB as usize);

    let mut cfg = PagerConfig::new(tmp.path().join("cache"));
    cfg.fetch_unit_bytes = UNIT as usize;
    cfg.max_cache_bytes = 16 * MIB;
    cfg.max_job_bytes = Some(8 * MIB);
    cfg.max_tenant_bytes = Some(2 * MIB);
    cfg.boot_id_override = Some("boot-daemon".into());

    let daemon = PagerDaemon::new(cfg, store).unwrap();
    let sock_path = daemon.bind_unix(tmp.path().join("pager.sock")).unwrap();
    let admin_path = daemon
        .bind_admin_unix(tmp.path().join("admin.sock"))
        .unwrap();

    let mut admin = PagerAdminClient::connect(&admin_path).unwrap();
    admin.ping().unwrap();

    let tenant_a = 1001u64;
    let tenant_b = 2002u64;
    let job_a1 = JobId::new(1, 1);
    let job_a2 = JobId::new(1, 2);
    let job_b1 = JobId::new(1, 3);
    let job_a3 = JobId::new(1, 4);

    admin
        .register_sandbox(job_a1, tenant_a, PlacementEpoch(1), &[])
        .unwrap();
    admin
        .register_sandbox(job_a2, tenant_a, PlacementEpoch(1), &[])
        .unwrap();
    admin
        .register_sandbox(job_b1, tenant_b, PlacementEpoch(1), &[])
        .unwrap();

    let mut client_a1 = PagerClient::connect_unix(job_a1, &sock_path).unwrap();
    let mut client_a2 = PagerClient::connect_unix(job_a2, &sock_path).unwrap();
    let mut client_b1 = PagerClient::connect_unix(job_b1, &sock_path).unwrap();

    // Shared-blob dedup: both Tenant A jobs resolve blob1 -> Tenant A charged 1 MiB once.
    let r_a1_b1 = client_a1.resolve_blob(blob1, 0, 4096).unwrap();
    let r_a2_b1 = client_a2.resolve_blob(blob1, 0, 4096).unwrap();
    assert_eq!(read_at(&r_a1_b1.file, 0, 4096), data1[..4096]);
    assert_eq!(read_at(&r_a2_b1.file, 0, 4096), data1[..4096]);
    assert_eq!(daemon.cache().tenant_bytes(tenant_a), MIB);

    // Tenant A resolves blob2 -> Tenant A reaches 2 MiB budget.
    let r_a1_b2 = client_a1.resolve_blob(blob2, 0, 4096).unwrap();
    assert_eq!(read_at(&r_a1_b2.file, 0, 4096), data2[..4096]);
    assert_eq!(daemon.cache().tenant_bytes(tenant_a), 2 * MIB);

    // Tenant A's second job tries blob3 -> rejected with QuotaExceeded!
    let err = client_a2
        .resolve_blob(blob3, 0, 4096)
        .expect_err("Tenant A should be rejected on 3rd distinct 1 MiB blob");
    assert!(matches!(err, PagerError::QuotaExceeded(_)));

    let stats = admin.cache_stats().unwrap();
    assert_eq!(stats.tenant_budget_rejections, 1);
    assert_eq!(stats.active_tenants, 1);

    // Tenant B is isolated and resolves blob3 + blob4 unhindered.
    let r_b1_b3 = client_b1.resolve_blob(blob3, 0, 4096).unwrap();
    let r_b1_b4 = client_b1.resolve_blob(blob4, 0, 4096).unwrap();
    assert_eq!(read_at(&r_b1_b3.file, 0, 4096), data3[..4096]);
    assert_eq!(read_at(&r_b1_b4.file, 0, 4096), data4[..4096]);
    assert_eq!(daemon.cache().tenant_bytes(tenant_b), 2 * MIB);
    assert_eq!(admin.cache_stats().unwrap().active_tenants, 2);

    // Disconnect and unregister Tenant A's jobs -> charge refunded to 0.
    drop((r_a1_b1, r_a1_b2, r_a2_b1, client_a1, client_a2));
    admin.unregister_sandbox(job_a1).unwrap();
    // job_a2 still holds blob1, so Tenant A stays at 1 MiB until job_a2 is unregistered.
    assert_eq!(daemon.cache().tenant_bytes(tenant_a), MIB);
    admin.unregister_sandbox(job_a2).unwrap();
    assert_eq!(daemon.cache().tenant_bytes(tenant_a), 0);
    assert_eq!(admin.cache_stats().unwrap().active_tenants, 1);

    // A fresh Tenant A job can now resolve blob3 cleanly!
    admin
        .register_sandbox(job_a3, tenant_a, PlacementEpoch(1), &[])
        .unwrap();
    let mut client_a3 = PagerClient::connect_unix(job_a3, &sock_path).unwrap();
    let r_a3_b3 = client_a3.resolve_blob(blob3, 0, 4096).unwrap();
    assert_eq!(read_at(&r_a3_b3.file, 0, 4096), data3[..4096]);
    assert_eq!(daemon.cache().tenant_bytes(tenant_a), MIB);

    drop((r_b1_b3, r_b1_b4, r_a3_b3, client_b1, client_a3, admin));
    daemon.shutdown();
}

#[test]
fn cli_flag_parsing_max_tenant_bytes_and_sparse_accounting() {
    let tmp = UniqueTempDir::new("cli-flags");
    let cache_dir = tmp.path().join("cache").display().to_string();

    // Valid flags: --max-tenant-bytes + --sparse-accounting.
    run_pager_main(&[
        "--cache-dir".into(),
        cache_dir.clone(),
        "--max-tenant-bytes".into(),
        (2 * MIB).to_string(),
        "--sparse-accounting".into(),
        "--exit-after-ms".into(),
        "10".into(),
    ])
    .expect("valid --max-tenant-bytes and --sparse-accounting flags should succeed");

    // Invalid: non-numeric value.
    let err = run_pager_main(&[
        "--cache-dir".into(),
        cache_dir.clone(),
        "--max-tenant-bytes".into(),
        "not-a-number".into(),
    ])
    .expect_err("non-numeric --max-tenant-bytes must fail");
    assert!(matches!(err, PagerError::InvalidConfig(_)));

    // Invalid: negative value.
    let err = run_pager_main(&[
        "--cache-dir".into(),
        cache_dir.clone(),
        "--max-tenant-bytes".into(),
        "-1024".into(),
    ])
    .expect_err("negative --max-tenant-bytes must fail");
    assert!(matches!(err, PagerError::InvalidConfig(_)));

    // Invalid: missing value.
    let err = run_pager_main(&["--cache-dir".into(), cache_dir, "--max-tenant-bytes".into()])
        .expect_err("missing --max-tenant-bytes value must fail");
    assert!(matches!(err, PagerError::InvalidConfig(_)));
}

#[test]
fn present_units_partial_tail_unit_caps_at_blob_size_without_overcharge() {
    let tmp = UniqueTempDir::new("present-units-partial-tail");
    let store = Arc::new(MemoryStore::new());
    let tail_len = 4096u64;
    let partial_blob_len = UNIT + tail_len;
    let (blob, data) = make_blob(&store, 0x81, partial_blob_len as usize);

    // Budget equals exact blob length (UNIT + 4096), strictly less than 2 * UNIT.
    let mut cfg = CacheConfig::new(tmp.path().join("cache"));
    cfg.fetch_unit_bytes = UNIT as usize;
    cfg.max_cache_bytes = 4 * MIB;
    cfg.max_job_bytes = Some(partial_blob_len);
    cfg.max_tenant_bytes = Some(partial_blob_len);
    cfg.accounting_mode = CacheAccountingMode::PresentUnits;
    cfg.boot_id_override = Some("boot-tail".into());
    let cache = PagerCache::open(cfg, store).unwrap();

    let tenant_a = 801u64;
    let job1 = JobId::new(1, 1);
    let job2 = JobId::new(1, 2);
    cache.register_job_tenant(job1, tenant_a);
    cache.register_job_tenant(job2, tenant_a);

    // Fault unit 0 -> charged UNIT (256 KiB).
    let r0 = cache.resolve(job1, blob, 0, 4096).unwrap();
    assert_eq!(read_at(&r0.file, 0, 4096), data[..4096]);
    assert_eq!(cache.job_charged_bytes(job1), UNIT);
    assert_eq!(cache.tenant_bytes(tenant_a), UNIT);

    // Fault partial tail unit 1 -> capped at partial_blob_len (UNIT + 4096), NOT 2 * UNIT.
    let r1 = cache.resolve(job1, blob, UNIT, tail_len).unwrap();
    assert_eq!(
        read_at(&r1.file, UNIT, tail_len as usize),
        data[UNIT as usize..partial_blob_len as usize]
    );
    assert_eq!(cache.job_charged_bytes(job1), partial_blob_len);
    assert_eq!(cache.tenant_bytes(tenant_a), partial_blob_len);

    // Second job of the same tenant hitting the full blob must not overcharge.
    let r2 = cache.resolve(job2, blob, 0, partial_blob_len).unwrap();
    assert_eq!(read_at(&r2.file, 0, partial_blob_len as usize), data);
    assert_eq!(cache.job_charged_bytes(job2), partial_blob_len);
    assert_eq!(cache.tenant_bytes(tenant_a), partial_blob_len);

    drop((r0, r1, r2));
    cache.release_job(job1);
    assert_eq!(cache.tenant_bytes(tenant_a), partial_blob_len);
    cache.release_job(job2);
    assert_eq!(cache.tenant_bytes(tenant_a), 0);
    assert_eq!(cache.active_tenants(), 0);
}

#[test]
fn late_register_job_tenant_preserves_shared_refcount_and_exact_costs() {
    let tmp = UniqueTempDir::new("late-register-tenant");
    let store = Arc::new(MemoryStore::new());
    let shared_len = MIB;
    // Non-unit-aligned length so `total_len != file_charge(total_len, UNIT)`.
    let detached_len = UNIT + 4096;
    let (blob_shared, _) = make_blob(&store, 0x91, shared_len as usize);
    let (blob_detached, _) = make_blob(&store, 0x92, detached_len as usize);
    let (filler, _) = make_blob(&store, 0x93, (2 * MIB) as usize);

    let mut cfg = CacheConfig::new(tmp.path().join("cache"));
    cfg.fetch_unit_bytes = UNIT as usize;
    // 2 MiB cache so resolving `filler` evicts unpinned `blob_detached`.
    cfg.max_cache_bytes = 2 * MIB;
    cfg.max_job_bytes = Some(8 * MIB);
    cfg.max_tenant_bytes = Some(8 * MIB);
    cfg.accounting_mode = CacheAccountingMode::FullBlob;
    cfg.boot_id_override = Some("boot-late-reg".into());
    let cache = PagerCache::open(cfg, store).unwrap();

    let tenant_a = 901u64;
    let job1 = JobId::new(1, 1);
    let job2_late = JobId::new(1, 2);
    let job_evictor = JobId::new(1, 3);

    // Job 1 is registered to Tenant A and resolves `blob_shared`.
    cache.register_job_tenant(job1, tenant_a);
    let r1 = cache.resolve(job1, blob_shared, 0, 4096).unwrap();
    assert_eq!(cache.tenant_bytes(tenant_a), shared_len);

    // Job 2 resolves `blob_shared` and `blob_detached` BEFORE calling `register_job_tenant`.
    let r2_shared = cache.resolve(job2_late, blob_shared, 0, 4096).unwrap();
    let r2_detached = cache.resolve(job2_late, blob_detached, 0, 4096).unwrap();
    assert_eq!(cache.tenant_bytes(tenant_a), shared_len);

    // Unpin and evict `blob_detached` while `job2_late` is still active and unregistered.
    drop(r2_detached);
    cache.unpin_blob(job2_late, blob_detached);
    let rf = cache.resolve(job_evictor, filler, 0, 2 * MIB).unwrap();
    assert!(
        !cache.contains_blob(&blob_detached),
        "blob_detached should be evicted before late registration"
    );
    drop(rf);
    cache.release_job(job_evictor);

    // Late-register `job2_late` to Tenant A: acquires refs for both `blob_shared` (deduped)
    // and detached `blob_detached` (exact `total_len`, NOT `file_charge`).
    cache.register_job_tenant(job2_late, tenant_a);
    assert_eq!(
        cache.tenant_bytes(tenant_a),
        shared_len + detached_len,
        "late registration must account detached blob at exact total_len and dedup shared blob"
    );

    // Releasing `job2_late` must refund ONLY `blob_detached` and keep `blob_shared` charged
    // for still-active `job1` (no refcount undercount!).
    drop(r2_shared);
    cache.release_job(job2_late);
    assert_eq!(
        cache.tenant_bytes(tenant_a),
        shared_len,
        "releasing late-registered job2 must not prematurely drop job1's shared tenant charge"
    );

    drop(r1);
    cache.release_job(job1);
    assert_eq!(cache.tenant_bytes(tenant_a), 0);
    assert_eq!(cache.active_tenants(), 0);
}

#[test]
fn migrate_job_tenant_transfers_exact_bytes_across_modes_and_detached_gens() {
    // 1. FullBlob mode with both a live blob and a detached non-unit-aligned blob.
    {
        let tmp = UniqueTempDir::new("migrate-fullblob");
        let store = Arc::new(MemoryStore::new());
        let detached_len = UNIT + 4096;
        let live_len = MIB;
        let (blob_detached, _) = make_blob(&store, 0xa1, detached_len as usize);
        let (blob_live, _) = make_blob(&store, 0xa2, live_len as usize);
        let (filler, _) = make_blob(&store, 0xa3, (2 * MIB) as usize);

        let mut cfg = CacheConfig::new(tmp.path().join("cache"));
        cfg.fetch_unit_bytes = UNIT as usize;
        cfg.max_cache_bytes = 2 * MIB;
        cfg.max_job_bytes = Some(8 * MIB);
        cfg.max_tenant_bytes = Some(8 * MIB);
        cfg.accounting_mode = CacheAccountingMode::FullBlob;
        cfg.boot_id_override = Some("boot-mig-full".into());
        let cache = PagerCache::open(cfg, store).unwrap();

        let tenant_a = 1001u64;
        let tenant_b = 1002u64;
        let job1 = JobId::new(1, 1);
        let job_evictor = JobId::new(1, 2);
        cache.register_job_tenant(job1, tenant_a);

        // Resolve `blob_detached`, then unpin & evict it so it becomes a detached generation.
        let rd = cache.resolve(job1, blob_detached, 0, detached_len).unwrap();
        drop(rd);
        cache.unpin_blob(job1, blob_detached);
        let rf = cache.resolve(job_evictor, filler, 0, 2 * MIB).unwrap();
        assert!(!cache.contains_blob(&blob_detached));
        drop(rf);
        cache.release_job(job_evictor);

        // Also resolve a live blob.
        let rl = cache.resolve(job1, blob_live, 0, 4096).unwrap();
        assert_eq!(cache.tenant_bytes(tenant_a), detached_len + live_len);

        // Migrate job1 from Tenant A -> Tenant B: exact byte transfer with zero drift.
        cache.register_job_tenant(job1, tenant_b);
        assert_eq!(cache.tenant_bytes(tenant_a), 0);
        assert_eq!(cache.tenant_bytes(tenant_b), detached_len + live_len);
        assert_eq!(cache.active_tenants(), 1);

        drop(rl);
        cache.release_job(job1);
        assert_eq!(cache.tenant_bytes(tenant_b), 0);
        assert_eq!(cache.active_tenants(), 0);
    }

    // 2. PresentUnits mode with both a sparsely faulted live blob and a detached sparse blob.
    {
        let tmp = UniqueTempDir::new("migrate-present-units");
        let store = Arc::new(MemoryStore::new());
        let (blob_detached, _) = make_blob(&store, 0xb1, (2 * MIB) as usize);
        let (blob_live, _) = make_blob(&store, 0xb2, (4 * MIB) as usize);
        let (filler, _) = make_blob(&store, 0xb3, MIB as usize);

        let mut cfg = CacheConfig::new(tmp.path().join("cache"));
        cfg.fetch_unit_bytes = UNIT as usize;
        cfg.max_cache_bytes = MIB;
        cfg.max_job_bytes = Some(8 * MIB);
        cfg.max_tenant_bytes = Some(8 * MIB);
        cfg.accounting_mode = CacheAccountingMode::PresentUnits;
        cfg.boot_id_override = Some("boot-mig-sparse".into());
        let cache = PagerCache::open(cfg, store).unwrap();

        let tenant_a = 2001u64;
        let tenant_b = 2002u64;
        let job1 = JobId::new(1, 1);
        let job_evictor = JobId::new(1, 2);
        cache.register_job_tenant(job1, tenant_a);

        // Fault 1 unit (256 KiB) of `blob_detached`, then unpin & evict it.
        let rd = cache.resolve(job1, blob_detached, 0, 4096).unwrap();
        assert_eq!(cache.tenant_bytes(tenant_a), UNIT);
        drop(rd);
        cache.unpin_blob(job1, blob_detached);
        let rf = cache.resolve(job_evictor, filler, 0, MIB).unwrap();
        assert!(!cache.contains_blob(&blob_detached));
        drop(rf);
        cache.release_job(job_evictor);

        // Fault 1 unit (256 KiB) of `blob_live` (4 MiB total).
        let rl = cache.resolve(job1, blob_live, 0, 4096).unwrap();
        assert_eq!(cache.tenant_bytes(tenant_a), 2 * UNIT);

        // Migrate job1 from Tenant A -> Tenant B: must transfer 2 * UNIT, NOT 6 MiB!
        cache.register_job_tenant(job1, tenant_b);
        assert_eq!(cache.tenant_bytes(tenant_a), 0);
        assert_eq!(cache.tenant_bytes(tenant_b), 2 * UNIT);
        assert_eq!(cache.active_tenants(), 1);

        drop(rl);
        cache.release_job(job1);
        assert_eq!(cache.tenant_bytes(tenant_b), 0);
        assert_eq!(cache.active_tenants(), 0);
    }
}
