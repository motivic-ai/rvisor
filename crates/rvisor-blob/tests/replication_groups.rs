#![forbid(unsafe_code)]

//! Integration tests for cross-region blob replication groups, eager cross-region fetch,
//! and region blackout peer recovery (Issue #688).

use std::collections::BTreeMap;
use std::io;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use rvisor_blob::{
    BlobClass, BlobError, BlobId, BlobMeta, BlobStore, Codec, DEFAULT_BLOB_CAP, DEFAULT_LEAF_SIZE,
    ExtentTree, IndexEnvelope, IndexKind, MemoryStore, ReplicatedRegionStore, ReplicationConfig,
    ReplicationTopology, SnapshotKind, SnapshotManifest, SnapshotMode, SnapshotParts,
    encode_framed, hash_data,
};

/// Wrapper around a [`BlobStore`] that counts calls, optionally injects unconditional I/O
/// failures (simulating a blacked-out region), optionally fails the first `N` puts, and
/// records every `put` [`BlobId`] in order.
struct FaultyCountingStore {
    inner: Arc<dyn BlobStore>,
    always_fail: AtomicBool,
    fail_first_puts: AtomicUsize,
    get_calls: AtomicUsize,
    get_range_calls: AtomicUsize,
    head_calls: AtomicUsize,
    put_calls: AtomicUsize,
    recorded_puts: Mutex<Vec<BlobId>>,
}

impl FaultyCountingStore {
    fn new(inner: Arc<dyn BlobStore>) -> Self {
        Self {
            inner,
            always_fail: AtomicBool::new(false),
            fail_first_puts: AtomicUsize::new(0),
            get_calls: AtomicUsize::new(0),
            get_range_calls: AtomicUsize::new(0),
            head_calls: AtomicUsize::new(0),
            put_calls: AtomicUsize::new(0),
            recorded_puts: Mutex::new(Vec::new()),
        }
    }

    fn set_always_fail(&self, fail: bool) {
        self.always_fail.store(fail, Ordering::SeqCst);
    }

    fn set_fail_first_puts(&self, n: usize) {
        self.fail_first_puts.store(n, Ordering::SeqCst);
    }

    fn reset_counts(&self) {
        self.get_calls.store(0, Ordering::SeqCst);
        self.get_range_calls.store(0, Ordering::SeqCst);
        self.head_calls.store(0, Ordering::SeqCst);
        self.put_calls.store(0, Ordering::SeqCst);
    }

    fn total_read_calls(&self) -> usize {
        self.get_calls.load(Ordering::SeqCst)
            + self.get_range_calls.load(Ordering::SeqCst)
            + self.head_calls.load(Ordering::SeqCst)
    }

    fn total_calls(&self) -> usize {
        self.total_read_calls() + self.put_calls.load(Ordering::SeqCst)
    }

    fn recorded_puts(&self) -> Vec<BlobId> {
        self.recorded_puts.lock().unwrap().clone()
    }

    fn io_err(msg: &str) -> BlobError {
        BlobError::Io(io::Error::new(io::ErrorKind::ConnectionReset, msg))
    }
}

impl BlobStore for FaultyCountingStore {
    fn put(&self, id: &BlobId, data: &[u8]) -> Result<BlobMeta, BlobError> {
        self.put_calls.fetch_add(1, Ordering::SeqCst);
        if self.always_fail.load(Ordering::SeqCst) {
            return Err(Self::io_err("region in blackout"));
        }
        let prev = self
            .fail_first_puts
            .try_update(Ordering::SeqCst, Ordering::SeqCst, |v| {
                if v > 0 { Some(v - 1) } else { None }
            });
        if prev.is_ok() {
            return Err(Self::io_err("transient peer put failure"));
        }
        self.recorded_puts.lock().unwrap().push(*id);
        self.inner.put(id, data)
    }

    fn get(&self, id: &BlobId) -> Result<Vec<u8>, BlobError> {
        self.get_calls.fetch_add(1, Ordering::SeqCst);
        if self.always_fail.load(Ordering::SeqCst) {
            return Err(Self::io_err("region in blackout"));
        }
        self.inner.get(id)
    }

    fn get_range(&self, id: &BlobId, offset: u64, len: usize) -> Result<Vec<u8>, BlobError> {
        self.get_range_calls.fetch_add(1, Ordering::SeqCst);
        if self.always_fail.load(Ordering::SeqCst) {
            return Err(Self::io_err("region in blackout"));
        }
        self.inner.get_range(id, offset, len)
    }

    fn head(&self, id: &BlobId) -> Result<Option<BlobMeta>, BlobError> {
        self.head_calls.fetch_add(1, Ordering::SeqCst);
        if self.always_fail.load(Ordering::SeqCst) {
            return Err(Self::io_err("region in blackout"));
        }
        self.inner.head(id)
    }

    fn delete(&self, id: &BlobId, expected_version: Option<&str>) -> Result<bool, BlobError> {
        if self.always_fail.load(Ordering::SeqCst) {
            return Err(Self::io_err("region in blackout"));
        }
        self.inner.delete(id, expected_version)
    }

    fn list(&self, class: Option<BlobClass>) -> Result<Vec<(BlobId, BlobMeta)>, BlobError> {
        if self.always_fail.load(Ordering::SeqCst) {
            return Err(Self::io_err("region in blackout"));
        }
        self.inner.list(class)
    }
}

/// Store wrapper whose `put` blocks on a gate until released (used to test bounded queue
/// overflow and prompt `Drop` under load).
struct GatedPutStore {
    inner: Arc<MemoryStore>,
    gate: Arc<(Mutex<bool>, Condvar)>,
}

impl GatedPutStore {
    fn new() -> (Self, Arc<(Mutex<bool>, Condvar)>) {
        let gate = Arc::new((Mutex::new(false), Condvar::new()));
        (
            Self {
                inner: Arc::new(MemoryStore::new()),
                gate: Arc::clone(&gate),
            },
            gate,
        )
    }
}

