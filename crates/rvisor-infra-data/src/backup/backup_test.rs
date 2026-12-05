use std::sync::Arc;

use rvisor_blob::{BlobClass, BlobId, BlobStore, MemoryStore, hash_data, hash_index};
use rvisor_protocol::LeaderTerm;

use super::{
    BACKUP_MANIFEST_MAGIC, BACKUP_MANIFEST_VERSION, BackupManifest, BackupObjectStore,
    BlobStoreBackupAdapter, export_service_backup, fetch_and_verify_backup, list_cluster_backups,
    restore_backup_into_service, select_point_in_time_backup, verify_point_in_time_restore_drill,
};
use crate::client::DataClient;
use crate::error::DataError;
use crate::log::LocalWalDataLog;
use crate::proto::{CreateOrOpenReq, ObjectKind};
use crate::server::{DataServer, ListenEndpoint};
use crate::service::{DataService, DataServiceConfig};
use crate::util::{ManualClock, crc32c};

fn sample_manifest() -> BackupManifest {
    let snap = b"RVDS-sample-snapshot-payload";
    let ref_a = hash_data(b"spilled-blob-alpha");
    let ref_b = hash_data(b"spilled-blob-beta");
    BackupManifest {
        cluster_id: "cluster-us-west-01".into(),
        region_name: "us-west".into(),
        region_id: 7,
        taken_at_unix_ms: 1_700_000_001_000,
        last_applied_index: 42,
        last_applied_term: LeaderTerm(3),
        snapshot_blob_id: hash_data(snap),
        snapshot_bytes_len: snap.len() as u64,
        snapshot_crc32c: crc32c(snap),
        // Intentionally unsorted + duplicated to verify deterministic sorting & dedup on encode.
        referenced_blob_ids: vec![ref_b, ref_a, ref_b],
    }
}

fn rewrite_crc(bytes: &mut [u8]) {
    let payload_len = bytes.len() - 4;
    let crc = crc32c(&bytes[..payload_len]);
    bytes[payload_len..].copy_from_slice(&crc.to_le_bytes());
}

#[test]
fn manifest_round_trip_and_deterministic_ref_sorting() {
    let m = sample_manifest();
    let encoded_a = m.encode().expect("encode manifest");
    assert_eq!(&encoded_a[0..4], &BACKUP_MANIFEST_MAGIC);
    assert_eq!(
        u16::from_le_bytes([encoded_a[4], encoded_a[5]]),
        BACKUP_MANIFEST_VERSION
    );

    let decoded = BackupManifest::decode(&encoded_a).expect("decode manifest");
    assert_eq!(decoded.cluster_id, m.cluster_id);
    assert_eq!(decoded.region_name, m.region_name);
    assert_eq!(decoded.region_id, m.region_id);
    assert_eq!(decoded.taken_at_unix_ms, m.taken_at_unix_ms);
    assert_eq!(decoded.last_applied_index, m.last_applied_index);
    assert_eq!(decoded.last_applied_term, m.last_applied_term);
    assert_eq!(decoded.snapshot_blob_id, m.snapshot_blob_id);
    assert_eq!(decoded.snapshot_bytes_len, m.snapshot_bytes_len);
    assert_eq!(decoded.snapshot_crc32c, m.snapshot_crc32c);

    let mut expected_refs = m.referenced_blob_ids.clone();
    expected_refs.sort_unstable();
    expected_refs.dedup();
    assert_eq!(decoded.referenced_blob_ids, expected_refs);

    // Re-encoding the decoded manifest produces byte-identical output.
    let encoded_b = decoded.encode().expect("re-encode manifest");
    assert_eq!(encoded_a, encoded_b);
}

