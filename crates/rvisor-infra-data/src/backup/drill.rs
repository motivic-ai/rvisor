//! Raft snapshot backup export, point-in-time selection, integrity verification, and
//! full cluster restore drills.

use std::path::Path;
use std::sync::Arc;

use rvisor_blob::{
    BlobClass, BlobError, BlobId, BlobStore, S3RequestCounter, S3RequestCounts, hash_blob,
    hash_data, hash_index,
};
use rvisor_infra_log::raft::{
    ClusterConfig, HardState, PersistRequest, RaftNode, RaftWal, Snapshot, WalDurability,
};
use rvisor_protocol::LeaderTerm;

use crate::error::DataError;
use crate::proto::MAX_BLOB_ROOTS_PAGE;
use crate::raft_log::DataRaftStateMachine;
use crate::service::DataService;
use crate::util::crc32c;

use super::manifest::{BACKUP_MANIFEST_MAGIC, BackupManifest};
use super::store::{BackupObjectStore, map_blob_err};

/// Summary returned after exporting a snapshot backup to a [`BackupObjectStore`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BackupExportResult {
    pub manifest_blob_id: BlobId,
    pub manifest: BackupManifest,
    pub spilled_blobs_uploaded: usize,
}

/// Statistics returned by [`seed_raft_dir_from_backup`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RestoreDrillSeedStats {
    pub restored_index: u64,
    pub restored_term: LeaderTerm,
    pub snapshot_bytes: usize,
    pub spilled_blobs_restored: usize,
}

/// Report returned by [`verify_point_in_time_restore_drill`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RestoreDrillReport {
    pub manifest_blob_id: BlobId,
    pub cluster_id: String,
    pub taken_at_unix_ms: u64,
    pub restored_index: u64,
    pub restored_term: LeaderTerm,
    pub snapshot_bytes: usize,
    pub spilled_blobs_restored: usize,
    pub s3_requests: Option<S3RequestCounts>,
}

/// Collect all live spilled blob roots referenced by `service` by paging through
/// [`DataService::blob_roots_page`] until exhausted, returning a sorted deduplicated list.
pub(crate) fn collect_blob_roots(service: &DataService) -> Vec<BlobId> {
    let mut out = Vec::new();
    let mut after = BlobId::ZERO;
    loop {
        let (page, done) = service.blob_roots_page(after, MAX_BLOB_ROOTS_PAGE);
        if let Some(&last) = page.last() {
            out.extend(page);
            after = last;
        }
        if done {
            break;
        }
    }
    out.sort_unstable();
    out.dedup();
    out
}

/// Verify that `bytes` cryptographically hashes to `expected_id` under its tagged [`BlobClass`].
fn verify_blob_bytes(expected_id: &BlobId, bytes: &[u8]) -> Result<(), DataError> {
    let _alg = expected_id.tag.algorithm().map_err(|err| {
        DataError::InvalidFrame(format!("invalid blob tag for {expected_id:?}: {err}"))
    })?;
    let actual = hash_blob(expected_id.tag.class(), bytes);
    if actual != *expected_id {
        return Err(DataError::InvalidFrame(format!(
            "backup blob integrity mismatch: expected {expected_id:?}, got {actual:?}"
        )));
    }
    Ok(())
}

/// Read a spilled blob from `primary`, optionally falling back to `fallback` on `NotFound`.
fn read_local_blob(
    primary: &dyn BlobStore,
    fallback: Option<&dyn BlobStore>,
    blob_id: &BlobId,
) -> Result<Vec<u8>, DataError> {
    match primary.get(blob_id) {
        Ok(bytes) => Ok(bytes),
        Err(BlobError::NotFound(_)) if fallback.is_some() => fallback
            .expect("checked is_some")
            .get(blob_id)
            .map_err(map_blob_err),
        Err(err) => Err(map_blob_err(err)),
    }
}