impl BlobStore for GatedPutStore {
    fn put(&self, id: &BlobId, data: &[u8]) -> Result<BlobMeta, BlobError> {
        let (lock, cv) = &*self.gate;
        let mut released = lock.lock().unwrap();
        while !*released {
            let (next, _) = cv
                .wait_timeout(released, Duration::from_millis(20))
                .unwrap();
            released = next;
        }
        drop(released);
        self.inner.put(id, data)
    }

    fn get(&self, id: &BlobId) -> Result<Vec<u8>, BlobError> {
        self.inner.get(id)
    }

    fn get_range(&self, id: &BlobId, offset: u64, len: usize) -> Result<Vec<u8>, BlobError> {
        self.inner.get_range(id, offset, len)
    }

    fn head(&self, id: &BlobId) -> Result<Option<BlobMeta>, BlobError> {
        self.inner.head(id)
    }

    fn delete(&self, id: &BlobId, expected_version: Option<&str>) -> Result<bool, BlobError> {
        self.inner.delete(id, expected_version)
    }

    fn list(&self, class: Option<BlobClass>) -> Result<Vec<(BlobId, BlobMeta)>, BlobError> {
        self.inner.list(class)
    }
}

fn fill_pattern(buf: &mut [u8], seed: u64) {
    let mut s = seed.wrapping_add(0x9e37_79b9_7f4a_7c15);
    for (i, b) in buf.iter_mut().enumerate() {
        if i % 8 == 0 {
            s ^= s << 13;
            s ^= s >> 7;
            s ^= s << 17;
        }
        *b = ((s >> ((i & 7) * 8)) & 0xff) as u8;
    }
}

#[test]
fn topology_and_store_config_validation() {
    let mut topo = ReplicationTopology::new();
    topo.add_group("us", ["us-west", "us-east", "us-central"])
        .unwrap();
    topo.add_group("apac", ["ap-tokyo", "ap-singapore"])
        .unwrap();

    assert_eq!(topo.group_of("us-west"), Some("us"));
    assert_eq!(topo.group_of("ap-tokyo"), Some("apac"));
    assert_eq!(topo.group_of("eu-west"), None);
    assert_eq!(topo.peers_of("us-west"), vec!["us-central", "us-east"]);
    assert_eq!(topo.peers_of("eu-west"), Vec::<String>::new());
    assert!(topo.in_same_group("us-west", "us-east"));
    assert!(!topo.in_same_group("us-west", "ap-tokyo"));
    assert!(!topo.in_same_group("eu-west", "eu-west"));
    assert_eq!(topo.groups().len(), 2);

    // Invalid group definitions must fail cleanly without mutating topology.
    assert!(matches!(
        topo.add_group("", ["r1"]),
        Err(BlobError::InvalidConfig(_))
    ));
    assert!(matches!(
        topo.add_group("us", ["us-north"]),
        Err(BlobError::InvalidConfig(_))
    ));
    assert!(matches!(
        topo.add_group("eu", ["eu-west", ""]),
        Err(BlobError::InvalidConfig(_))
    ));
    assert!(matches!(
        topo.add_group("eu", ["eu-west", "eu-west"]),
        Err(BlobError::InvalidConfig(_))
    ));
    assert!(matches!(
        topo.add_group("eu", ["eu-west", "us-west"]),
        Err(BlobError::InvalidConfig(_))
    ));
    // Verify failed add_group did not partially insert "eu-west".
    assert_eq!(topo.group_of("eu-west"), None);
    assert_eq!(topo.groups().len(), 2);

    // Config validation.
    let bad_workers = ReplicationConfig {
        worker_threads: 0,
        ..Default::default()
    };
    assert!(matches!(
        bad_workers.validate(),
        Err(BlobError::InvalidConfig(_))
    ));

    let bad_queue = ReplicationConfig {
        max_queue_len: 0,
        ..Default::default()
    };
    assert!(matches!(
        bad_queue.validate(),
        Err(BlobError::InvalidConfig(_))
    ));

    let bad_backoff = ReplicationConfig {
        base_retry_backoff: Duration::from_millis(50),
        max_retry_backoff: Duration::from_millis(10),
        ..Default::default()
    };
    assert!(matches!(
        bad_backoff.validate(),
        Err(BlobError::InvalidConfig(_))
    ));

    // ReplicatedRegionStore::new validation.
    let local: Arc<dyn BlobStore> = Arc::new(MemoryStore::new());
    let empty_peers: BTreeMap<String, Arc<dyn BlobStore>> = BTreeMap::new();

    // Empty local_region rejected.
    assert!(matches!(
        ReplicatedRegionStore::new(
            "",
            Arc::clone(&local),
            topo.clone(),
            empty_peers.clone(),
            ReplicationConfig::default()
        ),
        Err(BlobError::InvalidConfig(_))
    ));

    // Missing same-group peer rejected.
    assert!(matches!(
        ReplicatedRegionStore::new(
            "us-west",
            Arc::clone(&local),
            topo.clone(),
            empty_peers,
            ReplicationConfig::default()
        ),
        Err(BlobError::InvalidConfig(_))
    ));

    // peer_stores containing local_region rejected.
    let mut self_peer: BTreeMap<String, Arc<dyn BlobStore>> = BTreeMap::new();
    self_peer.insert("eu-west".into(), Arc::new(MemoryStore::new()));
    assert!(matches!(
        ReplicatedRegionStore::new(
            "eu-west",
            Arc::clone(&local),
            topo.clone(),
            self_peer,
            ReplicationConfig::default()
        ),
        Err(BlobError::InvalidConfig(_))
    ));
}

