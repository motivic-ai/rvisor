use std::fs::{self, File};
use std::sync::Arc;

use rvisor_blob::{BlobError, BucketMountGrant, ExternalPin};
use rvisor_protocol::ProjectId;

use super::*;

struct DummyFetcher;
impl ExternalFetcher for DummyFetcher {
    fn head_pinned(
        &self,
        _grant: &BucketMountGrant,
        _key: &str,
        _pin: &ExternalPin,
    ) -> Result<Option<u64>, BlobError> {
        Ok(Some(8192))
    }

    fn get_range_pinned(
        &self,
        _grant: &BucketMountGrant,
        _key: &str,
        _pin: &ExternalPin,
        _offset: u64,
        len: usize,
    ) -> Result<Vec<u8>, BlobError> {
        Ok(vec![0u8; len])
    }
}

#[test]
fn commit_fetched_unit_rejects_stale_inode_after_lease_detachment() {
    let tmp = tempfile::tempdir().unwrap();
    let cache = ExternalCache::with_budgets(
        tmp.path(),
        4096,
        Some(8192),
        Some(8192),
        Arc::new(DummyFetcher),
    )
    .unwrap();

    let tenant: ProjectId = 10;
    let hash = "a".repeat(64);
    let cache_key = (tenant, hash.clone());
    let tenant_dir = tmp.path().join("ext").join(tenant.to_string());
    fs::create_dir_all(&tenant_dir).unwrap();
    let cache_path = tenant_dir.join(&hash);

    // Create inode I1 and commit unit 0.
    let f1 = open_rw_nonblock(&cache_path).unwrap();
    f1.set_len(8192).unwrap();
    let id1 = file_dev_ino(&f1.metadata().unwrap());
    assert!(cache.commit_fetched_unit(&cache_key, &cache_path, 8192, 0, None, id1));
    let gen1 = cache.state.lock().unwrap().objects[&cache_key].generation;
    assert_eq!(cache.stats().accounted_bytes, 8192);

    // Simulate concurrent lease detachment of I1 and replacement with fresh inode I2 (unit 1).
    cache.detach_leased_entry(&cache_key, &cache_path, gen1, id1);
    let f2 = open_rw_nonblock(&cache_path).unwrap();
    f2.set_len(8192).unwrap();
    let id2 = file_dev_ino(&f2.metadata().unwrap());
    #[cfg(unix)]
    assert_ne!(id1, id2, "replacement inode I2 must differ from I1");
    assert!(cache.commit_fetched_unit(&cache_key, &cache_path, 8192, 1, None, id2));
    drop(f1);
    drop(f2);

    // Now a slow thread that wrote unit 0 into I1 tries to commit onto cache_key.
    // It MUST be rejected so I2 never gets unit 0 in present_units or I1's file_id.
    let committed_with_gen =
        cache.commit_fetched_unit(&cache_key, &cache_path, 8192, 0, Some(gen1), id1);
    assert!(
        !committed_with_gen,
        "commit from detached gen1/I1 must be rejected"
    );
    let committed_cold = cache.commit_fetched_unit(&cache_key, &cache_path, 8192, 0, None, id1);
    assert!(
        !committed_cold,
        "cold commit with mismatched file_id I1 must be rejected"
    );

    let state = cache.state.lock().unwrap();
    let entry = &state.objects[&cache_key];
    assert_eq!(entry.file_id, id2, "I2's file_id must not be overwritten");
    assert!(entry.present_units.contains(&1));
    assert!(
        !entry.present_units.contains(&0),
        "I2 must never receive I1's unit 0 in present_units"
    );
    assert_eq!(entry.accounted_bytes, 8192);
}

#[test]
fn detach_leased_entry_preserves_reservation_during_active_fetch() {
    let tmp = tempfile::tempdir().unwrap();
    let cache = ExternalCache::with_budgets(
        tmp.path(),
        4096,
        Some(8192),
        Some(8192),
        Arc::new(DummyFetcher),
    )
    .unwrap();

    let tenant: ProjectId = 20;
    let hash = "b".repeat(64);
    let cache_key = (tenant, hash.clone());
    let tenant_dir = tmp.path().join("ext").join(tenant.to_string());
    fs::create_dir_all(&tenant_dir).unwrap();
    let cache_path = tenant_dir.join(&hash);

    // Seed cached object with accounted_bytes == 8192.
    let f1 = open_rw_nonblock(&cache_path).unwrap();
    f1.set_len(8192).unwrap();
    let id1 = file_dev_ino(&f1.metadata().unwrap());
    drop(f1);
    assert!(cache.commit_fetched_unit(&cache_key, &cache_path, 8192, 0, None, id1));
    let gen1 = cache.state.lock().unwrap().objects[&cache_key].generation;

    // Start an active resolve reservation (delta == 0 because accounted == 8192).
    let guard = cache.reserve_budget(tenant, &cache_key, 8192).unwrap();
    {
        let state = cache.state.lock().unwrap();
        assert_eq!(state.global_used(), 8192);
        assert_eq!(state.tenant_used(tenant), 8192);
    }

    // Detach I1 mid-loop: accounted_bytes drops to 0, but reservation excess must hold 8192!
    cache.detach_leased_entry(&cache_key, &cache_path, gen1, id1);
    {
        let state = cache.state.lock().unwrap();
        assert_eq!(state.accounted_bytes, 0);
        assert_eq!(state.reserved_bytes, 8192);
        assert_eq!(state.global_used(), 8192);
        assert_eq!(state.tenant_used(tenant), 8192);
    }

    // Create I2 and commit unit 1: accounted_bytes immediately becomes 8192, excess drops to 0.
    let f2 = open_rw_nonblock(&cache_path).unwrap();
    f2.set_len(8192).unwrap();
    let id2 = file_dev_ino(&f2.metadata().unwrap());
    drop(f2);
    assert!(cache.commit_fetched_unit(&cache_key, &cache_path, 8192, 1, None, id2));
    {
        let state = cache.state.lock().unwrap();
        assert_eq!(state.accounted_bytes, 8192);
        assert_eq!(state.reserved_bytes, 0);
        assert_eq!(state.global_used(), 8192);
    }
    drop(guard);
    assert_eq!(cache.stats().accounted_bytes, 8192);
    assert_eq!(cache.tenant_bytes(tenant), 8192);
}