#[test]
fn manifest_rejects_corrupt_magic_version_reserved_trailing_and_crc() {
    let m = sample_manifest();
    let valid = m.encode().expect("encode manifest");

    // 1. Flipped bit without updating CRC -> CRC mismatch.
    let mut bad_crc = valid.clone();
    bad_crc[10] ^= 0x01;
    assert!(matches!(
        BackupManifest::decode(&bad_crc),
        Err(DataError::InvalidFrame(_))
    ));

    // 2. Wrong magic with recomputed CRC.
    let mut bad_magic = valid.clone();
    bad_magic[0..4].copy_from_slice(b"NOPE");
    rewrite_crc(&mut bad_magic);
    assert!(matches!(
        BackupManifest::decode(&bad_magic),
        Err(DataError::InvalidFrame(_))
    ));

    // 3. Unsupported version (!= 1) with recomputed CRC.
    let mut bad_ver = valid.clone();
    bad_ver[4..6].copy_from_slice(&2u16.to_le_bytes());
    rewrite_crc(&mut bad_ver);
    assert!(matches!(
        BackupManifest::decode(&bad_ver),
        Err(DataError::InvalidFrame(_))
    ));

    // 4. Non-zero reserved bits with recomputed CRC.
    let mut bad_res = valid.clone();
    bad_res[6..8].copy_from_slice(&1u16.to_le_bytes());
    rewrite_crc(&mut bad_res);
    assert!(matches!(
        BackupManifest::decode(&bad_res),
        Err(DataError::InvalidFrame(_))
    ));

    // 5. Trailing byte inside CRC-protected payload.
    let mut trailing = valid[..valid.len() - 4].to_vec();
    trailing.push(0xAA);
    let crc = crc32c(&trailing);
    trailing.extend_from_slice(&crc.to_le_bytes());
    assert!(matches!(
        BackupManifest::decode(&trailing),
        Err(DataError::InvalidFrame(_))
    ));

    // 6. Empty cluster_id refused on encode.
    let mut empty_cluster = m;
    empty_cluster.cluster_id.clear();
    assert!(matches!(
        empty_cluster.encode(),
        Err(DataError::InvalidArgument(_))
    ));

    // 7. Truncated buffer refused on decode.
    assert!(matches!(
        BackupManifest::decode(&valid[..16]),
        Err(DataError::InvalidFrame(_))
    ));
}

#[test]
fn point_in_time_selection_boundaries_and_non_rvbk_index_blobs() {
    let mem = Arc::new(MemoryStore::new());
    let store = BlobStoreBackupAdapter::new(Arc::clone(&mem));

    // Seed a non-RVBK index blob sharing the same bucket; listing must ignore it.
    let unrelated = b"RVIX-not-a-backup-manifest";
    let unrelated_id = hash_index(unrelated);
    store
        .put_blob(&unrelated_id, unrelated)
        .expect("put unrelated index blob");

    let snap1 = b"snapshot-payload-t1";
    let snap2 = b"snapshot-payload-t2";
    let t1 = 1_700_000_001_000u64;
    let t2 = 1_700_000_002_000u64;

    let m1 = BackupManifest {
        cluster_id: "cluster-a".into(),
        region_name: "us-west".into(),
        region_id: 1,
        taken_at_unix_ms: t1,
        last_applied_index: 10,
        last_applied_term: LeaderTerm(1),
        snapshot_blob_id: hash_data(snap1),
        snapshot_bytes_len: snap1.len() as u64,
        snapshot_crc32c: crc32c(snap1),
        referenced_blob_ids: Vec::new(),
    };
    let m2 = BackupManifest {
        cluster_id: "cluster-a".into(),
        region_name: "us-west".into(),
        region_id: 1,
        taken_at_unix_ms: t2,
        last_applied_index: 20,
        last_applied_term: LeaderTerm(2),
        snapshot_blob_id: hash_data(snap2),
        snapshot_bytes_len: snap2.len() as u64,
        snapshot_crc32c: crc32c(snap2),
        referenced_blob_ids: Vec::new(),
    };
    let other_cluster = BackupManifest {
        cluster_id: "cluster-b".into(),
        ..m1.clone()
    };

    for m in [&m1, &m2, &other_cluster] {
        let raw = m.encode().expect("encode");
        let id = hash_index(&raw);
        store.put_blob(&id, &raw).expect("put manifest");
    }

    let listed = list_cluster_backups(&store, "cluster-a").expect("list backups");
    assert_eq!(listed.len(), 2);
    assert_eq!(listed[0].1.taken_at_unix_ms, t1);
    assert_eq!(listed[1].1.taken_at_unix_ms, t2);

    // target < T1 -> NotFound
    assert!(matches!(
        select_point_in_time_backup(&store, "cluster-a", t1 - 1),
        Err(DataError::NotFound(_))
    ));

    // target == T1 -> T1
    let (_, sel_eq_t1) = select_point_in_time_backup(&store, "cluster-a", t1).expect("select T1");
    assert_eq!(sel_eq_t1, m1);

    // T1 < target < T2 -> T1
    let (_, sel_mid) =
        select_point_in_time_backup(&store, "cluster-a", t1 + 500).expect("select between T1/T2");
    assert_eq!(sel_mid, m1);

    // target == T2 -> T2
    let (_, sel_eq_t2) = select_point_in_time_backup(&store, "cluster-a", t2).expect("select T2");
    assert_eq!(sel_eq_t2, m2);

    // target > T2 -> T2
    let (_, sel_after) =
        select_point_in_time_backup(&store, "cluster-a", t2 + 9_999).expect("select after T2");
    assert_eq!(sel_after, m2);
}