#[test]
fn group_vs_ungrouped_isolation_and_refresh_policy() {
    let mut topo = ReplicationTopology::new();
    topo.add_group("us", ["us-west", "us-east"]).unwrap();

    let us_west_raw = Arc::new(MemoryStore::new());
    let us_east_raw = Arc::new(MemoryStore::new());
    let eu_west_raw = Arc::new(MemoryStore::new());

    let us_west_peers = BTreeMap::from([
        (
            "us-east".to_owned(),
            Arc::clone(&us_east_raw) as Arc<dyn BlobStore>,
        ),
        (
            "eu-west".to_owned(),
            Arc::clone(&eu_west_raw) as Arc<dyn BlobStore>,
        ),
    ]);
    let eu_west_peers = BTreeMap::from([
        (
            "us-west".to_owned(),
            Arc::clone(&us_west_raw) as Arc<dyn BlobStore>,
        ),
        (
            "us-east".to_owned(),
            Arc::clone(&us_east_raw) as Arc<dyn BlobStore>,
        ),
    ]);

    let us_west = ReplicatedRegionStore::new(
        "us-west",
        Arc::clone(&us_west_raw) as Arc<dyn BlobStore>,
        topo.clone(),
        us_west_peers,
        ReplicationConfig::default(),
    )
    .unwrap();

    let eu_west = ReplicatedRegionStore::new(
        "eu-west",
        Arc::clone(&eu_west_raw) as Arc<dyn BlobStore>,
        topo.clone(),
        eu_west_peers,
        ReplicationConfig::default(),
    )
    .unwrap();

    // Write in us-west -> replicates asynchronously to us-east, NOT eu-west.
    let (us_id, _) = us_west.put_data(b"us-group-blob").unwrap();
    let report = us_west.flush_replication(Duration::from_secs(5)).unwrap();
    assert!(report.drained);
    assert_eq!(report.remaining, 0);
    assert_eq!(report.stats.enqueued, 1);
    assert_eq!(report.stats.replicated, 1);
    assert_eq!(us_east_raw.get(&us_id).unwrap(), b"us-group-blob");
    assert!(matches!(
        eu_west_raw.get(&us_id),
        Err(BlobError::NotFound(_))
    ));

    // Write in ungrouped eu-west -> zero background replication.
    let (eu_id, _) = eu_west.put_data(b"eu-only-blob").unwrap();
    let eu_report = eu_west.flush_replication(Duration::from_secs(5)).unwrap();
    assert!(eu_report.drained);
    assert_eq!(eu_report.stats.enqueued, 0);
    assert_eq!(eu_report.stats.replicated, 0);
    assert!(matches!(
        us_west_raw.get(&eu_id),
        Err(BlobError::NotFound(_))
    ));
    assert!(matches!(
        us_east_raw.get(&eu_id),
        Err(BlobError::NotFound(_))
    ));

    // Verify refresh_existing_on_peer = false skips already-present blobs.
    let us_west_no_refresh = ReplicatedRegionStore::new(
        "us-west",
        Arc::clone(&us_west_raw) as Arc<dyn BlobStore>,
        topo,
        BTreeMap::from([(
            "us-east".to_owned(),
            Arc::clone(&us_east_raw) as Arc<dyn BlobStore>,
        )]),
        ReplicationConfig {
            refresh_existing_on_peer: false,
            ..Default::default()
        },
    )
    .unwrap();
    assert!(us_west_no_refresh.enqueue_blob(us_id).unwrap());
    let nr_report = us_west_no_refresh
        .flush_replication(Duration::from_secs(5))
        .unwrap();
    assert!(nr_report.drained);
    assert_eq!(nr_report.stats.skipped_existing, 1);
    assert_eq!(nr_report.stats.replicated, 0);
}

