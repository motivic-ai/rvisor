use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use super::*;
use crate::functions::{
    FunctionPoolError, FunctionPoolRecord, FunctionPoolStore, FunctionPoolUpdate,
};

#[test]
fn stored_runtime_byte_of_the_vivid_function_runtime_is_refused() {
    assert_eq!(runtime_from_byte(1).ok(), Some(JobRuntime::Bare));
    let err = runtime_from_byte(runtime_to_byte(JobRuntime::Vivid)).unwrap_err();
    assert!(
        err.to_string().contains("`vivid` runs sandboxes only"),
        "{err}"
    );
}

struct ToggleBacking {
    inner: MemoryFunctionBacking,
    down: AtomicBool,
    inject_cas_miss: AtomicUsize,
}

impl ToggleBacking {
    fn new() -> Self {
        Self {
            inner: MemoryFunctionBacking::new(),
            down: AtomicBool::new(false),
            inject_cas_miss: AtomicUsize::new(0),
        }
    }
}

impl FunctionStoreBacking for ToggleBacking {
    fn load_all(&self) -> Result<Vec<(String, Vec<u8>)>, FunctionBackingError> {
        if self.down.load(Ordering::Acquire) {
            return Err(FunctionBackingError::Unavailable("down".to_owned()));
        }
        self.inner.load_all()
    }

    fn get(&self, key: &str) -> Result<Option<Vec<u8>>, FunctionBackingError> {
        if self.down.load(Ordering::Acquire) {
            return Err(FunctionBackingError::Unavailable("down".to_owned()));
        }
        self.inner.get(key)
    }

    fn cas(
        &self,
        key: &str,
        expected: Option<&[u8]>,
        new_value: Option<&[u8]>,
    ) -> Result<(), FunctionBackingError> {
        if self.down.load(Ordering::Acquire) {
            return Err(FunctionBackingError::Unavailable("down".to_owned()));
        }
        let remaining = self.inject_cas_miss.load(Ordering::Acquire);
        if remaining > 0
            && self
                .inject_cas_miss
                .compare_exchange(
                    remaining,
                    remaining - 1,
                    Ordering::AcqRel,
                    Ordering::Acquire,
                )
                .is_ok()
        {
            let current = self.inner.get(key)?;
            return Err(FunctionBackingError::CasMismatch { current });
        }
        self.inner.cas(key, expected, new_value)
    }
}

