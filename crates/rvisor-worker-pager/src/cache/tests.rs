use std::fs::{self, File};
#[cfg(unix)]
use std::os::unix::fs::{FileExt, MetadataExt};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use rvisor_blob::{
    BlobClass, BlobId, BlobStore, DEFAULT_FILL_UNIT, DEFAULT_LEAF_SIZE, LeafManifest,
    LocalDirStore, MemoryStore,
};
use rvisor_protocol::JobId;

use crate::error::PagerError;
use crate::presence::PresenceRecord;

use super::inflight::quarantine;
use super::resolve::Step;
use super::*;

const UNIT: u64 = JOB_CHARGE_UNIT;

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let seq = SEQ.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "rvisor-pager-cache-{label}-{}-{seq}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).unwrap();
        Self(path)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn cache_with_blob(dir: &TempDir, units: u64) -> (PagerCache, BlobId, Vec<u8>) {
    let data: Vec<u8> = (0..units * UNIT)
        .map(|i| (i * 7 + i / 4093) as u8)
        .collect();
    let (blob, manifest) =
        LeafManifest::compute(BlobClass::Data, &data, DEFAULT_LEAF_SIZE).unwrap();
    let store = MemoryStore::new();
    store.put(&blob, &data).unwrap();
    store.put_leaf_manifest(&blob, &manifest).unwrap();
    let mut cfg = CacheConfig::new(dir.0.join("cache"));
    cfg.fetch_unit_bytes = UNIT as usize;
    cfg.boot_id_override = Some("boot".into());
    (PagerCache::open(cfg, Arc::new(store)).unwrap(), blob, data)
}

fn on_step(cache: &PagerCache, hook: impl FnMut(Step) + Send + 'static) {
    *cache.step_hook.lock().unwrap() = Some(Box::new(hook));
}

/// A hook that quarantines `blob` at `at`, at most `times` times.
fn quarantine_at(cache: &PagerCache, blob: BlobId, at: Step, mut times: usize) {
    let (state, manifests) = (Arc::clone(&cache.state), cache.manifests_dir.clone());
    on_step(cache, move |step| {
        if step == at && times > 0 {
            times -= 1;
            quarantine(&state, &manifests, &blob);
        }
    });
}

fn read(file: &File, offset: u64, len: u64) -> Vec<u8> {
    let mut buf = vec![0; len as usize];
    file.read_exact_at(&mut buf, offset).unwrap();
    buf
}

#[test]
fn a_unit_written_into_a_quarantined_file_is_written_again() {
    let dir = TempDir::new("quarantine");
    let (cache, blob, data) = cache_with_blob(&dir, 2);
    let job = JobId::new(1, 1);
    drop(cache.resolve(job, blob, 0, 4096).unwrap());

    // Unit 1 goes into the file that is quarantined before the unit is recorded.
    quarantine_at(&cache, blob, Step::Written, 1);
    let second = cache.resolve(job, blob, UNIT, 4096);
    let whole = cache.resolve(job, blob, 0, 2 * UNIT).unwrap();
    assert!(
        read(&whole.file, 0, 2 * UNIT) == data,
        "a unit reads as a hole"
    );
    assert_eq!(
        read(&second.unwrap().file, UNIT, UNIT),
        data[UNIT as usize..]
    );
}

#[test]
fn a_file_replaced_under_a_resolve_is_resolved_again_a_bounded_number_of_times() {
    let dir = TempDir::new("replaced");
    let (cache, blob, data) = cache_with_blob(&dir, 1);
    let job = JobId::new(1, 2);
    drop(cache.resolve(job, blob, 0, 4096).unwrap());

    quarantine_at(&cache, blob, Step::Opened, 1);
    let resolved = cache.resolve(job, blob, 0, 4096).unwrap();
    assert_eq!(read(&resolved.file, 0, UNIT), data);
    let path = cache.blob_file_path(&blob).unwrap();
    assert_eq!(
        resolved.file.metadata().unwrap().ino(),
        fs::metadata(path).unwrap().ino()
    );

    // Replaced every time it is opened, the file is given up on rather than chased for ever.
    quarantine_at(&cache, blob, Step::Opened, usize::MAX);
    assert!(cache.resolve(job, blob, 0, 4096).is_err());
}