#[test]
fn blackout_peer_recovery_and_ungrouped_eager_fetch_end_to_end() {
    let mut topo = ReplicationTopology::new();
    topo.add_group("us", ["us-west", "us-east"]).unwrap();

    let us_west_mem = Arc::new(MemoryStore::new());
    let us_east_mem = Arc::new(MemoryStore::new());
    let eu_west_mem = Arc::new(MemoryStore::new());

    let us_west_faulty = Arc::new(FaultyCountingStore::new(
        Arc::clone(&us_west_mem) as Arc<dyn BlobStore>
    ));
    let us_east_faulty = Arc::new(FaultyCountingStore::new(
        Arc::clone(&us_east_mem) as Arc<dyn BlobStore>
    ));

    let us_west = ReplicatedRegionStore::new(
        "us-west",
        Arc::clone(&us_west_faulty) as Arc<dyn BlobStore>,
        topo.clone(),
        BTreeMap::from([
            (
                "us-east".to_owned(),
                Arc::clone(&us_east_faulty) as Arc<dyn BlobStore>,
            ),
            (
                "eu-west".to_owned(),
                Arc::clone(&eu_west_mem) as Arc<dyn BlobStore>,
            ),
        ]),
        ReplicationConfig::default(),
    )
    .unwrap();

    let us_east = ReplicatedRegionStore::new(
        "us-east",
        Arc::clone(&us_east_faulty) as Arc<dyn BlobStore>,
        topo.clone(),
        BTreeMap::from([
            (
                "us-west".to_owned(),
                Arc::clone(&us_west_faulty) as Arc<dyn BlobStore>,
            ),
            (
                "eu-west".to_owned(),
                Arc::clone(&eu_west_mem) as Arc<dyn BlobStore>,
            ),
        ]),
        ReplicationConfig::default(),
    )
    .unwrap();

    let eu_west = ReplicatedRegionStore::new(
        "eu-west",
        Arc::clone(&eu_west_mem) as Arc<dyn BlobStore>,
        topo,
        BTreeMap::from([
            (
                "us-west".to_owned(),
                Arc::clone(&us_west_faulty) as Arc<dyn BlobStore>,
            ),
            (
                "us-east".to_owned(),
                Arc::clone(&us_east_faulty) as Arc<dyn BlobStore>,
            ),
        ]),
        ReplicationConfig::default(),
    )
    .unwrap();

    // Build a real multi-blob snapshot closure in us-west: data blobs + ExtentTree + SnapshotManifest.
    let mem_size = 512 * 1024usize;
    let mut mem_truth = vec![0u8; mem_size];
    fill_pattern(&mut mem_truth[..256 * 1024], 42);
    fill_pattern(&mut mem_truth[384 * 1024..], 99);

    let (fs_data_id, _) = us_west.put_data(b"rootfs-layer-payload").unwrap();
    let (fs_root, _) = us_west
        .put_index(&IndexEnvelope::new(
            IndexKind::ImageIndex,
            vec![fs_data_id],
            b"fs-meta".to_vec(),
        ))
        .unwrap();
    let (mem_tree, _) =
        ExtentTree::write_full(&us_west, &mem_truth, DEFAULT_BLOB_CAP, &[]).unwrap();

    let manifest = SnapshotManifest {
        parts: SnapshotParts::FS_AND_MEMORY,
        mode: SnapshotMode::Full,
        kind: SnapshotKind::Durable,
        family_id: None,
        parent_snapshot: None,
        base_image: None,
        fs_root,
        memory_tree_root: Some(mem_tree.root_blob()),
        memory_size: mem_size as u64,
        gpu_tree_root: None,
        gpu_size: 0,
        schema_epoch: 1,
        arch: 1,
        created_unix_ms: 1_700_000_000_000,
    };
    let (manifest_id, _) = manifest.store_to(&us_west).unwrap();

    // Enqueue full closure in dependency order and flush to us-east.
    let _enqueued = us_west.enqueue_closure(&manifest_id).unwrap();
    let flush = us_west.flush_replication(Duration::from_secs(5)).unwrap();
    assert!(flush.drained);
    assert_eq!(flush.stats.failed, 0);

    // eu-west is ungrouped, so it must NOT have received any blobs yet.
    assert!(eu_west_mem.is_empty());

    // Simulate total blackout of us-west: fence in all peers AND fail every underlying call.
    us_west_faulty.set_always_fail(true);
    us_west_faulty.reset_counts();
    us_east.mark_region_blackout("us-west");
    eu_west.mark_region_blackout("us-west");
    assert!(us_east.is_region_blackout("us-west"));
    assert_eq!(us_east.blackout_regions(), vec!["us-west"]);

    // 1. us-east restores the entire snapshot closure locally with ZERO calls to us-west.
    let restored_manifest = SnapshotManifest::load_from(&us_east, &manifest_id).unwrap();
    assert_eq!(restored_manifest, manifest);
    let restored_tree = ExtentTree::load(
        &us_east,
        restored_manifest.memory_tree_root.unwrap(),
        restored_manifest.memory_size,
    )
    .unwrap();
    let restored_mem = restored_tree.read_bytes(&us_east, 0, mem_size).unwrap();
    assert_eq!(restored_mem, mem_truth);
    assert_eq!(us_east.get(&fs_data_id).unwrap(), b"rootfs-layer-payload");
    assert_eq!(
        us_west_faulty.total_calls(),
        0,
        "us-east must restore from local store with 0 calls to blacked-out us-west"
    );

    // 2. Ungrouped eu-west fetches with origin hint "us-west" (blacked out): must skip
    // us-west immediately, fetch + verify the full closure from us-east, and cache locally.
    us_east_faulty.reset_counts();
    let fetched_count = eu_west
        .fetch_closure_eager(&manifest_id, Some("us-west"))
        .unwrap();
    assert!(fetched_count >= 4, "expected full snapshot closure fetched");
    assert_eq!(
        us_west_faulty.total_calls(),
        0,
        "eu-west must skip blacked-out origin us-west with 0 calls"
    );
    assert!(eu_west.stats().blackout_skips >= fetched_count as u64);
    assert!(eu_west.stats().eager_fetch_hits >= fetched_count as u64);

    // Subsequent reads on eu-west hit local store with ZERO remote calls and ZERO background
    // replications emitted.
    us_east_faulty.reset_counts();
    let eu_manifest = SnapshotManifest::load_from(&eu_west, &manifest_id).unwrap();
    assert_eq!(eu_manifest, manifest);
    let eu_tree = ExtentTree::load(
        &eu_west,
        eu_manifest.memory_tree_root.unwrap(),
        eu_manifest.memory_size,
    )
    .unwrap();
    assert_eq!(
        eu_tree.read_bytes(&eu_west, 0, mem_size).unwrap(),
        mem_truth
    );
    let mut range_buf = vec![0u8; 10];
    eu_west
        .get_range_into(&fs_data_id, 7, &mut range_buf)
        .unwrap();
    assert_eq!(&range_buf, b"layer-payl");
    assert_eq!(
        eu_west
            .fetch_closure_eager(&manifest_id, Some("us-west"))
            .unwrap(),
        0
    );
    assert_eq!(us_east_faulty.total_calls(), 0);
    assert_eq!(us_west_faulty.total_calls(), 0);
    assert_eq!(eu_west.stats().enqueued, 0);
    assert_eq!(eu_west.stats().replicated, 0);

    // 3. Verify blackout recovery backfill via requeue_for_peer.
    us_west_faulty.set_always_fail(false);
    us_east.clear_region_blackout("us-west");
    assert!(!us_east.is_region_blackout("us-west"));

    // Write a new blob in us-east while us-west is fenced, then clear and backfill.
    us_east.mark_region_blackout("us-west");
    let (new_id, _) = us_east.put_data(b"written-during-west-blackout").unwrap();
    let mid_flush = us_east.flush_replication(Duration::from_secs(5)).unwrap();
    assert!(mid_flush.drained);
    assert!(matches!(
        us_west_mem.get(&new_id),
        Err(BlobError::NotFound(_))
    ));

    us_east.clear_region_blackout("us-west");
    assert_eq!(us_east.requeue_for_peer("us-west", &[new_id]).unwrap(), 1);
    let backfill_flush = us_east.flush_replication(Duration::from_secs(5)).unwrap();
    assert!(backfill_flush.drained);
    assert_eq!(
        us_west_mem.get(&new_id).unwrap(),
        b"written-during-west-blackout"
    );
    // Out-of-group peer rejected by requeue_for_peer.
    assert!(matches!(
        us_east.requeue_for_peer("eu-west", &[new_id]),
        Err(BlobError::InvalidConfig(_))
    ));
}