#[allow(clippy::too_many_arguments)]
fn upload_backup_artifacts(
    local_blobs: &dyn BlobStore,
    fallback_blobs: Option<&dyn BlobStore>,
    store: &dyn BackupObjectStore,
    cluster_id: &str,
    region_name: String,
    region_id: u32,
    last_applied_index: u64,
    last_applied_term: LeaderTerm,
    taken_at_unix_ms: u64,
    snap_bytes: &[u8],
    mut referenced_blob_ids: Vec<BlobId>,
) -> Result<BackupExportResult, DataError> {
    if cluster_id.is_empty() {
        return Err(DataError::InvalidArgument(
            "backup cluster_id must not be empty".into(),
        ));
    }
    referenced_blob_ids.sort_unstable();
    referenced_blob_ids.dedup();

    let mut spilled_blobs_uploaded = 0usize;
    for blob_id in &referenced_blob_ids {
        let blob_bytes = read_local_blob(local_blobs, fallback_blobs, blob_id)?;
        verify_blob_bytes(blob_id, &blob_bytes)?;
        store.put_blob(blob_id, &blob_bytes)?;
        spilled_blobs_uploaded += 1;
    }

    let snapshot_blob_id = hash_data(snap_bytes);
    let snapshot_crc32c = crc32c(snap_bytes);
    let snapshot_bytes_len = snap_bytes.len() as u64;
    store.put_blob(&snapshot_blob_id, snap_bytes)?;

    let manifest = BackupManifest {
        cluster_id: cluster_id.to_owned(),
        region_name,
        region_id,
        taken_at_unix_ms,
        last_applied_index,
        last_applied_term,
        snapshot_blob_id,
        snapshot_bytes_len,
        snapshot_crc32c,
        referenced_blob_ids,
    };
    let manifest_bytes = manifest.encode()?;
    let manifest_blob_id = hash_index(&manifest_bytes);
    store.put_blob(&manifest_blob_id, &manifest_bytes)?;

    Ok(BackupExportResult {
        manifest_blob_id,
        manifest,
        spilled_blobs_uploaded,
    })
}

/// Export a full `RVDS` v6 snapshot plus all referenced spilled blobs and an `RVBK` v1
/// manifest from a [`DataService`] into `store`.
pub fn export_service_backup(
    service: &DataService,
    local_blobs: &dyn BlobStore,
    store: &dyn BackupObjectStore,
    cluster_id: &str,
    last_applied_index: u64,
    last_applied_term: LeaderTerm,
    taken_at_unix_ms: u64,
) -> Result<BackupExportResult, DataError> {
    let snap_bytes = service.encode_snapshot(last_applied_index, last_applied_term)?;
    let referenced_blob_ids = collect_blob_roots(service);
    let cfg = service.config();
    upload_backup_artifacts(
        local_blobs,
        Some(service.spiller().store().as_ref()),
        store,
        cluster_id,
        cfg.region_name.clone(),
        cfg.region_id,
        last_applied_index,
        last_applied_term,
        taken_at_unix_ms,
        &snap_bytes,
        referenced_blob_ids,
    )
}

/// Export a consistent point-in-time snapshot backup directly from a live
/// `RaftNode<DataRaftStateMachine>`.
///
/// Captures a frozen O(1) snapshot inside `RaftNode::query_state` and runs snapshot encoding,
/// CRC32C, and object-store uploads off the Raft actor thread.
pub fn export_raft_node_backup(
    node: &RaftNode<DataRaftStateMachine>,
    local_blobs: &dyn BlobStore,
    store: &dyn BackupObjectStore,
    cluster_id: &str,
    taken_at_unix_ms: u64,
) -> Result<BackupExportResult, DataError> {
    let (
        last_applied_index,
        last_applied_term,
        region_name,
        region_id,
        frozen,
        referenced_blob_ids,
        sm_blobs,
    ) = node
        .query_state(|sm| {
            let frozen = sm.capture_frozen_snapshot()?;
            let roots = collect_blob_roots(sm.service());
            Ok::<_, DataError>((
                sm.last_applied_index(),
                sm.last_applied_term(),
                sm.service().config().region_name.clone(),
                sm.service().config().region_id,
                frozen,
                roots,
                Arc::clone(sm.service().spiller().store()),
            ))
        })
        .map_err(|err| DataError::InternalError(format!("raft query_state failed: {err}")))??;

    let snap_bytes = frozen.encode()?;
    upload_backup_artifacts(
        local_blobs,
        Some(sm_blobs.as_ref()),
        store,
        cluster_id,
        region_name,
        region_id,
        last_applied_index,
        last_applied_term,
        taken_at_unix_ms,
        &snap_bytes,
        referenced_blob_ids,
    )
}