#[test]
fn a_file_replaced_after_its_units_were_seen_present_is_filled_again() {
    let dir = TempDir::new("replaced-present");
    let (cache, blob, data) = cache_with_blob(&dir, 2);
    let cache = Arc::new(cache);
    let (job, other) = (JobId::new(1, 6), JobId::new(1, 7));

    // Once this resolve has seen unit 1 present, the file is quarantined and another job's
    // resolve makes a new one that holds unit 0 only.
    let (inner, mut once) = (Arc::clone(&cache), true);
    on_step(&cache, move |step| {
        if step == Step::Present && std::mem::take(&mut once) {
            quarantine(&inner.state, &inner.manifests_dir, &blob);
            drop(inner.resolve(other, blob, 0, 4096).unwrap());
        }
    });
    let resolved = cache.resolve(job, blob, UNIT, 4096).unwrap();
    *cache.step_hook.lock().unwrap() = None;
    assert_eq!(
        (resolved.present_offset, resolved.present_len),
        (UNIT, UNIT)
    );
    let mut unit = vec![0; UNIT as usize];
    resolved.file.read_exact_at(&mut unit, UNIT).unwrap();
    assert!(unit == data[UNIT as usize..], "a unit reads as a hole");
}

#[test]
fn detach_leased_file_with_none_does_not_evict_committed_entry() {
    let dir = TempDir::new("detach-none");
    let (cache, blob, _) = cache_with_blob(&dir, 1);
    let job = JobId::new(1, 3);
    let first = cache.resolve(job, blob, 0, 4096).unwrap();
    let ino = first.file.metadata().unwrap().ino();

    // A stale caller that observed `expected_gen = None` must not evict or unlink a
    // newly committed entry.
    cache.detach_leased_file(&blob, None);
    assert!(cache.contains_blob(&blob));
    let path = cache.blob_file_path(&blob).unwrap();
    assert_eq!(fs::metadata(path).unwrap().ino(), ino);
    let second = cache.resolve(job, blob, 0, 4096).unwrap();
    assert_eq!(second.file.metadata().unwrap().ino(), ino);
}

#[test]
fn an_empty_request_at_the_end_of_a_blob_resolves_its_last_unit() {
    let dir = TempDir::new("empty-at-end");
    let (cache, blob, data) = cache_with_blob(&dir, 2);
    let job = JobId::new(1, 8);
    // Cold, then warm.
    for _ in 0..2 {
        let resolved = cache.resolve(job, blob, 2 * UNIT, 0).unwrap();
        assert_eq!(
            (
                resolved.present_offset,
                resolved.present_len,
                resolved.total_len
            ),
            (UNIT, UNIT, 2 * UNIT)
        );
        assert_eq!(read(&resolved.file, UNIT, UNIT), data[UNIT as usize..]);
    }
    assert!(matches!(
        cache.resolve(job, blob, 2 * UNIT + 1, 0),
        Err(PagerError::OutOfBounds { .. })
    ));

    // The presence question names the same unit: there with unit 1, not there without it.
    let present = cache
        .query_present(job, blob, 2 * UNIT, 0)
        .unwrap()
        .unwrap();
    assert_eq!((present.present_offset, present.present_len), (UNIT, UNIT));
    let other_dir = TempDir::new("empty-at-end-unit-0");
    let (other, blob, _) = cache_with_blob(&other_dir, 2);
    drop(other.resolve(job, blob, 0, 4096).unwrap());
    assert!(
        other
            .query_present(job, blob, 2 * UNIT, 0)
            .unwrap()
            .is_none()
    );
}

#[test]
fn mid_resolve_quarantine_charges_job_once() {
    let dir = TempDir::new("quarantine-charge");
    let (cache, blob, _) = cache_with_blob(&dir, 2);
    let seeder = JobId::new(1, 4);
    let victim = JobId::new(1, 5);
    drop(cache.resolve(seeder, blob, 0, 4096).unwrap());

    // Quarantine happens mid-`resolve_slow` after writing unit 1, forcing a retry onto a
    // fresh inode. Subsequent resolves of the same blob by `victim` must charge once total.
    quarantine_at(&cache, blob, Step::Written, 1);
    let first = cache.resolve(victim, blob, UNIT, 4096).unwrap();
    let second = cache.resolve(victim, blob, 0, 4096).unwrap();
    assert_eq!(
        first.file.metadata().unwrap().ino(),
        second.file.metadata().unwrap().ino()
    );
    assert_eq!(
        cache.job_charged_bytes(victim),
        file_charge(2 * UNIT, UNIT),
        "mid-resolve detach/quarantine must not double-charge on subsequent resolves"
    );
}