#[test]
fn corrupt_remote_peer_rejected_for_raw_and_framed_blobs() {
    let topo = ReplicationTopology::new();
    let local_mem = Arc::new(MemoryStore::new());
    let corrupt_peer = Arc::new(MemoryStore::new());

    // 1. Tampered raw blob stored under a legitimate BlobId on the remote peer.
    let good_raw = b"authentic raw blob bytes";
    let raw_id = hash_data(good_raw);
    let mut bad_raw = good_raw.to_vec();
    bad_raw[0] ^= 0xff;
    corrupt_peer.put(&raw_id, &bad_raw).unwrap();

    // 2. Valid framed RVFB blob (LZ4) vs tampered framed RVFB blob (header/manifest valid,
    //    leaf payload byte flipped).
    let raw_payload = vec![0xABu8; 128 * 1024]; // 2 leaves at 64 KiB
    let (good_framed_id, _manifest, good_framed_bytes) =
        encode_framed(BlobClass::Data, &raw_payload, DEFAULT_LEAF_SIZE, Codec::Lz4).unwrap();
    corrupt_peer
        .put(&good_framed_id, &good_framed_bytes)
        .unwrap();

    let raw_payload_2 = vec![0xCDu8; 128 * 1024];
    let (tampered_framed_id, _m2, mut tampered_framed_bytes) = encode_framed(
        BlobClass::Data,
        &raw_payload_2,
        DEFAULT_LEAF_SIZE,
        Codec::None,
    )
    .unwrap();
    // Flip the very last byte (inside the second leaf payload, leaving header+manifest intact).
    let last = tampered_framed_bytes.len() - 1;
    tampered_framed_bytes[last] ^= 0x01;
    corrupt_peer
        .put(&tampered_framed_id, &tampered_framed_bytes)
        .unwrap();

    let region = ReplicatedRegionStore::new(
        "eu-west",
        Arc::clone(&local_mem) as Arc<dyn BlobStore>,
        topo,
        BTreeMap::from([(
            "us-east".to_owned(),
            Arc::clone(&corrupt_peer) as Arc<dyn BlobStore>,
        )]),
        ReplicationConfig::default(),
    )
    .unwrap();

    // Tampered raw blob must fail verification and NEVER populate local_store.
    assert!(matches!(
        region.get(&raw_id),
        Err(BlobError::BlobIdMismatch { .. })
    ));
    assert!(local_mem.head(&raw_id).unwrap().is_none());

    // Tampered framed RVFB blob must fail leaf digest verification and NEVER populate local_store.
    assert!(matches!(
        region.get(&tampered_framed_id),
        Err(BlobError::DigestMismatch { .. })
    ));
    assert!(local_mem.head(&tampered_framed_id).unwrap().is_none());

    // Valid framed RVFB blob must pass verification and populate local_store.
    let fetched = region.get(&good_framed_id).unwrap();
    assert_eq!(fetched, good_framed_bytes);
    assert!(local_mem.head(&good_framed_id).unwrap().is_some());
}

#[test]
fn transient_peer_failure_retries_and_converges() {
    let mut topo = ReplicationTopology::new();
    topo.add_group("us", ["us-west", "us-east"]).unwrap();

    let local_mem = Arc::new(MemoryStore::new());
    let peer_mem = Arc::new(MemoryStore::new());
    let peer_faulty = Arc::new(FaultyCountingStore::new(
        Arc::clone(&peer_mem) as Arc<dyn BlobStore>
    ));
    peer_faulty.set_fail_first_puts(2);

    let store = ReplicatedRegionStore::new(
        "us-west",
        local_mem,
        topo,
        BTreeMap::from([(
            "us-east".to_owned(),
            Arc::clone(&peer_faulty) as Arc<dyn BlobStore>,
        )]),
        ReplicationConfig {
            worker_threads: 1,
            max_retries: 4,
            base_retry_backoff: Duration::from_millis(5),
            max_retry_backoff: Duration::from_millis(20),
            ..Default::default()
        },
    )
    .unwrap();

    let (id, _) = store.put_data(b"retry-me-please").unwrap();
    let report = store.flush_replication(Duration::from_secs(5)).unwrap();
    assert!(report.drained);
    assert_eq!(report.stats.replicated, 1);
    assert_eq!(report.stats.failed, 0);
    assert!(report.stats.retried >= 2);
    assert_eq!(peer_mem.get(&id).unwrap(), b"retry-me-please");
}

#[test]
fn enqueue_closure_replicates_data_before_index_in_dependency_order() {
    let mut topo = ReplicationTopology::new();
    topo.add_group("us", ["us-west", "us-east"]).unwrap();

    let local_mem = Arc::new(MemoryStore::new());
    let peer_mem = Arc::new(MemoryStore::new());
    let peer_recorder = Arc::new(FaultyCountingStore::new(
        Arc::clone(&peer_mem) as Arc<dyn BlobStore>
    ));

    // Populate a 3-level DAG directly into local_mem before calling enqueue_closure:
    //   root_idx -> [mid_idx_a, mid_idx_b]
    //   mid_idx_a -> [d1, d2]
    //   mid_idx_b -> [d2, d3]  (d2 shared across both subtrees to verify deduplication)
    let (d1, _) = local_mem.put_data(b"leaf-data-1").unwrap();
    let (d2, _) = local_mem.put_data(b"leaf-data-2-shared").unwrap();
    let (d3, _) = local_mem.put_data(b"leaf-data-3").unwrap();
    let (mid_a, _) = local_mem
        .put_index(&IndexEnvelope::new(
            IndexKind::ExtentTreeNode,
            vec![d1, d2],
            b"mid-a".to_vec(),
        ))
        .unwrap();
    let (mid_b, _) = local_mem
        .put_index(&IndexEnvelope::new(
            IndexKind::ExtentTreeNode,
            vec![d2, d3],
            b"mid-b".to_vec(),
        ))
        .unwrap();
    let (root, _) = local_mem
        .put_index(&IndexEnvelope::new(
            IndexKind::Manifest,
            vec![mid_a, mid_b],
            b"root".to_vec(),
        ))
        .unwrap();

    let store = ReplicatedRegionStore::new(
        "us-west",
        local_mem,
        topo,
        BTreeMap::from([(
            "us-east".to_owned(),
            Arc::clone(&peer_recorder) as Arc<dyn BlobStore>,
        )]),
        ReplicationConfig {
            worker_threads: 1,
            ..Default::default()
        },
    )
    .unwrap();

    let enqueued = store.enqueue_closure(&root).unwrap();
    assert_eq!(enqueued, 6, "3 data + 2 mid index + 1 root index");
    let report = store.flush_replication(Duration::from_secs(5)).unwrap();
    assert!(report.drained);
    assert_eq!(report.stats.replicated, 6);

    let puts = peer_recorder.recorded_puts();
    assert_eq!(puts.len(), 6);

    // Every BlobClass::Data blob must arrive BEFORE any BlobClass::Index blob.
    let first_index_pos = puts
        .iter()
        .position(|id| id.tag.class() == BlobClass::Index)
        .expect("index blobs must be replicated");
    assert_eq!(first_index_pos, 3);
    assert!(puts[..3].iter().all(|id| id.tag.class() == BlobClass::Data));
    assert!(
        puts[3..]
            .iter()
            .all(|id| id.tag.class() == BlobClass::Index)
    );

    // Root index must arrive AFTER both child index blobs.
    let pos = |target: BlobId| puts.iter().position(|id| *id == target).unwrap();
    assert!(pos(mid_a) < pos(root));
    assert!(pos(mid_b) < pos(root));
}

