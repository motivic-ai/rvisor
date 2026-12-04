use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Barrier};
use std::thread;
use std::time::Duration;

use rvisor_blob::{BlobClass, BlobId, BlobTag, HashAlgorithm};

use super::*;

fn sample_blob(seed: u8) -> BlobId {
    BlobId::new(
        BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index),
        [seed; 32],
    )
}

fn temp_dir(label: &str) -> tempfile::TempDir {
    tempfile::Builder::new()
        .prefix(&format!("rvisor-image-cache-mount-{label}-"))
        .tempdir()
        .expect("create temp dir")
}

#[test]
fn shared_acquire_commit_get_list_evict_and_gc_roots() {
    let store = BuildCacheStore::in_memory();
    let plat_amd64 = TargetPlatform::new("linux", "amd64", None);
    let plat_arm64 = TargetPlatform::new("linux", "arm64", None);

    let k_uv = CacheMountKey::new(1, "uv-cache", plat_amd64.clone());
    let k_cargo = CacheMountKey::new(1, "cargo-cache", plat_arm64);
    let k_other_tenant = CacheMountKey::new(2, "uv-cache", plat_amd64);

    assert_eq!(store.get(&k_uv), None);

    // Multiple concurrent Shared leases can be acquired without blocking.
    let l1 = store.acquire(&k_uv, CacheSharing::Shared, false).unwrap();
    let l2 = store.acquire(&k_uv, CacheSharing::Shared, false).unwrap();
    assert_eq!(l1.base_blob(), None);
    assert_eq!(l2.base_blob(), None);

    let b1 = sample_blob(0x11);
    let b2 = sample_blob(0x22);
    store.commit(l1, b1).unwrap();
    assert_eq!(store.get(&k_uv), Some(b1));

    store.commit(l2, b2).unwrap();
    assert_eq!(store.get(&k_uv), Some(b2));

    // Commit same blob under cargo key to test gc_roots deduplication.
    let l_cargo = store
        .acquire(&k_cargo, CacheSharing::Shared, false)
        .unwrap();
    store.commit(l_cargo, b2).unwrap();

    let l_other = store
        .acquire(&k_other_tenant, CacheSharing::Shared, false)
        .unwrap();
    let b3 = sample_blob(0x33);
    store.commit(l_other, b3).unwrap();

    assert_eq!(store.list_keys(1), vec![k_cargo.clone(), k_uv.clone()]);
    assert_eq!(store.list_keys(2), vec![k_other_tenant.clone()]);
    assert_eq!(store.list_keys(999), Vec::<CacheMountKey>::new());

    let roots = store.gc_roots();
    assert_eq!(roots, vec![b2, b3]);

    assert!(store.evict(&k_uv).unwrap());
    assert!(!store.evict(&k_uv).unwrap());
    assert_eq!(store.get(&k_uv), None);
}

#[test]
fn locked_sharing_serializes_concurrent_holders() {
    let store = BuildCacheStore::in_memory();
    let key = CacheMountKey::new(
        7,
        "cargo-target",
        TargetPlatform::new("linux", "amd64", None),
    );

    let lease1 = store.acquire(&key, CacheSharing::Locked, false).unwrap();
    let acquired_second = Arc::new(AtomicBool::new(false));
    let barrier = Arc::new(Barrier::new(2));

    let store_bg = store.clone();
    let key_bg = key.clone();
    let acquired_bg = Arc::clone(&acquired_second);
    let barrier_bg = Arc::clone(&barrier);

    let handle = thread::spawn(move || {
        barrier_bg.wait();
        let lease2 = store_bg
            .acquire(&key_bg, CacheSharing::Locked, false)
            .unwrap();
        acquired_bg.store(true, Ordering::SeqCst);
        let observed = lease2.base_blob();
        store_bg.commit(lease2, sample_blob(0xBB)).unwrap();
        observed
    });

    barrier.wait();
    thread::sleep(Duration::from_millis(25));
    assert!(
        !acquired_second.load(Ordering::SeqCst),
        "second Locked acquire must block while first holder is active"
    );

    let b_first = sample_blob(0xAA);
    store.commit(lease1, b_first).unwrap();

    let observed_by_second = handle.join().unwrap();
    assert_eq!(observed_by_second, Some(b_first));
    assert_eq!(store.get(&key), Some(sample_blob(0xBB)));
}