fn sample_entry() -> FunctionPoolEntry {
    let mut current = FunctionPoolRecord::new(42, "infer-gpu", 202);
    current.revision = 2;
    current.image = Some("registry.local/infer:v2".to_owned());
    current.spec_digest = Some("sha256:".to_owned() + &"ab".repeat(32));
    current.shape_class = 3;
    current.cpu_millis = 2000;
    current.memory_mib = 4096;
    current.tier = JobTier::OnDemand;
    current.runtime = JobRuntime::Rvisor;
    current.target_concurrency = 4;
    current.max_concurrency = 8;
    current.min_replicas = 1;
    current.max_replicas = 32;
    current.buffer_replicas = 2;
    current.scaleup_window_ms = 5_000;
    current.scaledown_window_ms = 120_000;
    current.stale_after_ms = 15_000;
    current.queue_age_target_ms = Some(750);
    current.max_queued = Some(500);
    current.init_snapshot = true;
    current.init_snapshot_id = Some(rvisor_common::id::format_opaque_id_u64(
        rvisor_common::id::ID_PREFIX_SNAP,
        0x1234_5678,
    ));
    current.base_snapshot_id = Some(rvisor_common::id::format_opaque_id_u64(
        rvisor_common::id::ID_PREFIX_SNAP,
        0x0000_0042,
    ));
    current.service_id = Some("svc-infer-gpu".to_owned());
    current.default_variant = Some("llama-8b".to_owned());
    current.variant_rules = vec![
        VariantRuleSpec::HeaderExact {
            header_name: "X-Model".to_owned(),
            value: "llama-70b".to_owned(),
            variant: "llama-70b".to_owned(),
        },
        VariantRuleSpec::HeaderDispatch {
            header_name: "X-Rvisor-Variant".to_owned(),
        },
        VariantRuleSpec::PathPrefix {
            prefix: "/llama-70b".to_owned(),
            strip_prefix: true,
            variant: "llama-70b".to_owned(),
        },
    ];
    current.variants = vec![
        VariantPoolSpec {
            variant: "llama-70b".to_owned(),
            template_name: "infer-gpu".to_owned(),
            tenant_id: 42,
            service_id: "svc-infer-gpu--llama-70b".to_owned(),
            init_snapshot: true,
            init_snapshot_id: Some(rvisor_common::id::format_opaque_id_u64(
                rvisor_common::id::ID_PREFIX_SNAP,
                0x0000_0070,
            )),
            env: BTreeMap::from([("MODEL_ID".to_owned(), "llama-70b".to_owned())]),
            gpu_kind: Some("h100".to_owned()),
            gpu_count: 4,
            created_at_unix_ms: 1_700_000_000_100,
            updated_at_unix_ms: 1_700_000_000_200,
        },
        VariantPoolSpec {
            variant: "llama-8b".to_owned(),
            template_name: "infer-gpu".to_owned(),
            tenant_id: 42,
            service_id: "svc-infer-gpu--llama-8b".to_owned(),
            init_snapshot: true,
            init_snapshot_id: None,
            env: BTreeMap::from([("MODEL_ID".to_owned(), "llama-8b".to_owned())]),
            gpu_kind: Some("a100".to_owned()),
            gpu_count: 1,
            created_at_unix_ms: 1_700_000_000_100,
            updated_at_unix_ms: 1_700_000_000_100,
        },
    ];
    current.created_at_unix_ms = 1_700_000_000_000;
    current.updated_at_unix_ms = 1_700_000_010_000;

    let rev1 = StoredRevision {
        meta: FunctionRevision {
            revision: 1,
            image: Some("registry.local/infer:v1".to_owned()),
            spec_digest: None,
            init_snapshot_id: None,
            queue_object_id: 201,
            created_at_unix_ms: 1_700_000_000_000,
        },
        replicas: vec![
            TrackedReplica {
                job_id: JobId {
                    shard: 1,
                    sequence: 10,
                },
                stopping: true,
                terminate_delivered: true,
            },
            TrackedReplica {
                job_id: JobId {
                    shard: 2,
                    sequence: 99,
                },
                stopping: false,
                terminate_delivered: false,
            },
        ],
        pending_slots: vec![3, 4],
        desired_replicas: 0,
        next_replica_slot: 5,
        admission_hold_until_unix_ms: 1_700_000_030_000,
    };
    let rev2 = StoredRevision {
        meta: FunctionRevision {
            revision: 2,
            image: current.image.clone(),
            spec_digest: current.spec_digest.clone(),
            init_snapshot_id: current.init_snapshot_id.clone(),
            queue_object_id: 202,
            created_at_unix_ms: 1_700_000_010_000,
        },
        replicas: vec![TrackedReplica {
            job_id: JobId {
                shard: 0,
                sequence: 1,
            },
            stopping: true,
            terminate_delivered: false,
        }],
        pending_slots: vec![0],
        desired_replicas: 3,
        next_replica_slot: 2,
        admission_hold_until_unix_ms: 1_700_000_040_000,
    };
    FunctionPoolEntry {
        generation: 7,
        slot_seed: [0x5au8; 16],
        current,
        highest_revision: 3,
        revisions: BTreeMap::from([(1, rev1), (2, rev2)]),
    }
}