#[test]
fn unlinked_fd_retains_tenant_charge_across_detach_until_release_job() {
    let dir = TempDir::new("tenant-unlinked-fd");
    let data: Vec<u8> = (0..4 * UNIT).map(|i| (i * 13 + 5) as u8).collect();
    let (blob, manifest) =
        LeafManifest::compute(BlobClass::Data, &data, DEFAULT_LEAF_SIZE).unwrap();
    let store = MemoryStore::new();
    store.put(&blob, &data).unwrap();
    store.put_leaf_manifest(&blob, &manifest).unwrap();

    let mut cfg = CacheConfig::new(dir.0.join("cache"));
    cfg.boot_id_override = Some("boot".into());
    cfg.max_tenant_bytes = Some(8 * UNIT);
    let cache = PagerCache::open(cfg, Arc::new(store)).unwrap();

    let tenant_a = 42u64;
    let job1 = JobId::new(1, 10);
    let job2 = JobId::new(1, 11);
    cache.register_job_tenant(job1, tenant_a);
    cache.register_job_tenant(job2, tenant_a);

    let r1 = cache.resolve(job1, blob, 0, UNIT).unwrap();
    let old_ino = r1.file.metadata().unwrap().ino();
    let old_gen = cache.state.lock().unwrap().entries[&blob].generation;
    assert_eq!(cache.tenant_bytes(tenant_a), 4 * UNIT);

    // Detach the live file while job1 still holds its open unlinked FD `r1.file`.
    cache.detach_leased_file(&blob, Some(old_gen));
    assert!(!cache.contains_blob(&blob));
    assert_eq!(
        cache.tenant_bytes(tenant_a),
        4 * UNIT,
        "tenant charge for unlinked generation must remain until job1 releases"
    );
    assert_eq!(read(&r1.file, 0, UNIT), data[..UNIT as usize]);

    // Job 2 fetches a fresh generation of the same BlobId: tenant A is charged for both.
    let r2 = cache.resolve(job2, blob, 0, UNIT).unwrap();
    assert_ne!(r2.file.metadata().unwrap().ino(), old_ino);
    assert_eq!(cache.tenant_bytes(tenant_a), 8 * UNIT);

    // Releasing job1 refunds only old_gen; new_gen stays charged for job2.
    drop(r1);
    cache.release_job(job1);
    assert_eq!(cache.tenant_bytes(tenant_a), 4 * UNIT);

    drop(r2);
    cache.release_job(job2);
    assert_eq!(cache.tenant_bytes(tenant_a), 0);
    assert_eq!(cache.active_tenants(), 0);
}

fn whole_get_store(dir: &TempDir) -> (Arc<LocalDirStore>, CacheConfig) {
    let store = LocalDirStore::open(dir.0.join("store")).unwrap();
    let mut config = CacheConfig::new(dir.0.join("cache"));
    config.fetch_unit_bytes = UNIT as usize;
    config.max_job_bytes = Some(u64::MAX);
    (Arc::new(store), config)
}

fn put_raw(store: &LocalDirStore, units: u64, byte: u8) -> BlobId {
    let data = vec![byte; (units * UNIT) as usize];
    let (id, _) = LeafManifest::compute(BlobClass::Data, &data, DEFAULT_LEAF_SIZE).unwrap();
    store.put(&id, &data).unwrap();
    id
}

#[test]
fn published_metadata_shares_whole_get_until_resolves_return() {
    let dir = TempDir::new("whole-lifetime");
    let (store, config) = whole_get_store(&dir);
    let id = put_raw(&store, 3, 19);
    let cache = Arc::new(PagerCache::open(config, store).unwrap());
    let job = JobId::new(2, 1);
    let inner = Arc::downgrade(&cache);
    on_step(&cache, move |step| {
        if step == Step::Present {
            let cache = inner.upgrade().unwrap();
            let second = cache.resolve(job, id, UNIT, 4).unwrap();
            assert_eq!(read(&second.file, UNIT, 4), [19; 4]);
            assert_eq!(cache.stats().upstream_fetches, 0);
        }
    });
    let first = cache.resolve(job, id, 0, 4).unwrap();
    *cache.step_hook.lock().unwrap() = None;
    assert_eq!(read(&first.file, 0, 4), [19; 4]);
    assert!(cache.is_unit_present(&id, 1));

    let last = cache.resolve(job, id, 2 * UNIT, 4).unwrap();
    assert_eq!(read(&last.file, 2 * UNIT, 4), [19; 4]);
    assert_eq!(cache.stats().upstream_fetches, 1);
    assert_eq!(cache.stats().upstream_bytes_fetched, UNIT);
}

#[test]
fn partial_whole_get_prefetch_leaves_other_units_unchargeable() {
    for limit in [UNIT, file_charge(UNIT, UNIT), file_charge(3 * UNIT, UNIT)] {
        let dir = TempDir::new("whole-query");
        let (store, mut config) = whole_get_store(&dir);
        config.max_job_bytes = Some(limit);
        let id = put_raw(&store, 3, 19);
        let other = put_raw(&store, 1, 23);
        let cache = PagerCache::open(config, store).unwrap();
        let job = JobId::new(2, 1);
        cache.register_job_tenant(job, 9);
        cache.prefetch_range(id, UNIT, 4096).unwrap();
        assert!(cache.query_present(job, id, 0, 4096).unwrap().is_none());
        assert_eq!(cache.job_charged_bytes(job), 0);
        assert_eq!(cache.tenant_bytes(9), 0);
        if limit >= file_charge(UNIT, UNIT) {
            let result = cache.resolve(job, other, 0, 4096).unwrap();
            assert_eq!(read(&result.file, 0, 4096), vec![23; 4096]);
            assert_eq!(cache.job_charged_bytes(job), file_charge(UNIT, UNIT));
        }
    }
}