#[test]
fn locked_lease_releases_on_drop_without_commit() {
    let store = BuildCacheStore::in_memory();
    let key = CacheMountKey::new(7, "drop-test", TargetPlatform::new("linux", "amd64", None));

    let lease = store.acquire(&key, CacheSharing::Locked, false).unwrap();
    drop(lease);

    let lease2 = store.acquire(&key, CacheSharing::Locked, false).unwrap();
    store.commit(lease2, sample_blob(0x44)).unwrap();
    assert_eq!(store.get(&key), Some(sample_blob(0x44)));
}

#[test]
fn private_sharing_isolates_concurrent_holders_and_rejects_readonly_or_zero_commit() {
    let store = BuildCacheStore::in_memory();
    let other_store = BuildCacheStore::in_memory();
    let key = CacheMountKey::new(3, "npm-cache", TargetPlatform::new("linux", "amd64", None));

    let seed = sample_blob(0x01);
    let l_seed = store.acquire(&key, CacheSharing::Shared, false).unwrap();
    store.commit(l_seed, seed).unwrap();

    let p1 = store.acquire(&key, CacheSharing::Private, false).unwrap();
    assert!(!p1.had_concurrent_private_holder());
    assert_eq!(p1.base_blob(), Some(seed));

    let p2 = store.acquire(&key, CacheSharing::Private, false).unwrap();
    assert!(p2.had_concurrent_private_holder());
    assert_eq!(p2.base_blob(), Some(seed));

    // Dropping p2 leaves shared state untouched.
    drop(p2);
    assert_eq!(store.get(&key), Some(seed));

    // Committing p1 updates the snapshot cleanly.
    let updated = sample_blob(0x02);
    store.commit(p1, updated).unwrap();
    assert_eq!(store.get(&key), Some(updated));

    // Read-only lease rejects commit.
    let ro = store.acquire(&key, CacheSharing::Shared, true).unwrap();
    assert!(ro.read_only());
    assert!(matches!(
        store.commit(ro, sample_blob(0x03)),
        Err(ImageError::BuildPlan(_))
    ));

    // Zero BlobId is rejected.
    let l_zero = store.acquire(&key, CacheSharing::Shared, false).unwrap();
    assert!(matches!(
        store.commit(l_zero, BlobId::default()),
        Err(ImageError::InvalidFormat(_))
    ));

    // Foreign store lease is rejected.
    let foreign = other_store
        .acquire(&key, CacheSharing::Shared, false)
        .unwrap();
    assert!(matches!(
        store.commit(foreign, sample_blob(0x05)),
        Err(ImageError::BuildPlan(_))
    ));
}

#[test]
fn persists_and_reloads_atomically_from_state_dir() {
    let dir = temp_dir("persist");
    let key = CacheMountKey::new(42, "uv", TargetPlatform::new("linux", "x86_64", None));
    let blob = sample_blob(0x77);

    {
        let store = BuildCacheStore::open(dir.path()).unwrap();
        let lease = store.acquire(&key, CacheSharing::Locked, false).unwrap();
        store.commit(lease, blob).unwrap();
    }

    {
        let reopened = BuildCacheStore::open(dir.path()).unwrap();
        // Lookup with canonical `amd64` matches `x86_64`!
        let canonical_key =
            CacheMountKey::new(42, "uv", TargetPlatform::new("linux", "amd64", None));
        assert_eq!(reopened.get(&canonical_key), Some(blob));
        assert_eq!(reopened.gc_roots(), vec![blob]);
        assert!(reopened.evict(&canonical_key).unwrap());
    }

    {
        let reopened_again = BuildCacheStore::open(dir.path()).unwrap();
        assert_eq!(reopened_again.get(&key), None);
        assert!(reopened_again.gc_roots().is_empty());
    }
}
