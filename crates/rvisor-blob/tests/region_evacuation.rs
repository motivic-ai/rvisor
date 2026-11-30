#![forbid(unsafe_code)]

//! Integration tests for repeatable planned region-evacuation closure-copy passes
//! (`evacuate_region_blobs_once`, `evacuate_region_until_converged`, and
//! `ReplicatedRegionStore::evacuate_to_region`).

use std::collections::BTreeMap;
use std::io;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use rvisor_blob::{
    BlobClass, BlobError, BlobId, BlobMeta, BlobStore, Codec, DEFAULT_LEAF_SIZE, EvacuationConfig,
    IndexEnvelope, IndexKind, MemoryStore, ReplicatedRegionStore, ReplicationConfig,
    ReplicationTopology, decode_framed_all, encode_framed, evacuate_region_blobs_once,
    evacuate_region_until_converged, hash_index,
};

/// Destination store wrapper that records every `put` and asserts on every `BlobClass::Index`
/// `put` that ALL referenced children in its `IndexEnvelope` ALREADY exist in the destination.
struct DependencyOrderCheckingStore {
    inner: MemoryStore,
    put_order: Mutex<Vec<BlobId>>,
    fail_head: AtomicBool,
}

impl DependencyOrderCheckingStore {
    fn new() -> Self {
        Self {
            inner: MemoryStore::new(),
            put_order: Mutex::new(Vec::new()),
            fail_head: AtomicBool::new(false),
        }
    }

    fn set_fail_head(&self, fail: bool) {
        self.fail_head.store(fail, Ordering::SeqCst);
    }

    fn put_order(&self) -> Vec<BlobId> {
        self.put_order.lock().unwrap().clone()
    }
}

impl BlobStore for DependencyOrderCheckingStore {
    fn put(&self, id: &BlobId, data: &[u8]) -> Result<BlobMeta, BlobError> {
        if id.tag.class() == BlobClass::Index {
            let (_kind, refs) = IndexEnvelope::parse_refs(data)?;
            for child in &refs {
                assert!(
                    self.inner.head(child)?.is_some(),
                    "dependency-ordering violation: parent index {id:?} written before child {child:?}"
                );
            }
        }
        let meta = self.inner.put(id, data)?;
        self.put_order.lock().unwrap().push(*id);
        Ok(meta)
    }

    fn get(&self, id: &BlobId) -> Result<Vec<u8>, BlobError> {
        self.inner.get(id)
    }

    fn get_range(&self, id: &BlobId, offset: u64, len: usize) -> Result<Vec<u8>, BlobError> {
        self.inner.get_range(id, offset, len)
    }

    fn head(&self, id: &BlobId) -> Result<Option<BlobMeta>, BlobError> {
        if self.fail_head.load(Ordering::SeqCst) {
            return Err(BlobError::Io(io::Error::new(
                io::ErrorKind::ConnectionReset,
                "injected dest head error",
            )));
        }
        self.inner.head(id)
    }

    fn delete(&self, id: &BlobId, expected_version: Option<&str>) -> Result<bool, BlobError> {
        self.inner.delete(id, expected_version)
    }

    fn list(&self, class: Option<BlobClass>) -> Result<Vec<(BlobId, BlobMeta)>, BlobError> {
        self.inner.list(class)
    }
}

/// Wrapper around `MemoryStore` that can be switched into hard failure mode (simulating
/// complete regional blackout) and counts read calls.
struct BlackoutSwitchStore {
    inner: MemoryStore,
    failed: AtomicBool,
    reads: AtomicUsize,
}

impl BlackoutSwitchStore {
    fn new() -> Self {
        Self {
            inner: MemoryStore::new(),
            failed: AtomicBool::new(false),
            reads: AtomicUsize::new(0),
        }
    }

    fn set_failed(&self, failed: bool) {
        self.failed.store(failed, Ordering::SeqCst);
    }

    fn reset_reads(&self) {
        self.reads.store(0, Ordering::SeqCst);
    }

    fn read_count(&self) -> usize {
        self.reads.load(Ordering::SeqCst)
    }

    fn check_ok(&self) -> Result<(), BlobError> {
        if self.failed.load(Ordering::SeqCst) {
            Err(BlobError::Io(io::Error::new(
                io::ErrorKind::ConnectionRefused,
                "region in blackout",
            )))
        } else {
            Ok(())
        }
    }
}

impl BlobStore for BlackoutSwitchStore {
    fn put(&self, id: &BlobId, data: &[u8]) -> Result<BlobMeta, BlobError> {
        self.check_ok()?;
        self.inner.put(id, data)
    }