/// List all verified `RVBK` v1 backups for `cluster_id` in `store`, sorted ascending by
/// `(taken_at_unix_ms, last_applied_index, last_applied_term)`.
///
/// Non-`RVBK` index blobs sharing the same bucket are ignored; any blob starting with
/// `RVBK` that fails SHA-256 content-addressing or CRC32C/schema validation returns an error
/// so tampered manifests are never silently skipped.
pub fn list_cluster_backups(
    store: &dyn BackupObjectStore,
    cluster_id: &str,
) -> Result<Vec<(BlobId, BackupManifest)>, DataError> {
    let index_ids = store.list_blobs(Some(BlobClass::Index))?;
    let mut out = Vec::new();
    for id in index_ids {
        let raw = store.get_blob(&id)?;
        if !raw.starts_with(&BACKUP_MANIFEST_MAGIC) {
            continue;
        }
        let actual_id = hash_index(&raw);
        if actual_id != id {
            return Err(DataError::InvalidFrame(format!(
                "backup manifest integrity mismatch: expected {id:?}, got {actual_id:?}"
            )));
        }
        let manifest = BackupManifest::decode(&raw)?;
        if manifest.cluster_id == cluster_id {
            out.push((id, manifest));
        }
    }
    out.sort_unstable_by(|(id_a, a), (id_b, b)| {
        (
            a.taken_at_unix_ms,
            a.last_applied_index,
            a.last_applied_term.0,
            id_a,
        )
            .cmp(&(
                b.taken_at_unix_ms,
                b.last_applied_index,
                b.last_applied_term.0,
                id_b,
            ))
    });
    Ok(out)
}

/// Select the latest backup for `cluster_id` with `taken_at_unix_ms <= target_unix_ms`.
///
/// Returns [`DataError::NotFound`] if no backup exists at or before `target_unix_ms`.
pub fn select_point_in_time_backup(
    store: &dyn BackupObjectStore,
    cluster_id: &str,
    target_unix_ms: u64,
) -> Result<(BlobId, BackupManifest), DataError> {
    let backups = list_cluster_backups(store, cluster_id)?;
    backups
        .into_iter()
        .rev()
        .find(|(_, m)| m.taken_at_unix_ms <= target_unix_ms)
        .ok_or_else(|| {
            DataError::NotFound(format!(
                "no backup found for cluster '{cluster_id}' at or before {target_unix_ms}"
            ))
        })
}

/// Verified snapshot payload bytes paired with its verified referenced spilled blobs.
pub type VerifiedBackupData = (Vec<u8>, Vec<(BlobId, Vec<u8>)>);

/// Fetch and cryptographically verify the snapshot payload and every referenced spilled blob
/// named by `manifest`.
pub fn fetch_and_verify_backup(
    store: &dyn BackupObjectStore,
    manifest: &BackupManifest,
) -> Result<VerifiedBackupData, DataError> {
    let snap_bytes = store.get_blob(&manifest.snapshot_blob_id)?;
    if snap_bytes.len() as u64 != manifest.snapshot_bytes_len {
        return Err(DataError::InvalidFrame(format!(
            "backup snapshot length mismatch: expected {}, got {}",
            manifest.snapshot_bytes_len,
            snap_bytes.len()
        )));
    }
    let actual_snap_id = hash_data(&snap_bytes);
    if actual_snap_id != manifest.snapshot_blob_id {
        return Err(DataError::InvalidFrame(format!(
            "backup snapshot SHA-256 mismatch: expected {:?}, got {actual_snap_id:?}",
            manifest.snapshot_blob_id
        )));
    }
    let actual_crc = crc32c(&snap_bytes);
    if actual_crc != manifest.snapshot_crc32c {
        return Err(DataError::InvalidFrame(format!(
            "backup snapshot CRC32C mismatch: expected {:#010x}, got {actual_crc:#010x}",
            manifest.snapshot_crc32c
        )));
    }

    let mut spilled = Vec::with_capacity(manifest.referenced_blob_ids.len());
    for blob_id in &manifest.referenced_blob_ids {
        let blob_bytes = store.get_blob(blob_id)?;
        verify_blob_bytes(blob_id, &blob_bytes)?;
        spilled.push((*blob_id, blob_bytes));
    }

    Ok((snap_bytes, spilled))
}