#[test]
fn partial_whole_get_leaves_room_for_another_jobs_reopen() {
    let dir = TempDir::new("whole-reopen");
    let (store, mut config) = whole_get_store(&dir);
    config.max_cache_bytes = 3 * UNIT;
    config.max_job_bytes = Some(794_624);
    let id = put_raw(&store, 3, 19);
    let data = vec![23; (2 * UNIT) as usize];
    let (other, manifest) =
        LeafManifest::compute(BlobClass::Data, &data, DEFAULT_LEAF_SIZE).unwrap();
    store.put(&other, &data).unwrap();
    store.put_leaf_manifest_sidecar(&other, &manifest).unwrap();
    let cache = PagerCache::open(config, store).unwrap();
    let (a, b) = (JobId::new(2, 1), JobId::new(2, 2));
    let held = cache.resolve(a, id, 0, 4096).unwrap();
    drop(cache.resolve(b, other, 0, 4096).unwrap());
    cache.unpin_blob(b, other);
    let reopened = cache.resolve(b, other, 0, 4096).unwrap();
    assert_eq!(cache.stats().evictions, 0);
    assert_eq!(cache.job_charged_bytes(b), 532_480);
    assert_eq!(read(&reopened.file, 0, 4096), data[..4096]);
    assert_eq!(read(&held.file, 0, 4096), vec![19; 4096]);
}

#[test]
fn partial_whole_get_accounts_and_records_one_unit() {
    let dir = TempDir::new("whole-one-record");
    let (store, mut config) = whole_get_store(&dir);
    config.max_cache_bytes = 3 * UNIT;
    let id = put_raw(&store, 3, 19);
    let cache = PagerCache::open(config, store).unwrap();
    let result = cache.resolve(JobId::new(2, 1), id, 0, 4096).unwrap();
    assert_eq!(read(&result.file, 0, 4096), vec![19; 4096]);
    assert_eq!(cache.stats().accounted_bytes, 262_144);
    let bytes = fs::read(cache.presence_file_path(&id).unwrap()).unwrap();
    let record = PresenceRecord::decode(&bytes).unwrap();
    assert_eq!(record.unit_count, 3);
    assert_eq!(record.present_unit_count(), 1);
    assert!(record.is_present(0));
}

#[test]
fn whole_get_prefetched_unit_fits_the_job_limit() {
    let dir = TempDir::new("whole-prefetch");
    let (store, mut config) = whole_get_store(&dir);
    let id = put_raw(&store, 3, 19);
    config.accounting_mode = CacheAccountingMode::PresentUnits;
    config.max_job_bytes = Some(UNIT);
    let cache = PagerCache::open(config, store).unwrap();
    let job = JobId::new(2, 1);
    cache.prefetch_range(id, UNIT + 7, 4).unwrap();
    assert_eq!(cache.job_charged_bytes(job), 0);
    let result = cache.resolve(job, id, UNIT + 7, 4).unwrap();
    assert_eq!(read(&result.file, UNIT + 7, 4), [19; 4]);
    assert_eq!(cache.job_charged_bytes(job), UNIT);
    assert!(!cache.is_unit_present(&id, 0));
    assert!(!cache.is_unit_present(&id, 2));
    assert_eq!(cache.stats().upstream_fetches, 0);
}

#[test]
fn whole_get_fits_beside_a_late_charge_to_the_same_job() {
    let dir = TempDir::new("whole-late-job");
    let (store, mut config) = whole_get_store(&dir);
    let id = put_raw(&store, 3, 19);
    let other = put_raw(&store, 2, 23);
    config.accounting_mode = CacheAccountingMode::PresentUnits;
    config.max_job_bytes = Some(3 * UNIT);
    let cache = Arc::new(PagerCache::open(config, store).unwrap());
    let job = JobId::new(2, 1);
    let inner = Arc::downgrade(&cache);
    on_step(&cache, move |step| {
        if step == Step::Present {
            let cache = inner.upgrade().unwrap();
            drop(cache.resolve(job, other, 0, 2 * UNIT).unwrap());
            assert_eq!(cache.job_charged_bytes(job), 2 * UNIT);
        }
    });
    let result = cache.resolve(job, id, UNIT, 4).unwrap();
    assert_eq!(read(&result.file, UNIT, 4), [19; 4]);
    assert_eq!(cache.job_charged_bytes(job), 3 * UNIT);
    assert!(cache.is_pinned(&id) && cache.is_pinned(&other));
}