    fn get(&self, id: &BlobId) -> Result<Vec<u8>, BlobError> {
        self.reads.fetch_add(1, Ordering::SeqCst);
        self.check_ok()?;
        self.inner.get(id)
    }

    fn get_range(&self, id: &BlobId, offset: u64, len: usize) -> Result<Vec<u8>, BlobError> {
        self.reads.fetch_add(1, Ordering::SeqCst);
        self.check_ok()?;
        self.inner.get_range(id, offset, len)
    }

    fn head(&self, id: &BlobId) -> Result<Option<BlobMeta>, BlobError> {
        self.reads.fetch_add(1, Ordering::SeqCst);
        self.check_ok()?;
        self.inner.head(id)
    }

    fn delete(&self, id: &BlobId, expected_version: Option<&str>) -> Result<bool, BlobError> {
        self.check_ok()?;
        self.inner.delete(id, expected_version)
    }

    fn list(&self, class: Option<BlobClass>) -> Result<Vec<(BlobId, BlobMeta)>, BlobError> {
        self.check_ok()?;
        self.inner.list(class)
    }
}

#[test]
fn single_pass_dependency_order_and_idempotency() {
    let source = MemoryStore::new();
    let dest = DependencyOrderCheckingStore::new();

    // Build a diamond DAG:
    //   root -> [child_a, child_b]
    //   child_a -> [shared_leaf, leaf_a]
    //   child_b -> [shared_leaf, leaf_b]
    let (shared_leaf, _) = source.put_data(b"shared leaf data").unwrap();
    let (leaf_a, _) = source.put_data(b"leaf a data").unwrap();
    let (leaf_b, _) = source.put_data(b"leaf b data").unwrap();

    let (child_a, _) = source
        .put_index(&IndexEnvelope::new(
            IndexKind::ExtentTreeNode,
            vec![shared_leaf, leaf_a],
            b"child-a".to_vec(),
        ))
        .unwrap();
    let (child_b, _) = source
        .put_index(&IndexEnvelope::new(
            IndexKind::ExtentTreeNode,
            vec![shared_leaf, leaf_b],
            b"child-b".to_vec(),
        ))
        .unwrap();
    let (root, _) = source
        .put_index(&IndexEnvelope::new(
            IndexKind::Manifest,
            vec![child_a, child_b],
            b"root-manifest".to_vec(),
        ))
        .unwrap();

    let cfg = EvacuationConfig::default();

    // Pass 1 (with duplicate root entry to verify deduplication):
    let pass1 = evacuate_region_blobs_once(&source, &dest, &[root, root], &cfg).unwrap();
    assert_eq!(pass1.roots_inspected, 1);
    assert_eq!(pass1.blobs_inspected, 6);
    assert_eq!(pass1.blobs_copied, 6);
    assert_eq!(pass1.blobs_already_present, 0);
    assert!(pass1.bytes_copied > 0);

    // Verify root was written strictly last.
    let order = dest.put_order();
    assert_eq!(order.len(), 6);
    assert_eq!(*order.last().unwrap(), root);

    // Pass 2: everything is already present in dest, zero new copies.
    let pass2 = evacuate_region_blobs_once(&source, &dest, &[root], &cfg).unwrap();
    assert_eq!(pass2.roots_inspected, 1);
    assert_eq!(pass2.blobs_inspected, 6);
    assert_eq!(pass2.blobs_copied, 0);
    assert_eq!(pass2.blobs_already_present, 6);
    assert_eq!(pass2.bytes_copied, 0);
}

#[test]
fn multi_pass_converges_when_new_roots_arrive_between_passes() {
    let source = MemoryStore::new();
    let dest = DependencyOrderCheckingStore::new();

    let (d1, _) = source.put_data(b"pass-0 leaf").unwrap();
    let (r1, _) = source
        .put_index(&IndexEnvelope::new(IndexKind::Manifest, vec![d1], vec![]))
        .unwrap();

    let (d2, _) = source.put_data(b"pass-1 new leaf").unwrap();
    let (r2, _) = source
        .put_index(&IndexEnvelope::new(
            IndexKind::Manifest,
            vec![d1, d2],
            vec![],
        ))
        .unwrap();

    let cfg = EvacuationConfig {
        max_passes: 5,
        ..EvacuationConfig::default()
    };

    // Pass 0 sees [r1] (copies d1, r1 = 2 blobs).
    // Pass 1 sees [r1, r2] (d1 & r1 already present, copies d2, r2 = 2 blobs).
    // Pass 2 sees [r1, r2] (0 blobs copied -> converged!).
    let report = evacuate_region_until_converged(
        &source,
        &dest,
        |pass| match pass {
            0 => Ok(vec![r1]),
            _ => Ok(vec![r1, r2]),
        },
        &cfg,
    )
    .unwrap();

    assert!(report.converged);
    assert_eq!(report.passes, 3);
    assert_eq!(report.blobs_copied, 4);
    assert_eq!(report.blobs_already_present, 2 + 4);
    assert_eq!(report.blobs_inspected, 2 + 4 + 4);
    assert_eq!(report.roots_inspected, 1 + 2 + 2);
}