#[test]
fn codec_round_trips_minimal_and_full_entries() {
    let full = sample_entry();
    let bytes = encode_entry(&full).unwrap();
    let decoded = decode_entry(&bytes).unwrap();
    assert_eq!(decoded, full);
    assert_eq!(encode_entry(&decoded).unwrap(), bytes);

    let mut min_rec = FunctionPoolRecord::new(0, "a", 1);
    min_rec.spec_digest = Some("cd".repeat(32));
    let min_entry = FunctionPoolEntry {
        generation: 1,
        slot_seed: [0u8; 16],
        highest_revision: 1,
        revisions: BTreeMap::from([(
            1,
            StoredRevision::new(FunctionRevision {
                revision: 1,
                image: None,
                spec_digest: min_rec.spec_digest.clone(),
                init_snapshot_id: None,
                queue_object_id: 1,
                created_at_unix_ms: 0,
            }),
        )]),
        current: min_rec,
    };
    let min_bytes = encode_entry(&min_entry).unwrap();
    assert_eq!(decode_entry(&min_bytes).unwrap(), min_entry);
}

#[test]
fn codec_rejects_every_truncation_and_trailing_bytes() {
    let bytes = encode_entry(&sample_entry()).unwrap();
    for len in 0..bytes.len() {
        assert!(
            decode_entry(&bytes[..len]).is_err(),
            "expected truncation at {len} bytes to fail"
        );
    }
    let mut with_trailing = bytes.clone();
    with_trailing.push(0);
    assert!(decode_entry(&with_trailing).is_err());
}

#[test]
fn codec_rejects_bad_magic_unknown_version_and_invalid_tags() {
    let bytes = encode_entry(&sample_entry()).unwrap();

    // Bad magic.
    let mut bad_magic = bytes.clone();
    bad_magic[0] = b'X';
    assert!(decode_entry(&bad_magic).is_err());

    // Unsupported versions (0, 1, 2, 3, and 5).
    for bad_ver in [0u16, 1u16, 2u16, 3u16, 5u16, u16::MAX] {
        let mut v = bytes.clone();
        v[4..6].copy_from_slice(&bad_ver.to_le_bytes());
        assert!(decode_entry(&v).is_err(), "version {bad_ver} must fail");
    }

    // Unknown replica flag bit and invalid flag combination (terminate_delivered without stopping).
    // Trailing bytes of sample_entry: rev2 replica (11 B) + pending_slot_count (4 B) + 1 slot (8 B).
    let rev2_flags_pos = bytes.len() - (4 + ENCODED_PENDING_SLOT_BYTES) - 1;
    for bad_flags in [0x02u8, 0x04u8, 0xffu8] {
        let mut bad_flag = bytes.clone();
        bad_flag[rev2_flags_pos] = bad_flags;
        assert!(
            decode_entry(&bad_flag).is_err(),
            "flags 0x{bad_flags:02x} must fail"
        );
    }

    // Oversized string length.
    let mut too_long = sample_entry();
    too_long.current.image = Some("a".repeat(MAX_ENCODED_STRING_LEN + 1));
    assert!(encode_entry(&too_long).is_err());

    // Unsorted, duplicate, or out-of-range pending slots rejected on encode and decode.
    let mut unsorted_pending = sample_entry();
    unsorted_pending
        .revisions
        .get_mut(&1)
        .unwrap()
        .pending_slots = vec![4, 3];
    assert!(encode_entry(&unsorted_pending).is_err());

    let mut dup_pending = sample_entry();
    dup_pending.revisions.get_mut(&1).unwrap().pending_slots = vec![3, 3];
    assert!(encode_entry(&dup_pending).is_err());

    let mut oob_pending = sample_entry();
    oob_pending.revisions.get_mut(&1).unwrap().pending_slots = vec![5];
    assert!(encode_entry(&oob_pending).is_err());

    // Forge pending_slot >= next_replica_slot directly in wire bytes.
    let mut bad_pending_slot = bytes.clone();
    let last_slot_pos = bad_pending_slot.len() - ENCODED_PENDING_SLOT_BYTES;
    bad_pending_slot[last_slot_pos..].copy_from_slice(&2u64.to_le_bytes());
    assert!(decode_entry(&bad_pending_slot).is_err());

    // Forge pending_slot_count exceeding MAX_ENCODED_REPLICAS_PER_REVISION.
    let mut bad_pending_count = bytes.clone();
    let pending_count_pos = bad_pending_count.len() - ENCODED_PENDING_SLOT_BYTES - 4;
    let over_pending = (MAX_ENCODED_REPLICAS_PER_REVISION as u32) + 1;
    bad_pending_count[pending_count_pos..pending_count_pos + 4]
        .copy_from_slice(&over_pending.to_le_bytes());
    assert!(decode_entry(&bad_pending_count).is_err());

    // Oversized revision count.
    let mut raw_too_many_revs = Vec::new();
    let entry = sample_entry();
    let encoded = encode_entry(&entry).unwrap();
    // Flip revision_count to MAX_FUNCTION_REVISIONS + 1 by rebuilding with a forged header.
    let mut minimal = entry.clone();
    minimal.revisions.remove(&1);
    let min_enc = encode_entry(&minimal).unwrap();
    // Locate the single revision's start by finding the u16 revision_count (= 1) just before
    // revision 2's u64 (= 2).
    let rev_count_offset = min_enc
        .windows(10)
        .position(|w| w == [1, 0, 2, 0, 0, 0, 0, 0, 0, 0])
        .unwrap();
    raw_too_many_revs.extend_from_slice(&min_enc);
    let over = (MAX_FUNCTION_REVISIONS as u16) + 1;
    raw_too_many_revs[rev_count_offset..rev_count_offset + 2].copy_from_slice(&over.to_le_bytes());
    assert!(decode_entry(&raw_too_many_revs).is_err());

    // Forged replica_count exceeding MAX_ENCODED_REPLICAS_PER_REVISION.
    let mut bad_rep_count = encoded.clone();
    let rep_count_pos =
        bad_rep_count.len() - (4 + ENCODED_PENDING_SLOT_BYTES) - ENCODED_REPLICA_BYTES - 4;
    let over_reps = (MAX_ENCODED_REPLICAS_PER_REVISION as u32) + 1;
    bad_rep_count[rep_count_pos..rep_count_pos + 4].copy_from_slice(&over_reps.to_le_bytes());
    assert!(decode_entry(&bad_rep_count).is_err());
}