#[test]
fn bounded_queue_drops_excess_and_drop_exits_promptly() {
    let mut topo = ReplicationTopology::new();
    topo.add_group("us", ["us-west", "us-east"]).unwrap();

    let local_mem = Arc::new(MemoryStore::new());
    let (gated_peer, gate) = GatedPutStore::new();

    let store = ReplicatedRegionStore::new(
        "us-west",
        Arc::clone(&local_mem) as Arc<dyn BlobStore>,
        topo,
        BTreeMap::from([(
            "us-east".to_owned(),
            Arc::new(gated_peer) as Arc<dyn BlobStore>,
        )]),
        ReplicationConfig {
            worker_threads: 1,
            max_queue_len: 4,
            ..Default::default()
        },
    )
    .unwrap();

    // Put 20 distinct blobs while the single worker is blocked inside gated_peer.put.
    // Every local commit must succeed without blocking or panicking, and excess entries
    // beyond max_queue_len must be dropped cleanly.
    for i in 0u32..20 {
        let payload = format!("bounded-queue-blob-{i}");
        let (id, _) = store.put_data(payload.as_bytes()).unwrap();
        assert_eq!(local_mem.get(&id).unwrap(), payload.as_bytes());
    }

    let stats = store.stats();
    assert!(
        stats.dropped_queue_full > 0,
        "expected excess enqueues to be dropped when queue is full, got {stats:?}"
    );
    assert!(stats.pending <= 5, "at most 4 queued + 1 in-flight");

    // Release the gate and drop the store while work is still queued: Drop must exit promptly.
    {
        let (lock, cv) = &*gate;
        *lock.lock().unwrap() = true;
        cv.notify_all();
    }
    let start = Instant::now();
    drop(store);
    assert!(
        start.elapsed() < Duration::from_secs(2),
        "Drop took too long: {:?}",
        start.elapsed()
    );
}

#[test]
fn framed_index_blob_rejected_and_falls_back_to_healthy_peer() {
    let topo = ReplicationTopology::new();
    let local_mem = Arc::new(MemoryStore::new());
    let malicious_peer = Arc::new(MemoryStore::new());
    let healthy_peer = Arc::new(MemoryStore::new());

    let (leaf_id, _) = healthy_peer.put_data(b"index-leaf-data").unwrap();
    let envelope = IndexEnvelope::new(IndexKind::ImageIndex, vec![leaf_id], b"meta".to_vec());
    let raw_index_bytes = envelope.encode().unwrap();

    // Encode the index payload with RVFB framing under BlobClass::Index.
    // Its BlobId matches the raw index BlobId, but RVFB framing is forbidden for Index blobs.
    let (framed_idx_id, _manifest, framed_index_bytes) = encode_framed(
        BlobClass::Index,
        &raw_index_bytes,
        DEFAULT_LEAF_SIZE,
        Codec::None,
    )
    .unwrap();
    let (raw_idx_id, _) = healthy_peer.put_index(&envelope).unwrap();
    assert_eq!(framed_idx_id, raw_idx_id);
    malicious_peer
        .put(&framed_idx_id, &framed_index_bytes)
        .unwrap();

    // 1. With only the malicious peer configured, eager fetch must reject RVFB Index bytes
    //    with BlobIdMismatch and MUST NOT poison local_store.
    let isolated_region = ReplicatedRegionStore::new(
        "eu-west",
        Arc::clone(&local_mem) as Arc<dyn BlobStore>,
        topo.clone(),
        BTreeMap::from([(
            "malicious-peer".to_owned(),
            Arc::clone(&malicious_peer) as Arc<dyn BlobStore>,
        )]),
        ReplicationConfig::default(),
    )
    .unwrap();
    assert!(matches!(
        isolated_region.get(&raw_idx_id),
        Err(BlobError::BlobIdMismatch { .. })
    ));
    assert!(local_mem.head(&raw_idx_id).unwrap().is_none());

    // 2. With both peers configured and origin_region pointing at malicious-peer first,
    //    the framed Index blob must be rejected and the read must fall back to healthy-peer.
    let region = ReplicatedRegionStore::new(
        "eu-west",
        Arc::clone(&local_mem) as Arc<dyn BlobStore>,
        topo,
        BTreeMap::from([
            (
                "malicious-peer".to_owned(),
                Arc::clone(&malicious_peer) as Arc<dyn BlobStore>,
            ),
            (
                "healthy-peer".to_owned(),
                Arc::clone(&healthy_peer) as Arc<dyn BlobStore>,
            ),
        ]),
        ReplicationConfig::default(),
    )
    .unwrap();

    let fetched = region
        .get_with_origin(&raw_idx_id, Some("malicious-peer"))
        .unwrap();
    assert_eq!(fetched, raw_index_bytes);
    let (_kind, refs) = IndexEnvelope::parse_refs(&fetched).unwrap();
    assert_eq!(refs, vec![leaf_id]);
    assert_eq!(local_mem.get(&raw_idx_id).unwrap(), raw_index_bytes);
}