#[test]
fn non_convergence_when_new_roots_exceed_max_passes() {
    let source = MemoryStore::new();
    let dest = MemoryStore::new();

    let cfg = EvacuationConfig {
        max_passes: 3,
        ..EvacuationConfig::default()
    };

    let report = evacuate_region_until_converged(
        &source,
        &dest,
        |pass| {
            let payload = format!("brand-new-root-pass-{pass}");
            let (id, _) = source.put_data(payload.as_bytes())?;
            Ok(vec![id])
        },
        &cfg,
    )
    .unwrap();

    assert!(!report.converged);
    assert_eq!(report.passes, 3);
    assert_eq!(report.blobs_copied, 3);
    assert_eq!(report.blobs_already_present, 0);
}

#[test]
fn post_evacuation_blackout_survival_via_replicated_region_store() {
    let store_a_backing = Arc::new(BlackoutSwitchStore::new());
    let store_b_backing = Arc::new(BlackoutSwitchStore::new());

    // Ungrouped regions (no background replication) so evacuation is the ONLY way blobs move.
    let topology = ReplicationTopology::new();
    let mut peers_for_a: BTreeMap<String, Arc<dyn BlobStore>> = BTreeMap::new();
    peers_for_a.insert("region-b".into(), store_b_backing.clone());
    let region_a = ReplicatedRegionStore::new(
        "region-a",
        store_a_backing.clone(),
        topology.clone(),
        peers_for_a,
        ReplicationConfig::default(),
    )
    .unwrap();

    let mut peers_for_b: BTreeMap<String, Arc<dyn BlobStore>> = BTreeMap::new();
    peers_for_b.insert("region-a".into(), store_a_backing.clone());
    let region_b = ReplicatedRegionStore::new(
        "region-b",
        store_b_backing.clone(),
        topology,
        peers_for_b,
        ReplicationConfig::default(),
    )
    .unwrap();

    // Populate a multi-level closure in region-a only.
    let (leaf1, _) = region_a.put_data(b"snapshot page 1").unwrap();
    let (leaf2, _) = region_a.put_data(b"snapshot page 2").unwrap();
    let (tree, _) = region_a
        .put_index(&IndexEnvelope::new(
            IndexKind::ExtentTreeNode,
            vec![leaf1, leaf2],
            b"extent-node".to_vec(),
        ))
        .unwrap();
    let (manifest, _) = region_a
        .put_index(&IndexEnvelope::new(
            IndexKind::Manifest,
            vec![tree],
            b"manifest-payload".to_vec(),
        ))
        .unwrap();

    // Evacuate region-a -> region-b.
    let report = region_a
        .evacuate_to_region(
            "region-b",
            |_| Ok(vec![manifest]),
            &EvacuationConfig::default(),
        )
        .unwrap();
    assert!(report.converged);
    assert_eq!(report.passes, 2);
    assert_eq!(report.blobs_copied, 4);

    // Transition region-a to complete blackout.
    region_b.mark_region_blackout("region-a");
    store_a_backing.set_failed(true);
    store_a_backing.reset_reads();

    // Verify region-b serves the entire evacuated closure locally with zero errors and zero
    // contact with region-a.
    let env_manifest = region_b.get_index(&manifest).unwrap();
    assert_eq!(env_manifest.refs, vec![tree]);
    assert_eq!(env_manifest.payload, b"manifest-payload");

    let env_tree = region_b.get_index(&tree).unwrap();
    assert_eq!(env_tree.refs, vec![leaf1, leaf2]);
    assert_eq!(region_b.get_verified(&leaf1).unwrap(), b"snapshot page 1");
    assert_eq!(region_b.get_verified(&leaf2).unwrap(), b"snapshot page 2");
    assert_eq!(store_a_backing.read_count(), 0);
}