#[test]
fn codec_rejects_unsorted_revisions_and_missing_current_revision() {
    let mut entry = sample_entry();
    let bytes = encode_entry(&entry).unwrap();
    // Swap the revision numbers (1 and 2) in-place to break strictly ascending order:
    // locate revision 1's u64 (1) right after revision_count u16 (2).
    let rev_count_pos = bytes
        .windows(10)
        .position(|w| w == [2, 0, 1, 0, 0, 0, 0, 0, 0, 0])
        .unwrap();
    let mut unsorted = bytes.clone();
    unsorted[rev_count_pos + 2..rev_count_pos + 10].copy_from_slice(&2u64.to_le_bytes());
    assert!(decode_entry(&unsorted).is_err());

    // Current revision not present in retained revisions.
    entry.current.revision = 3;
    let bad_cur_bytes = encode_entry(&entry).unwrap();
    assert!(decode_entry(&bad_cur_bytes).is_err());
}

#[test]
fn seam_retries_cas_mismatch_and_degrades_on_unavailable() {
    let backing = Arc::new(ToggleBacking::new());
    let store = FunctionPoolStore::with_backing(backing.clone(), None);

    let mut rec = FunctionPoolRecord::new(7, "fn-a", 10);
    rec.image = Some("img:v1".to_owned());
    store.create(rec).unwrap();

    // Inject 3 spurious CAS mismatches; update must retry and succeed.
    backing.inject_cas_miss.store(3, Ordering::Release);
    let updated = store
        .update(
            7,
            "fn-a",
            FunctionPoolUpdate {
                min_replicas: Some(2),
                ..Default::default()
            },
        )
        .unwrap();
    assert_eq!(updated.min_replicas, 2);
    assert_eq!(backing.inject_cas_miss.load(Ordering::Acquire), 0);
    assert!(store.stale_cache_age_ms().is_none());

    // Take backing down: mutations return Unavailable; reads still serve cache with age.
    backing.down.store(true, Ordering::Release);
    let err = store
        .update(
            7,
            "fn-a",
            FunctionPoolUpdate {
                min_replicas: Some(3),
                ..Default::default()
            },
        )
        .unwrap_err();
    assert!(matches!(err, FunctionPoolError::Unavailable(_)));
    assert!(store.stale_cache_age_ms().is_some());
    assert_eq!(store.get(7, "fn-a").unwrap().min_replicas, 2);

    // Bring backing back up and poll: degraded clears and mutations succeed.
    backing.down.store(false, Ordering::Release);
    assert!(store.poll_now());
    assert!(store.stale_cache_age_ms().is_none());
    let updated = store
        .update(
            7,
            "fn-a",
            FunctionPoolUpdate {
                min_replicas: Some(3),
                ..Default::default()
            },
        )
        .unwrap();
    assert_eq!(updated.min_replicas, 3);
}