#[test]
fn whole_get_evicts_between_requested_unit_writes() {
    let dir = TempDir::new("whole-unit-eviction");
    let (store, mut config) = whole_get_store(&dir);
    let id = put_raw(&store, 3, 19);
    let victim = put_raw(&store, 2, 23);
    config.max_cache_bytes = 2 * UNIT;
    let cache = PagerCache::open(config, store).unwrap();
    cache.prefetch_range(victim, 0, 2 * UNIT).unwrap();
    let victim_path = cache.blob_file_path(&victim).unwrap();
    let writes = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&writes);
    on_step(&cache, move |step| {
        if step == Step::Written {
            seen.lock().unwrap().push(victim_path.exists());
        }
    });
    let result = cache.resolve(JobId::new(2, 1), id, UNIT, 2 * UNIT).unwrap();
    assert_eq!(*writes.lock().unwrap(), [true, false]);
    assert!(read(&result.file, UNIT, 2 * UNIT) == vec![19; (2 * UNIT) as usize]);
    assert!(!cache.is_unit_present(&id, 0));
    assert_eq!(cache.stats().evictions, 1);
    assert_eq!(cache.stats().upstream_fetches, 0);
}

#[test]
fn whole_get_reuses_a_held_inode_without_a_presence_record() {
    let dir = TempDir::new("whole-held");
    let (store, config) = whole_get_store(&dir);
    let id = put_raw(&store, 3, 19);
    let cache = PagerCache::open(config.clone(), store.clone()).unwrap();
    let path = cache.blob_file_path(&id).unwrap();
    let held = File::create_new(&path).unwrap();
    held.try_lock_shared().unwrap();
    drop(cache);
    let cache = PagerCache::open(config, store).unwrap();
    assert!(!cache.presence_file_path(&id).unwrap().exists());
    let result = cache.resolve(JobId::new(2, 1), id, UNIT, 4).unwrap();
    let ino = held.metadata().unwrap().ino();
    assert_eq!(result.file.metadata().unwrap().ino(), ino);
    assert_eq!(fs::metadata(&path).unwrap().ino(), ino);
    assert_eq!(read(&held, UNIT, 4), [19; 4]);
    assert_eq!(read(&held, 0, 4), [0; 4]);
    assert_eq!(read(&held, 2 * UNIT, 4), [0; 4]);
    assert!(!cache.is_unit_present(&id, 0));
    assert!(!cache.is_unit_present(&id, 2));
}

#[test]
fn whole_get_keeps_an_unpinned_victim_when_only_one_unit_fits() {
    let dir = TempDir::new("whole-free-room");
    let (store, mut config) = whole_get_store(&dir);
    let id = put_raw(&store, 3, 19);
    let victim = put_raw(&store, 2, 23);
    config.max_cache_bytes = 3 * UNIT;
    let cache = PagerCache::open(config, store).unwrap();
    cache.prefetch_range(victim, 0, 2 * UNIT).unwrap();
    assert!(!cache.is_pinned(&victim));
    let result = cache.resolve(JobId::new(2, 1), id, UNIT, 4).unwrap();
    assert_eq!(read(&result.file, UNIT, 4), [19; 4]);
    assert_eq!(cache.stats().accounted_bytes, 3 * UNIT);
    assert_eq!(cache.stats().evictions, 0);
    assert!(cache.is_unit_present(&victim, 0) && cache.is_unit_present(&victim, 1));
    assert!(cache.blob_file_path(&victim).unwrap().exists());
    assert!(!cache.is_unit_present(&id, 0));
    assert!(!cache.is_unit_present(&id, 2));
}

#[test]
fn a_replaced_whole_get_write_records_only_the_retry() {
    let dir = TempDir::new("whole-replaced");
    let store = LocalDirStore::open(dir.0.join("store")).unwrap();
    let data: Vec<_> = (0..3 * UNIT).map(|n| (n / 311 + n) as u8).collect();
    let (id, _) = LeafManifest::compute(BlobClass::Data, &data, DEFAULT_LEAF_SIZE).unwrap();
    store.put(&id, &data).unwrap();
    let mut config = CacheConfig::new(dir.0.join("cache"));
    config.fetch_unit_bytes = UNIT as usize;
    let cache = PagerCache::open(config, Arc::new(store)).unwrap();
    let path = cache.blob_file_path(&id).unwrap();
    let writes = Arc::new(AtomicU64::new(0));
    let seen = Arc::clone(&writes);
    on_step(&cache, move |step| {
        if step == Step::Written && seen.fetch_add(1, Ordering::Relaxed) == 0 {
            fs::remove_file(&path).unwrap();
            File::create_new(&path).unwrap();
        }
    });
    let job = JobId::new(2, 1);
    let result = cache.resolve(job, id, 0, 3 * UNIT).unwrap();
    assert_eq!(writes.load(Ordering::Relaxed), 4);
    assert!(read(&result.file, 0, 3 * UNIT) == data);
    assert!((0..3).all(|u| cache.is_unit_present(&id, u)));
    assert_eq!(cache.stats().upstream_fetches, 0);
    assert_eq!(cache.job_charged_bytes(job), file_charge(3 * UNIT, UNIT));
}