#[cfg(unix)]
#[test]
fn cold_detach_leased_entry_does_not_unlink_replacement_inode() {
    let tmp = tempfile::tempdir().unwrap();
    let cache =
        ExternalCache::with_budgets(tmp.path(), 4096, None, None, Arc::new(DummyFetcher)).unwrap();

    let tenant: ProjectId = 30;
    let hash = "c".repeat(64);
    let cache_key = (tenant, hash.clone());
    let tenant_dir = tmp.path().join("ext").join(tenant.to_string());
    fs::create_dir_all(&tenant_dir).unwrap();
    let cache_path = tenant_dir.join(&hash);

    // Pre-existing file I1 not yet in state.objects (keep an open fd like a lease holder
    // does so the filesystem does not immediately recycle I1's inode number for I2).
    fs::write(&cache_path, vec![1u8; 4096]).unwrap();
    let _held_i1 = File::open(&cache_path).unwrap();
    let id1 = file_dev_ino(&fs::symlink_metadata(&cache_path).unwrap());

    // Thread 2 detaches I1 and creates fresh replacement I2.
    cache.detach_leased_entry(&cache_key, &cache_path, 0, id1);
    assert!(!cache_path.exists());
    fs::write(&cache_path, vec![2u8; 4096]).unwrap();
    let id2 = file_dev_ino(&fs::symlink_metadata(&cache_path).unwrap());
    assert_ne!(id1, id2);

    // Thread 1 (which had observed I1 before Thread 2 replaced it) runs cold detach with id1.
    // It must NOT unlink Thread 2's fresh I2.
    cache.detach_leased_entry(&cache_key, &cache_path, 0, id1);
    assert!(
        cache_path.exists(),
        "replacement inode I2 must remain on disk"
    );
    assert_eq!(
        file_dev_ino(&fs::symlink_metadata(&cache_path).unwrap()),
        id2
    );
}

#[test]
fn invalidate_object_unlinks_and_reclaims_tenant_and_global_bytes() {
    let tmp = tempfile::tempdir().unwrap();
    let cache = ExternalCache::with_budgets(
        tmp.path(),
        4096,
        Some(65_536),
        Some(65_536),
        Arc::new(DummyFetcher),
    )
    .unwrap();

    let tenant_a: ProjectId = 40;
    let tenant_b: ProjectId = 41;
    let hash_a = external_object_hash("bkt", "data/file.bin", &ExternalPin::Etag("e1".into()));
    let hash_b = external_object_hash("bkt", "data/file.bin", &ExternalPin::Etag("e1".into()));

    let dir_a = tmp.path().join("ext").join(tenant_a.to_string());
    let dir_b = tmp.path().join("ext").join(tenant_b.to_string());
    fs::create_dir_all(&dir_a).unwrap();
    fs::create_dir_all(&dir_b).unwrap();
    let path_a = dir_a.join(&hash_a);
    let path_b = dir_b.join(&hash_b);
    fs::write(&path_a, vec![1u8; 4096]).unwrap();
    fs::write(&path_b, vec![2u8; 4096]).unwrap();

    let id_a = file_dev_ino(&fs::symlink_metadata(&path_a).unwrap());
    let id_b = file_dev_ino(&fs::symlink_metadata(&path_b).unwrap());
    assert!(cache.commit_fetched_unit_with_identity(
        &(tenant_a, hash_a),
        &path_a,
        Some(("bkt", "data/file.bin")),
        4096,
        0,
        None,
        id_a,
    ));
    assert!(cache.commit_fetched_unit_with_identity(
        &(tenant_b, hash_b),
        &path_b,
        Some(("bkt", "data/file.bin")),
        4096,
        0,
        None,
        id_b,
    ));
    assert_eq!(cache.stats().accounted_bytes, 8192);
    assert_eq!(cache.tenant_bytes(tenant_a), 4096);
    assert_eq!(cache.tenant_bytes(tenant_b), 4096);

    // Invalidating tenant_a's object must not affect tenant_b's cached copy.
    cache.invalidate_object(tenant_a, "bkt", "data/file.bin");
    assert!(!path_a.exists());
    assert!(path_b.exists());
    assert_eq!(cache.stats().accounted_bytes, 4096);
    assert_eq!(cache.tenant_bytes(tenant_a), 0);
    assert_eq!(cache.tenant_bytes(tenant_b), 4096);
}