#[test]
fn seam_exhausted_cas_retries_returns_conflict() {
    let backing = Arc::new(ToggleBacking::new());
    let store = FunctionPoolStore::with_backing(backing.clone(), None);

    let mut rec = FunctionPoolRecord::new(7, "fn-b", 11);
    rec.image = Some("img:v1".to_owned());
    store.create(rec).unwrap();

    backing
        .inject_cas_miss
        .store(MAX_FUNCTION_CAS_RETRIES + 5, Ordering::Release);
    let err = store
        .update(
            7,
            "fn-b",
            FunctionPoolUpdate {
                min_replicas: Some(1),
                ..Default::default()
            },
        )
        .unwrap_err();
    assert!(matches!(err, FunctionPoolError::Conflict(_)));
}

fn temp_dir(label: &str) -> tempfile::TempDir {
    tempfile::Builder::new()
        .prefix(&format!("rvisor-fn-store-test-{label}-"))
        .tempdir()
        .unwrap()
}

fn start_test_data_server(
    dir: &std::path::Path,
    endpoint: rvisor_infra_data::ListenEndpoint,
) -> (rvisor_infra_data::DataServerHandle, String) {
    let log = Arc::new(
        rvisor_infra_data::LocalWalDataLog::open(
            dir.join("wal"),
            rvisor_infra_data::DurabilityMode::WalBuffered,
        )
        .unwrap(),
    );
    let blobs = Arc::new(rvisor_blob::LocalDirStore::open(dir.join("blobs")).unwrap());
    let svc = Arc::new(
        rvisor_infra_data::DataService::open(
            rvisor_infra_data::DataServiceConfig::default(),
            log,
            blobs,
            Arc::new(rvisor_infra_data::SystemClock::new()),
        )
        .unwrap(),
    );
    let server = rvisor_infra_data::DataServer::bind(endpoint, svc).unwrap();
    let addr_spec = match server.bound_addr() {
        rvisor_infra_data::BoundAddress::Tcp(sa) => sa.to_string(),
        #[cfg(unix)]
        rvisor_infra_data::BoundAddress::Unix(p) => format!("unix://{}", p.display()),
    };
    let handle = server.spawn();
    (handle, addr_spec)
}