/// Store wrapper that delays `BlobClass::Data` puts and records exact start/finish events
/// so multi-worker dependency ordering can be asserted without race conditions.
struct DelayedDataTrackingStore {
    inner: Arc<MemoryStore>,
    data_delay: Duration,
    fail_id: Option<BlobId>,
    events: Mutex<Vec<(&'static str, BlobId)>>,
}

impl DelayedDataTrackingStore {
    fn new(inner: Arc<MemoryStore>, data_delay: Duration, fail_id: Option<BlobId>) -> Self {
        Self {
            inner,
            data_delay,
            fail_id,
            events: Mutex::new(Vec::new()),
        }
    }

    fn events(&self) -> Vec<(&'static str, BlobId)> {
        self.events.lock().unwrap().clone()
    }
}

impl BlobStore for DelayedDataTrackingStore {
    fn put(&self, id: &BlobId, data: &[u8]) -> Result<BlobMeta, BlobError> {
        self.events.lock().unwrap().push(("start", *id));
        if id.tag.class() == BlobClass::Data && !self.data_delay.is_zero() {
            std::thread::sleep(self.data_delay);
        }
        if self.fail_id == Some(*id) {
            return Err(BlobError::InvalidFormat("permanent peer failure".into()));
        }
        let meta = self.inner.put(id, data)?;
        self.events.lock().unwrap().push(("finish", *id));
        Ok(meta)
    }

    fn get(&self, id: &BlobId) -> Result<Vec<u8>, BlobError> {
        self.inner.get(id)
    }

    fn get_range(&self, id: &BlobId, offset: u64, len: usize) -> Result<Vec<u8>, BlobError> {
        self.inner.get_range(id, offset, len)
    }

    fn head(&self, id: &BlobId) -> Result<Option<BlobMeta>, BlobError> {
        self.inner.head(id)
    }

    fn delete(&self, id: &BlobId, expected_version: Option<&str>) -> Result<bool, BlobError> {
        self.inner.delete(id, expected_version)
    }

    fn list(&self, class: Option<BlobClass>) -> Result<Vec<(BlobId, BlobMeta)>, BlobError> {
        self.inner.list(class)
    }
}

#[test]
fn multi_worker_enqueue_closure_enforces_strict_data_before_index_ordering() {
    let mut topo = ReplicationTopology::new();
    topo.add_group("us", ["us-west", "us-east"]).unwrap();

    let local_mem = Arc::new(MemoryStore::new());
    let peer_mem = Arc::new(MemoryStore::new());
    let peer_tracker = Arc::new(DelayedDataTrackingStore::new(
        Arc::clone(&peer_mem),
        Duration::from_millis(40),
        None,
    ));

    let (d1, _) = local_mem.put_data(b"mw-data-1").unwrap();
    let (d2, _) = local_mem.put_data(b"mw-data-2").unwrap();
    let (d3, _) = local_mem.put_data(b"mw-data-3").unwrap();
    let (mid_a, _) = local_mem
        .put_index(&IndexEnvelope::new(
            IndexKind::ExtentTreeNode,
            vec![d1, d2],
            b"mw-mid-a".to_vec(),
        ))
        .unwrap();
    let (mid_b, _) = local_mem
        .put_index(&IndexEnvelope::new(
            IndexKind::ExtentTreeNode,
            vec![d2, d3],
            b"mw-mid-b".to_vec(),
        ))
        .unwrap();
    let (root, _) = local_mem
        .put_index(&IndexEnvelope::new(
            IndexKind::Manifest,
            vec![mid_a, mid_b],
            b"mw-root".to_vec(),
        ))
        .unwrap();

    let store = ReplicatedRegionStore::new(
        "us-west",
        local_mem,
        topo,
        BTreeMap::from([(
            "us-east".to_owned(),
            Arc::clone(&peer_tracker) as Arc<dyn BlobStore>,
        )]),
        ReplicationConfig {
            worker_threads: 4,
            ..Default::default()
        },
    )
    .unwrap();

    let enqueued = store.enqueue_closure(&root).unwrap();
    assert_eq!(enqueued, 6);
    let report = store.flush_replication(Duration::from_secs(5)).unwrap();
    assert!(report.drained);
    assert_eq!(report.remaining, 0);
    assert_eq!(report.stats.pending, 0);
    assert_eq!(report.stats.replicated, 6);
    assert_eq!(report.stats.failed, 0);

    let events = peer_tracker.events();
    let start_pos = |target: BlobId| {
        events
            .iter()
            .position(|&(ev, id)| ev == "start" && id == target)
            .expect("start event recorded")
    };
    let finish_pos = |target: BlobId| {
        events
            .iter()
            .position(|&(ev, id)| ev == "finish" && id == target)
            .expect("finish event recorded")
    };

    // Every prerequisite Data blob must FINISH strictly BEFORE its parent Index blob STARTS.
    assert!(finish_pos(d1) < start_pos(mid_a));
    assert!(finish_pos(d2) < start_pos(mid_a));
    assert!(finish_pos(d2) < start_pos(mid_b));
    assert!(finish_pos(d3) < start_pos(mid_b));
    // Child Index blobs must FINISH strictly BEFORE root Index blob STARTS.
    assert!(finish_pos(mid_a) < start_pos(root));
    assert!(finish_pos(mid_b) < start_pos(root));
}

#[test]
fn enqueue_closure_prevents_dangling_index_on_queue_full_or_dep_failure() {
    // Part A: Queue-full drop of a child data blob prevents parent index from being enqueued.
    {
        let mut topo = ReplicationTopology::new();
        topo.add_group("us", ["us-west", "us-east"]).unwrap();

        let local_mem = Arc::new(MemoryStore::new());
        let (gated_peer, gate) = GatedPutStore::new();
        let peer_inner = Arc::clone(&gated_peer.inner);

        let (d1, _) = local_mem.put_data(b"qf-d1").unwrap();
        let (d2, _) = local_mem.put_data(b"qf-d2").unwrap();
        let (d3, _) = local_mem.put_data(b"qf-d3").unwrap();
        let (root, _) = local_mem
            .put_index(&IndexEnvelope::new(
                IndexKind::Manifest,
                vec![d1, d2, d3],
                b"qf-root".to_vec(),
            ))
            .unwrap();

        let store = ReplicatedRegionStore::new(
            "us-west",
            local_mem,
            topo,
            BTreeMap::from([(
                "us-east".to_owned(),
                Arc::new(gated_peer) as Arc<dyn BlobStore>,
            )]),
            ReplicationConfig {
                worker_threads: 1,
                max_queue_len: 2,
                ..Default::default()
            },
        )
        .unwrap();

        let enqueued = store.enqueue_closure(&root).unwrap();
        assert_eq!(enqueued, 2, "only 2 of 3 data blobs fit in max_queue_len=2");
        assert!(store.stats().dropped_queue_full >= 2);

        {
            let (lock, cv) = &*gate;
            *lock.lock().unwrap() = true;
            cv.notify_all();
        }
        let report = store.flush_replication(Duration::from_secs(5)).unwrap();
        assert!(report.drained);
        assert!(
            peer_inner.head(&root).unwrap().is_none(),
            "dangling parent index must not be replicated when a child data blob was dropped"
        );
    }

    // Part B: Permanent child failure on one peer skips parent index on that peer only.
    {
        let mut topo = ReplicationTopology::new();
        topo.add_group("us", ["us-west", "us-east", "us-central"])
            .unwrap();

        let local_mem = Arc::new(MemoryStore::new());
        let (d1, _) = local_mem.put_data(b"fail-d1").unwrap();
        let (root, _) = local_mem
            .put_index(&IndexEnvelope::new(
                IndexKind::Manifest,
                vec![d1],
                b"fail-root".to_vec(),
            ))
            .unwrap();

        let bad_peer_mem = Arc::new(MemoryStore::new());
        let bad_peer = Arc::new(DelayedDataTrackingStore::new(
            Arc::clone(&bad_peer_mem),
            Duration::ZERO,
            Some(d1),
        ));
        let good_peer_mem = Arc::new(MemoryStore::new());

        let store = ReplicatedRegionStore::new(
            "us-west",
            local_mem,
            topo,
            BTreeMap::from([
                (
                    "us-east".to_owned(),
                    Arc::clone(&bad_peer) as Arc<dyn BlobStore>,
                ),
                (
                    "us-central".to_owned(),
                    Arc::clone(&good_peer_mem) as Arc<dyn BlobStore>,
                ),
            ]),
            ReplicationConfig {
                worker_threads: 2,
                max_retries: 0,
                ..Default::default()
            },
        )
        .unwrap();

        assert_eq!(store.enqueue_closure(&root).unwrap(), 2);
        let report = store.flush_replication(Duration::from_secs(5)).unwrap();
        assert!(report.drained);
        assert!(bad_peer_mem.head(&d1).unwrap().is_none());
        assert!(
            bad_peer_mem.head(&root).unwrap().is_none(),
            "dangling parent index must not be pushed to peer where child failed"
        );
        assert!(good_peer_mem.head(&d1).unwrap().is_some());
        assert!(good_peer_mem.head(&root).unwrap().is_some());
    }
}

/// Faulty peer store whose `get_range` returns a truncated slice shorter than requested `len`.
struct ShortRangePeerStore {
    inner: Arc<MemoryStore>,
}

impl BlobStore for ShortRangePeerStore {
    fn put(&self, id: &BlobId, data: &[u8]) -> Result<BlobMeta, BlobError> {
        self.inner.put(id, data)
    }