#[test]
fn corrupt_snapshot_and_missing_spilled_blob_fail_closed() {
    let local_blobs: Arc<dyn BlobStore> = Arc::new(MemoryStore::new());
    let cfg = DataServiceConfig {
        region_name: "us-west".into(),
        region_id: 1,
        blob_spill_threshold: 32,
        ..DataServiceConfig::default()
    };
    let svc = Arc::new(
        DataService::open(
            cfg.clone(),
            Arc::new(LocalWalDataLog::in_memory()),
            Arc::clone(&local_blobs),
            Arc::new(ManualClock::new(10_000)),
        )
        .expect("open service"),
    );
    svc.start_serving().expect("start_serving");

    // Create a dict and write a value > 32 bytes so it spills to local_blobs.
    let server = DataServer::bind(ListenEndpoint::Tcp("127.0.0.1:0".into()), Arc::clone(&svc))
        .expect("bind server")
        .with_reaper(false)
        .spawn();
    let mut client = DataClient::connect(server.bound_addr()).expect("connect client");
    let dict = client
        .create_or_open(&CreateOrOpenReq::named(ObjectKind::Dict, "ns", "d1"))
        .expect("create dict");
    let big_val = vec![0x5Au8; 128];
    client
        .dict_put(
            dict.object_id,
            &[(b"big".as_slice(), big_val.as_slice())],
            true,
        )
        .expect("dict_put spilled");
    drop(client);
    server.shutdown();

    let mem_remote = Arc::new(MemoryStore::new());
    let remote = BlobStoreBackupAdapter::new(Arc::clone(&mem_remote));

    let exported = export_service_backup(
        &svc,
        local_blobs.as_ref(),
        &remote,
        "unit-cluster",
        5,
        LeaderTerm(1),
        1_700_000_001_000,
    )
    .expect("export backup");
    assert_eq!(exported.spilled_blobs_uploaded, 1);
    assert_eq!(exported.manifest.referenced_blob_ids.len(), 1);
    assert_eq!(remote.list_blobs(Some(BlobClass::Index)).unwrap().len(), 1);

    // Happy-path restore into a fresh service + fresh blob store via verify_point_in_time_restore_drill.
    let target_blobs: Arc<dyn BlobStore> = Arc::new(MemoryStore::new());
    let target_svc = DataService::open(
        cfg.clone(),
        Arc::new(LocalWalDataLog::in_memory()),
        Arc::clone(&target_blobs),
        Arc::new(ManualClock::new(10_000)),
    )
    .expect("open target service");
    let report = verify_point_in_time_restore_drill(
        &remote,
        "unit-cluster",
        1_700_000_001_500,
        &target_svc,
        target_blobs.as_ref(),
        None,
    )
    .expect("restore drill");
    assert_eq!(report.manifest_blob_id, exported.manifest_blob_id);
    assert_eq!(report.restored_index, 5);
    assert_eq!(report.restored_term, LeaderTerm(1));
    assert_eq!(report.spilled_blobs_restored, 1);
    assert!(
        target_blobs
            .get(&exported.manifest.referenced_blob_ids[0])
            .is_ok()
    );

    // 1. Corrupt 1 byte of the snapshot blob -> must fail closed with InvalidFrame.
    let mut corrupted_snap = remote
        .get_blob(&exported.manifest.snapshot_blob_id)
        .expect("get snap");
    corrupted_snap[0] ^= 0xFF;
    remote
        .put_blob(&exported.manifest.snapshot_blob_id, &corrupted_snap)
        .expect("overwrite with corrupt bytes");
    let err = fetch_and_verify_backup(&remote, &exported.manifest)
        .expect_err("corrupt snapshot must fail closed");
    assert!(matches!(err, DataError::InvalidFrame(_)));

    // Restore valid snapshot bytes, then delete the referenced spilled blob -> NotFound.
    let valid_snap = svc.encode_snapshot(5, LeaderTerm(1)).expect("re-encode");
    remote
        .put_blob(&exported.manifest.snapshot_blob_id, &valid_snap)
        .expect("restore valid snap");
    let spilled_id: BlobId = exported.manifest.referenced_blob_ids[0];
    assert!(remote.delete_blob(&spilled_id).expect("delete spilled"));

    let target_blobs2: Arc<dyn BlobStore> = Arc::new(MemoryStore::new());
    let target_svc2 = DataService::open(
        cfg,
        Arc::new(LocalWalDataLog::in_memory()),
        Arc::clone(&target_blobs2),
        Arc::new(ManualClock::new(10_000)),
    )
    .expect("open target2");
    let err = restore_backup_into_service(
        &remote,
        &exported.manifest,
        &target_svc2,
        target_blobs2.as_ref(),
    )
    .expect_err("missing spilled blob must fail closed");
    assert!(matches!(err, DataError::NotFound(_)));
}