#[test]
fn data_backing_persists_shares_and_survives_store_restart() {
    let dir = temp_dir("data-share");
    let (handle, addr) = start_test_data_server(
        dir.path(),
        rvisor_infra_data::ListenEndpoint::Tcp("127.0.0.1:0".to_owned()),
    );

    let store_a = FunctionPoolStore::with_backing(
        Arc::new(DataFunctionBacking::new(vec![addr.clone()])),
        None,
    );
    let store_b = FunctionPoolStore::with_backing(
        Arc::new(DataFunctionBacking::new(vec![addr.clone()])),
        None,
    );

    let mut rec = FunctionPoolRecord::new(9, "embed", 77);
    rec.image = Some("img:v1".to_owned());
    let created = store_a.create(rec).unwrap();
    assert_ne!(created.queue_object_id, 0);

    assert!(store_b.poll_now());
    assert_eq!(
        store_b.get(9, "embed").unwrap().queue_object_id,
        created.queue_object_id
    );

    store_b
        .update(
            9,
            "embed",
            FunctionPoolUpdate {
                min_replicas: Some(4),
                ..Default::default()
            },
        )
        .unwrap();

    // A brand-new store (simulated API restart) loads the latest entry at startup.
    let store_restarted =
        FunctionPoolStore::with_backing(Arc::new(DataFunctionBacking::new(vec![addr])), None);
    let loaded = store_restarted.get(9, "embed").unwrap();
    assert_eq!(loaded.min_replicas, 4);
    assert!(store_restarted.stale_cache_age_ms().is_none());

    handle.shutdown();
}

#[cfg(unix)]
#[test]
fn data_backing_starts_degraded_when_down_and_recovers() {
    let dir = temp_dir("data-down");
    let sock_path = dir.path().join("data.sock");
    let addr_spec = format!("unix://{}", sock_path.display());

    // Start store before the data service exists.
    let store =
        FunctionPoolStore::with_backing(Arc::new(DataFunctionBacking::new(vec![addr_spec])), None);
    assert!(store.stale_cache_age_ms().is_some());
    let mut rec = FunctionPoolRecord::new(5, "cold", 88);
    rec.image = Some("img:v1".to_owned());
    assert!(matches!(
        store.create(rec.clone()),
        Err(FunctionPoolError::Unavailable(_))
    ));

    // Bring data service up on the socket; poll recovers and mutations succeed.
    let (handle, _) = start_test_data_server(
        dir.path(),
        rvisor_infra_data::ListenEndpoint::Unix(sock_path),
    );
    assert!(store.poll_now());
    assert!(store.stale_cache_age_ms().is_none());
    let created = store.create(rec).unwrap();
    assert_eq!(created.name, "cold");

    handle.shutdown();
}