#[test]
fn quarantine_cannot_publish_a_stale_whole_blob_bitmap() {
    let dir = TempDir::new("whole-quarantine-record");
    let mut config = CacheConfig::new(&dir.0);
    config.fetch_unit_bytes = UNIT as usize;
    let cache = PagerCache::open(config, Arc::new(MemoryStore::new())).unwrap();
    let data = vec![17; (2 * UNIT as usize) + 19];
    let (id, _) = LeafManifest::compute(BlobClass::Data, &data, DEFAULT_LEAF_SIZE).unwrap();
    let file = cache.blob_file_path(&id).unwrap();
    let record = cache.presence_file_path(&id).unwrap();
    quarantine_at(&cache, id, Step::PresenceStaged, 1);
    cache
        .commit_unit(
            id,
            data.len() as u64,
            1,
            &data[UNIT as usize..2 * UNIT as usize],
            &file,
            &record,
        )
        .unwrap();
    assert!(!cache.contains_blob(&id));
    assert!(!file.exists());
    assert!(!record.exists());
    assert_eq!(cache.stats().accounted_bytes, 0);
}

fn default_cache_with_blob(dir: &TempDir, len: usize) -> (PagerCache, BlobId, Vec<u8>) {
    let data: Vec<u8> = (0..len).map(|i| (i * 31 + i / 1021) as u8).collect();
    let (blob, manifest) =
        LeafManifest::compute(BlobClass::Data, &data, DEFAULT_LEAF_SIZE).unwrap();
    let store = MemoryStore::new();
    store.put(&blob, &data).unwrap();
    store.put_leaf_manifest(&blob, &manifest).unwrap();
    let cfg = CacheConfig::new(dir.0.join("cache"));
    (PagerCache::open(cfg, Arc::new(store)).unwrap(), blob, data)
}

#[test]
fn a_record_of_an_earlier_presence_version_is_not_recovered() {
    let dir = TempDir::new("old-presence");
    let data: Vec<u8> = (0..2 * UNIT).map(|i| (i * 13 + i / 509) as u8).collect();
    let (blob, manifest) =
        LeafManifest::compute(BlobClass::Data, &data, DEFAULT_LEAF_SIZE).unwrap();
    let store = MemoryStore::new();
    store.put(&blob, &data).unwrap();
    store.put_leaf_manifest(&blob, &manifest).unwrap();
    let store: Arc<dyn PagerBlobStore> = Arc::new(store);
    let open =
        || PagerCache::open(CacheConfig::new(dir.0.join("cache")), Arc::clone(&store)).unwrap();
    let job = JobId::new(1, 30);

    let cache = open();
    drop(cache.resolve(job, blob, 0, 4096).unwrap());
    let file = cache.blob_file_path(&blob).unwrap();
    let record = cache.presence_file_path(&blob).unwrap();
    drop(cache);
    // What a version 1 cache can have left: its record, and other bytes of the same length.
    let old = PresenceRecord::decode(&fs::read(&record).unwrap()).unwrap();
    fs::write(&record, old.encode_as(1)).unwrap();
    fs::remove_file(&file).unwrap();
    fs::write(&file, vec![0; data.len()]).unwrap();

    let cache = open();
    assert_eq!(cache.stats().recovered_blobs, 0);
    let again = cache.resolve(job, blob, 0, 4096).unwrap();
    assert!(read(&again.file, 0, 2 * UNIT) == data);
}

#[test]
fn an_empty_blobs_file_that_outlived_its_record_is_emptied() {
    let dir = TempDir::new("held-empty");
    let (blob, manifest) = LeafManifest::compute(BlobClass::Data, &[], DEFAULT_LEAF_SIZE).unwrap();
    let store = MemoryStore::new();
    store.put(&blob, &[]).unwrap();
    store.put_leaf_manifest(&blob, &manifest).unwrap();
    let store: Arc<dyn PagerBlobStore> = Arc::new(store);
    let open =
        || PagerCache::open(CacheConfig::new(dir.0.join("cache")), Arc::clone(&store)).unwrap();
    let job = JobId::new(1, 31);

    let cache = open();
    drop(cache.resolve(job, blob, 0, 0).unwrap());
    let file = cache.blob_file_path(&blob).unwrap();
    let record = cache.presence_file_path(&blob).unwrap();
    drop(cache);
    // A version 1 record, and a file with other bytes that a sandbox still holds.
    let old = PresenceRecord::decode(&fs::read(&record).unwrap()).unwrap();
    fs::write(&record, old.encode_as(1)).unwrap();
    fs::remove_file(&file).unwrap();
    fs::write(&file, b"stale").unwrap();
    let held = File::open(&file).unwrap();
    held.try_lock_shared().unwrap();

    let cache = open();
    let again = cache.resolve(job, blob, 0, 0).unwrap();
    assert_eq!(again.total_len, 0);
    assert_eq!(again.file.metadata().unwrap().len(), 0);
    assert_eq!(held.metadata().unwrap().len(), 0);
}