#[test]
fn preserves_rvfb_framed_and_raw_blobs_unchanged() {
    let source = MemoryStore::new();
    let dest = DependencyOrderCheckingStore::new();

    // Highly compressible payload framed as RVFB (LZ4).
    let raw_compressible = vec![0x42u8; 128 * 1024];
    let (framed_id, _manifest, framed_bytes) = encode_framed(
        BlobClass::Data,
        &raw_compressible,
        DEFAULT_LEAF_SIZE,
        Codec::Lz4,
    )
    .unwrap();
    assert!(framed_bytes.len() < raw_compressible.len());
    source.put(&framed_id, &framed_bytes).unwrap();

    // Raw uncompressed data blob.
    let raw_small = b"plain uncompressed data blob";
    let (raw_id, _) = source.put_data(raw_small).unwrap();

    // Root index referencing both.
    let (root, _) = source
        .put_index(&IndexEnvelope::new(
            IndexKind::Manifest,
            vec![framed_id, raw_id],
            b"mixed".to_vec(),
        ))
        .unwrap();

    let pass =
        evacuate_region_blobs_once(&source, &dest, &[root], &EvacuationConfig::default()).unwrap();
    assert_eq!(pass.blobs_copied, 3);

    // Exact raw bytes preserved (RVFB remains compressed, raw remains raw).
    let dest_framed_bytes = dest.get(&framed_id).unwrap();
    assert_eq!(dest_framed_bytes, framed_bytes);
    assert_eq!(
        decode_framed_all(&framed_id, &dest_framed_bytes).unwrap(),
        raw_compressible
    );

    let dest_raw_bytes = dest.get(&raw_id).unwrap();
    assert_eq!(dest_raw_bytes, raw_small);
}

#[test]
fn fail_closed_error_paths() {
    let source = MemoryStore::new();
    let dest = DependencyOrderCheckingStore::new();
    let cfg = EvacuationConfig::default();

    // 1. Invalid config fields.
    assert!(matches!(
        EvacuationConfig {
            max_passes: 0,
            ..cfg
        }
        .validate(),
        Err(BlobError::InvalidConfig(_))
    ));
    assert!(matches!(
        EvacuationConfig {
            max_closure_depth: 0,
            ..cfg
        }
        .validate(),
        Err(BlobError::InvalidConfig(_))
    ));
    assert!(matches!(
        EvacuationConfig {
            max_closure_blobs: 0,
            ..cfg
        }
        .validate(),
        Err(BlobError::InvalidConfig(_))
    ));

    // 2. Missing blob in source.
    let missing_id = rvisor_blob::hash_data(b"does not exist");
    let err = evacuate_region_blobs_once(&source, &dest, &[missing_id], &cfg).unwrap_err();
    assert!(matches!(err, BlobError::NotFound(id) if id == missing_id));

    // 3. Corrupt data blob in source.
    let (good_id, _) = source.put_data(b"original bytes").unwrap();
    source.put(&good_id, b"corrupted bytes").unwrap();
    let err = evacuate_region_blobs_once(&source, &dest, &[good_id], &cfg).unwrap_err();
    assert!(matches!(err, BlobError::BlobIdMismatch { .. }));
    assert!(dest.head(&good_id).unwrap().is_none());

    // 4. Corrupt index blob in source (valid RVIX, wrong digest).
    let (valid_leaf, _) = source.put_data(b"valid leaf").unwrap();
    let env_a = IndexEnvelope::new(IndexKind::Manifest, vec![valid_leaf], b"a".to_vec())
        .encode()
        .unwrap();
    let env_b = IndexEnvelope::new(IndexKind::Manifest, vec![valid_leaf], b"b".to_vec())
        .encode()
        .unwrap();
    let id_a = hash_index(&env_a);
    source.put(&id_a, &env_b).unwrap();
    let err = evacuate_region_blobs_once(&source, &dest, &[id_a], &cfg).unwrap_err();
    assert!(matches!(err, BlobError::BlobIdMismatch { .. }));
    assert!(dest.head(&id_a).unwrap().is_none());

    // 5. Storage error from dest.head fails closed (never swallowed).
    let (clean_leaf, _) = source.put_data(b"clean leaf").unwrap();
    dest.set_fail_head(true);
    let err = evacuate_region_blobs_once(&source, &dest, &[clean_leaf], &cfg).unwrap_err();
    assert!(matches!(err, BlobError::Io(_)));
    dest.set_fail_head(false);

    // 6. Depth cap exceeded (root -> mid -> leaf has depth 2; cap = 1 must reject).
    let (mid, _) = source
        .put_index(&IndexEnvelope::new(
            IndexKind::ExtentTreeNode,
            vec![clean_leaf],
            vec![],
        ))
        .unwrap();
    let (top, _) = source
        .put_index(&IndexEnvelope::new(IndexKind::Manifest, vec![mid], vec![]))
        .unwrap();
    let err = evacuate_region_blobs_once(
        &source,
        &dest,
        &[top],
        &EvacuationConfig {
            max_closure_depth: 1,
            ..cfg
        },
    )
    .unwrap_err();
    assert!(matches!(err, BlobError::InvalidFormat(msg) if msg.contains("max_closure_depth")));

    // 7. Blob count cap exceeded (closure has 3 blobs; cap = 2 must reject).
    let err = evacuate_region_blobs_once(
        &source,
        &dest,
        &[top],
        &EvacuationConfig {
            max_closure_blobs: 2,
            ..cfg
        },
    )
    .unwrap_err();
    assert!(matches!(err, BlobError::InvalidFormat(msg) if msg.contains("max_closure_blobs")));

    // 8. Cycle in index graph (self-loop and 2-node A -> B -> A cycle).
    let id_self = hash_index(b"placeholder-self");
    let self_env = IndexEnvelope::new(IndexKind::Manifest, vec![id_self], vec![])
        .encode()
        .unwrap();
    source.put(&id_self, &self_env).unwrap();
    let err = evacuate_region_blobs_once(&source, &dest, &[id_self], &cfg).unwrap_err();
    assert!(
        matches!(err, BlobError::InvalidFormat(ref msg) if msg.contains("cycle")),
        "expected cycle error, got {err:?}"
    );

    let id_cycle_b = hash_index(b"placeholder-cycle-b");
    let env_cycle_a = IndexEnvelope::new(IndexKind::Manifest, vec![id_cycle_b], vec![])
        .encode()
        .unwrap();
    let id_cycle_a = hash_index(&env_cycle_a);
    let env_cycle_b = IndexEnvelope::new(IndexKind::Manifest, vec![id_cycle_a], vec![])
        .encode()
        .unwrap();
    source.put(&id_cycle_a, &env_cycle_a).unwrap();
    source.put(&id_cycle_b, &env_cycle_b).unwrap();
    let err = evacuate_region_blobs_once(&source, &dest, &[id_cycle_a], &cfg).unwrap_err();
    assert!(
        matches!(err, BlobError::InvalidFormat(ref msg) if msg.contains("cycle")),
        "expected 2-node cycle error, got {err:?}"
    );
}