#[test]
fn load_all_handles_over_twenty_max_size_entries_through_real_data_server() {
    let dir = temp_dir("max-batch");
    let (handle, addr) = start_test_data_server(
        dir.path(),
        rvisor_infra_data::ListenEndpoint::Tcp("127.0.0.1:0".to_owned()),
    );
    let backing = DataFunctionBacking::new(vec![addr]);

    let max_image = "i".repeat(MAX_ENCODED_STRING_LEN);
    let max_digest = "d".repeat(MAX_ENCODED_STRING_LEN);
    let max_replicas: Vec<TrackedReplica> = (0..MAX_ENCODED_REPLICAS_PER_REVISION as u64)
        .map(|seq| TrackedReplica {
            job_id: JobId {
                shard: 0,
                sequence: seq + 1,
            },
            stopping: seq % 2 == 1,
            terminate_delivered: seq % 2 == 1,
        })
        .collect();
    let max_pending: Vec<u64> = (0..MAX_ENCODED_REPLICAS_PER_REVISION as u64).collect();

    let build_max_entry = |idx: u64| -> FunctionPoolEntry {
        let name = format!("max-pool-{idx:02}");
        let mut rec = FunctionPoolRecord::new(1, &name, 1000 + MAX_FUNCTION_REVISIONS as u64);
        rec.revision = MAX_FUNCTION_REVISIONS as u64;
        rec.image = Some(max_image.clone());
        rec.spec_digest = Some(max_digest.clone());
        rec.max_replicas = MAX_ENCODED_REPLICAS_PER_REVISION as u32;
        let mut revisions = BTreeMap::new();
        for r in 1..=(MAX_FUNCTION_REVISIONS as u64) {
            revisions.insert(
                r,
                StoredRevision {
                    meta: FunctionRevision {
                        revision: r,
                        image: Some(max_image.clone()),
                        spec_digest: Some(max_digest.clone()),
                        init_snapshot_id: None,
                        queue_object_id: 1000 + r,
                        created_at_unix_ms: 1_700_000_000_000 + r,
                    },
                    desired_replicas: MAX_ENCODED_REPLICAS_PER_REVISION as u32,
                    next_replica_slot: MAX_ENCODED_REPLICAS_PER_REVISION as u64,
                    admission_hold_until_unix_ms: 1_700_000_030_000 + r,
                    replicas: max_replicas.clone(),
                    pending_slots: max_pending.clone(),
                },
            );
        }
        FunctionPoolEntry {
            generation: idx + 1,
            slot_seed: [idx as u8; 16],
            current: rec,
            highest_revision: MAX_FUNCTION_REVISIONS as u64,
            revisions,
        }
    };

    let entry_count = 21u64;
    let mut expected_sizes = BTreeMap::new();
    for idx in 0..entry_count {
        let entry = build_max_entry(idx);
        let encoded = encode_entry(&entry).expect("largest valid entry must encode");
        assert!(encoded.len() > 1_000_000, "encoded len={}", encoded.len());
        assert!(encoded.len() <= MAX_ENCODED_ENTRY_BYTES);
        let key = function_store_key(1, &entry.current.name);
        backing
            .cas(&key, None, Some(&encoded))
            .expect("write max entry");
        expected_sizes.insert(key, encoded.len());
    }

    let loaded = backing
        .load_all()
        .expect("load_all must batch >20 max-size entries under MAX_DATA_FRAME_LEN");
    assert_eq!(loaded.len(), entry_count as usize);
    for (key, raw) in loaded {
        assert_eq!(expected_sizes.get(&key).copied(), Some(raw.len()));
        let decoded = decode_entry(&raw).expect("decode max entry");
        assert_eq!(decoded.revisions.len(), MAX_FUNCTION_REVISIONS);
        assert_eq!(
            decoded.revisions[&1].replicas.len(),
            MAX_ENCODED_REPLICAS_PER_REVISION
        );
        assert_eq!(
            decoded.revisions[&1].pending_slots.len(),
            MAX_ENCODED_REPLICAS_PER_REVISION
        );
    }

    handle.shutdown();
}

#[test]
fn api_start_fails_on_version_1_entry_in_data_store() {
    let dir = temp_dir("start-v1");
    let (handle, addr) = start_test_data_server(
        dir.path(),
        rvisor_infra_data::ListenEndpoint::Tcp("127.0.0.1:0".to_owned()),
    );
    let backing = DataFunctionBacking::new(vec![addr.clone()]);
    let mut v1_bytes = encode_entry(&sample_entry()).unwrap();
    v1_bytes[4..6].copy_from_slice(&1u16.to_le_bytes());
    backing
        .cas("1/legacy-fn", None, Some(&v1_bytes))
        .expect("seed v1 entry");

    let log = rvisor_infra_log::SharedShardLog::new(rvisor_infra_log::ShardLog::in_memory(
        0,
        rvisor_protocol::LeaderTerm(1),
    ));
    let cfg = crate::ApiConfig::new(
        "127.0.0.1:0".parse().unwrap(),
        crate::ApiBackend::EmbeddedLog(log),
    )
    .with_data_addrs(vec![addr]);

    let res = crate::ApiServer::start(cfg);
    handle.shutdown();

    let err = match res {
        Ok(srv) => {
            drop(srv);
            panic!("ApiServer::start must fail when store contains a version-1 entry");
        }
        Err(err) => err,
    };
    let msg = err.to_string();
    assert!(
        msg.contains("1/legacy-fn"),
        "startup error must name key `1/legacy-fn`: {msg}"
    );
    assert!(
        msg.contains("version 1"),
        "startup error must name version found (1): {msg}"
    );
    assert!(
        msg.to_ascii_lowercase().contains("recreate"),
        "startup error must state the store must be recreated: {msg}"
    );
}