#[test]
fn by_default_a_blob_is_one_upstream_read_that_ends_at_its_length() {
    let dir = TempDir::new("default-fill");
    let len = 3 * UNIT + 4096;
    let (cache, blob, data) = default_cache_with_blob(&dir, len as usize);
    let job = JobId::new(1, 20);

    let inside = cache.resolve(job, blob, 2 * UNIT + 8192, 4096).unwrap();
    assert_eq!((inside.present_offset, inside.present_len), (0, len));
    assert!(read(&inside.file, 0, len) == data);
    let stats = cache.stats();
    assert_eq!(
        (stats.upstream_fetches, stats.upstream_bytes_fetched),
        (1, len)
    );

    drop(cache.resolve(job, blob, 0, 4096).unwrap());
    drop(cache.resolve(job, blob, len - 4096, 4096).unwrap());
    assert_eq!(cache.stats().upstream_fetches, 1);

    // The job pays for the file it holds, not for a fill unit.
    assert_eq!(
        cache.job_charged_bytes(job),
        file_charge(len, JOB_CHARGE_UNIT)
    );
    assert_eq!(cache.job_charged_bytes(job), 4 * UNIT + SIDECAR_CHARGE);
}

#[test]
fn by_default_a_blob_past_the_fill_unit_is_read_in_units_counted_from_its_first_byte() {
    let dir = TempDir::new("default-fill-long");
    let unit = DEFAULT_FILL_UNIT as u64;
    let len = unit + UNIT;
    let (cache, blob, data) = default_cache_with_blob(&dir, len as usize);
    let job = JobId::new(1, 21);

    // A page past the first unit reads the short second unit and nothing before it.
    let tail = cache.resolve(job, blob, unit + 4096, 4096).unwrap();
    assert_eq!((tail.present_offset, tail.present_len), (unit, UNIT));
    assert!(read(&tail.file, unit, UNIT) == data[unit as usize..]);
    let stats = cache.stats();
    assert_eq!(
        (stats.upstream_fetches, stats.upstream_bytes_fetched),
        (1, UNIT)
    );

    // A page in the middle of the first unit reads that unit from byte zero.
    let head = cache.resolve(job, blob, unit / 2, 4096).unwrap();
    assert_eq!((head.present_offset, head.present_len), (0, unit));
    assert!(read(&head.file, 0, len) == data);
    let stats = cache.stats();
    assert_eq!(
        (stats.upstream_fetches, stats.upstream_bytes_fetched),
        (2, len)
    );
}