    fn get(&self, id: &BlobId) -> Result<Vec<u8>, BlobError> {
        self.inner.get(id)
    }

    fn get_range(&self, id: &BlobId, offset: u64, len: usize) -> Result<Vec<u8>, BlobError> {
        let mut bytes = self.inner.get_range(id, offset, len)?;
        if !bytes.is_empty() {
            bytes.pop();
        }
        Ok(bytes)
    }

    fn head(&self, id: &BlobId) -> Result<Option<BlobMeta>, BlobError> {
        self.inner.head(id)
    }

    fn delete(&self, id: &BlobId, expected_version: Option<&str>) -> Result<bool, BlobError> {
        self.inner.delete(id, expected_version)
    }

    fn list(&self, class: Option<BlobClass>) -> Result<Vec<(BlobId, BlobMeta)>, BlobError> {
        self.inner.list(class)
    }
}

#[test]
fn flush_duration_max_and_mismatched_peer_get_range_do_not_panic() {
    let mut topo = ReplicationTopology::new();
    topo.add_group("us", ["us-west", "us-east"]).unwrap();

    let local_mem = Arc::new(MemoryStore::new());
    let peer_mem = Arc::new(MemoryStore::new());
    let short_peer = Arc::new(ShortRangePeerStore {
        inner: Arc::clone(&peer_mem),
    });

    let (remote_id, _) = peer_mem.put_data(b"0123456789abcdef").unwrap();

    let store = ReplicatedRegionStore::new(
        "us-west",
        local_mem,
        topo,
        BTreeMap::from([(
            "us-east".to_owned(),
            Arc::clone(&short_peer) as Arc<dyn BlobStore>,
        )]),
        ReplicationConfig {
            verify_eager_fetch: false,
            populate_local_on_eager_fetch: false,
            ..Default::default()
        },
    )
    .unwrap();

    // 1. Duration::MAX in flush_replication must never panic on Instant overflow.
    let (_local_id, _) = store.put_data(b"flush-max-duration").unwrap();
    let report = store.flush_replication(Duration::MAX).unwrap();
    assert!(report.drained);
    assert_eq!(report.remaining, 0);
    assert_eq!(report.remaining, report.stats.pending);

    // 2. Mismatched peer get_range length with verify/populate disabled must return Err
    //    (LengthMismatch), never panic on copy_from_slice.
    let err = store.get_range(&remote_id, 2, 8).unwrap_err();
    assert!(
        matches!(
            err,
            BlobError::LengthMismatch {
                expected: 8,
                actual: 7
            }
        ),
        "unexpected error: {err:?}"
    );
    let mut buf = [0u8; 8];
    let err_into = store.get_range_into(&remote_id, 2, &mut buf).unwrap_err();
    assert!(
        matches!(
            err_into,
            BlobError::LengthMismatch {
                expected: 8,
                actual: 7
            }
        ),
        "unexpected error: {err_into:?}"
    );
}