/// Fetch, verify, and restore `manifest` into a stopped [`DataService`] and its `target_blobs`
/// store, returning `(last_applied_index, last_applied_term)`.
pub fn restore_backup_into_service(
    store: &dyn BackupObjectStore,
    manifest: &BackupManifest,
    target_service: &DataService,
    target_blobs: &dyn BlobStore,
) -> Result<(u64, LeaderTerm), DataError> {
    let (snap_bytes, spilled) = fetch_and_verify_backup(store, manifest)?;
    for (blob_id, blob_bytes) in spilled {
        target_blobs
            .put(&blob_id, &blob_bytes)
            .map_err(map_blob_err)?;
    }
    target_service.restore_snapshot(&snap_bytes)
}

/// Seed a fresh Raft WAL/snapshot directory (`raft_state_dir`) and `target_blobs` store from a
/// verified backup manifest so a new Raft cluster can boot directly at the backed-up state.
pub fn seed_raft_dir_from_backup(
    store: &dyn BackupObjectStore,
    manifest: &BackupManifest,
    raft_state_dir: &Path,
    cluster_config: ClusterConfig,
    target_blobs: &dyn BlobStore,
) -> Result<RestoreDrillSeedStats, DataError> {
    let (snap_bytes, spilled) = fetch_and_verify_backup(store, manifest)?;
    let spilled_blobs_restored = spilled.len();
    for (blob_id, blob_bytes) in spilled {
        target_blobs
            .put(&blob_id, &blob_bytes)
            .map_err(map_blob_err)?;
    }
    let snapshot_bytes = snap_bytes.len();

    let (mut wal, _recovered) = RaftWal::open_and_recover(raft_state_dir, WalDurability::Fdatasync)
        .map_err(|err| DataError::Io(format!("open RaftWal for backup restore: {err}")))?;
    wal.apply_persist_group(&[PersistRequest {
        persist_id: 1,
        hard_state: Some(HardState {
            term: manifest.last_applied_term,
            voted_for: None,
        }),
        truncate_after: None,
        entries: Vec::new(),
        snapshot: Some(Snapshot {
            last_included_index: manifest.last_applied_index,
            last_included_term: manifest.last_applied_term,
            config: cluster_config,
            data: Arc::from(snap_bytes),
        }),
        snapshot_suffix: Vec::new(),
    }])
    .map_err(|err| DataError::Io(format!("persist restored Raft snapshot: {err}")))?;

    Ok(RestoreDrillSeedStats {
        restored_index: manifest.last_applied_index,
        restored_term: manifest.last_applied_term,
        snapshot_bytes,
        spilled_blobs_restored,
    })
}

/// End-to-end point-in-time restore drill helper: selects the latest backup for `cluster_id`
/// at or before `target_unix_ms`, verifies every artifact, restores into `target_service` and
/// `target_blobs`, and returns a structured [`RestoreDrillReport`].
pub fn verify_point_in_time_restore_drill(
    store: &dyn BackupObjectStore,
    cluster_id: &str,
    target_unix_ms: u64,
    target_service: &DataService,
    target_blobs: &dyn BlobStore,
    s3_counter: Option<&S3RequestCounter>,
) -> Result<RestoreDrillReport, DataError> {
    let before_s3 = s3_counter.map(S3RequestCounter::snapshot);
    let (manifest_blob_id, manifest) =
        select_point_in_time_backup(store, cluster_id, target_unix_ms)?;
    let (snap_bytes, spilled) = fetch_and_verify_backup(store, &manifest)?;
    let snapshot_bytes = snap_bytes.len();
    let spilled_blobs_restored = spilled.len();
    for (blob_id, blob_bytes) in spilled {
        target_blobs
            .put(&blob_id, &blob_bytes)
            .map_err(map_blob_err)?;
    }
    let (restored_index, restored_term) = target_service.restore_snapshot(&snap_bytes)?;
    let s3_requests = match (before_s3, s3_counter) {
        (Some(before), Some(counter)) => Some(counter.snapshot().since(&before)),
        _ => None,
    };
    Ok(RestoreDrillReport {
        manifest_blob_id,
        cluster_id: manifest.cluster_id,
        taken_at_unix_ms: manifest.taken_at_unix_ms,
        restored_index,
        restored_term,
        snapshot_bytes,
        spilled_blobs_restored,
        s3_requests,
    })
}