#[test]
fn stale_presence_record_for_replaced_inode_is_discarded_on_restart() {
    let dir = TempDir::new("stale-presence-inode");
    let data: Vec<u8> = (0..2 * UNIT)
        .map(|i| ((i * 17 + i / 503) % 251 + 1) as u8)
        .collect();
    let (blob, manifest) =
        LeafManifest::compute(BlobClass::Data, &data, DEFAULT_LEAF_SIZE).unwrap();
    let store = MemoryStore::new();
    store.put(&blob, &data).unwrap();
    store.put_leaf_manifest(&blob, &manifest).unwrap();
    let store: Arc<dyn PagerBlobStore> = Arc::new(store);
    let open = || {
        let mut cfg = CacheConfig::new(dir.0.join("cache"));
        cfg.fetch_unit_bytes = UNIT as usize;
        cfg.boot_id_override = Some("boot".into());
        PagerCache::open(cfg, Arc::clone(&store)).unwrap()
    };
    let job = JobId::new(1, 40);

    let cache = open();
    let blob_path = cache.blob_file_path(&blob).unwrap();
    let presence_path = cache.presence_file_path(&blob).unwrap();

    // Resolve unit 0 and capture the persisted `.pres` bytes bound to the first inode.
    // Keep `first` open across replacement so the OS cannot recycle the unlinked inode.
    let first = cache.resolve(job, blob, 0, 4096).unwrap();
    let old_meta = first.file.metadata().unwrap();
    let (old_dev, old_ino) = (old_meta.dev(), old_meta.ino());
    let stale_pres_bytes = fs::read(&presence_path).unwrap();
    let stale_pres = PresenceRecord::decode(&stale_pres_bytes).unwrap();
    assert_eq!(
        (stale_pres.file_dev, stale_pres.file_ino),
        (old_dev, old_ino)
    );
    assert!(stale_pres.is_present(0));
    assert!(!stale_pres.is_present(1));

    // Quarantine the old file and resolve unit 1 into a replacement cache file (new inode)
    // whose unit 0 is a hole.
    quarantine(&cache.state, &cache.manifests_dir, &blob);
    let replacement = cache.resolve(job, blob, UNIT, 4096).unwrap();
    let new_meta = replacement.file.metadata().unwrap();
    let (new_dev, new_ino) = (new_meta.dev(), new_meta.ino());
    assert_ne!((new_dev, new_ino), (old_dev, old_ino));
    assert_eq!(read(&replacement.file, 0, 4096), vec![0u8; 4096]);
    assert_eq!(
        read(&replacement.file, UNIT, 4096),
        data[UNIT as usize..UNIT as usize + 4096]
    );

    // Overwrite the `.pres` path with the stale generation's record (naming the old inode and
    // claiming unit 0 is present), then restart the pager while `replacement` stays held.
    fs::write(&presence_path, &stale_pres_bytes).unwrap();
    drop(first);
    drop(cache);

    let cache = open();
    assert_eq!(cache.stats().recovered_blobs, 0);
    assert_eq!(cache.stats().recovered_units, 0);
    assert!(!presence_path.exists());
    assert!(blob_path.exists());

    // Resolving unit 0 must re-fetch from the backing store instead of reading zeros from the
    // hole in the replacement file.
    let reopened = cache.resolve(job, blob, 0, 4096).unwrap();
    assert!(read(&reopened.file, 0, UNIT) == data[..UNIT as usize]);
    assert_eq!(cache.stats().upstream_fetches, 1);
    let fresh_pres = PresenceRecord::decode(&fs::read(&presence_path).unwrap()).unwrap();
    assert_eq!(
        (fresh_pres.file_dev, fresh_pres.file_ino),
        (new_dev, new_ino)
    );
    drop(replacement);
}

#[test]
fn quarantine_and_replace_at_presence_staged_survives_restart() {
    let dir = TempDir::new("presence-staged-replace-restart");
    let data: Vec<u8> = (0..2 * UNIT)
        .map(|i| ((i * 23 + i / 499) % 251 + 1) as u8)
        .collect();
    let (blob, manifest) =
        LeafManifest::compute(BlobClass::Data, &data, DEFAULT_LEAF_SIZE).unwrap();
    let store = MemoryStore::new();
    store.put(&blob, &data).unwrap();
    store.put_leaf_manifest(&blob, &manifest).unwrap();
    let store: Arc<dyn PagerBlobStore> = Arc::new(store);
    let open = || {
        let mut cfg = CacheConfig::new(dir.0.join("cache"));
        cfg.fetch_unit_bytes = UNIT as usize;
        cfg.boot_id_override = Some("boot".into());
        PagerCache::open(cfg, Arc::clone(&store)).unwrap()
    };
    let job = JobId::new(1, 41);

    let cache = Arc::new(open());
    let blob_path = cache.blob_file_path(&blob).unwrap();
    let presence_path = cache.presence_file_path(&blob).unwrap();

    let inner = Arc::downgrade(&cache);
    let (state, manifests) = (Arc::clone(&cache.state), cache.manifests_dir.clone());
    let fired = Arc::new(AtomicBool::new(false));
    let fired_hook = Arc::clone(&fired);
    on_step(&cache, move |step| {
        if step == Step::PresenceStaged && !fired_hook.swap(true, Ordering::SeqCst) {
            quarantine(&state, &manifests, &blob);
            let cache = inner.upgrade().unwrap();
            drop(cache.resolve(job, blob, UNIT, 4096).unwrap());
        }
    });

    // Commit unit 0 on the first generation; at `Step::PresenceStaged`, the hook quarantines
    // it and resolves unit 1 into a replacement generation (leaving unit 0 as a hole).
    cache
        .commit_unit(
            blob,
            data.len() as u64,
            0,
            &data[..UNIT as usize],
            &blob_path,
            &presence_path,
        )
        .unwrap();
    assert!(fired.load(Ordering::SeqCst));

    // Restart the pager from disk: the replacement's presence record must name only unit 1
    // and bind to the replacement file's `(dev, ino)`.
    drop(cache);
    let cache = open();
    assert_eq!(cache.stats().recovered_blobs, 1);
    assert_eq!(cache.stats().recovered_units, 1);
    assert!(!cache.is_unit_present(&blob, 0));
    assert!(cache.is_unit_present(&blob, 1));

    let reopened = cache.resolve(job, blob, 0, 4096).unwrap();
    assert!(read(&reopened.file, 0, UNIT) == data[..UNIT as usize]);
    assert_eq!(cache.stats().upstream_fetches, 1);
}