#[test]
fn replicated_store_refuses_evacuating_to_self_unknown_or_blackout_target() {
    let local = Arc::new(MemoryStore::new());
    let peer_b = Arc::new(MemoryStore::new());
    let mut peers: BTreeMap<String, Arc<dyn BlobStore>> = BTreeMap::new();
    peers.insert("region-b".into(), peer_b);

    let store = ReplicatedRegionStore::new(
        "region-a",
        local,
        ReplicationTopology::new(),
        peers,
        ReplicationConfig::default(),
    )
    .unwrap();
    let cfg = EvacuationConfig::default();

    // Evacuating to self
    let err_self = store
        .evacuate_to_region("region-a", |_| Ok(vec![]), &cfg)
        .unwrap_err();
    assert!(matches!(err_self, BlobError::InvalidConfig(_)));

    // Evacuating to empty or unknown region
    let err_empty = store
        .evacuate_to_region("", |_| Ok(vec![]), &cfg)
        .unwrap_err();
    assert!(matches!(err_empty, BlobError::InvalidConfig(_)));

    let err_unknown = store
        .evacuate_to_region("region-z", |_| Ok(vec![]), &cfg)
        .unwrap_err();
    assert!(matches!(err_unknown, BlobError::InvalidConfig(_)));

    // Evacuating to a target region in blackout
    store.mark_region_blackout("region-b");
    let err_blackout = store
        .evacuate_to_region("region-b", |_| Ok(vec![]), &cfg)
        .unwrap_err();
    assert!(matches!(err_blackout, BlobError::InvalidConfig(_)));

    // Clearing blackout allows evacuation to proceed; entering blackout mid-evacuation aborts.
    store.clear_region_blackout("region-b");
    let (d1, _) = store.put_data(b"mid-evac-blob").unwrap();
    let err_mid = store
        .evacuate_to_region(
            "region-b",
            |pass| {
                if pass == 1 {
                    store.mark_region_blackout("region-b");
                }
                Ok(vec![d1])
            },
            &cfg,
        )
        .unwrap_err();
    assert!(matches!(err_mid, BlobError::InvalidConfig(_)));
}
