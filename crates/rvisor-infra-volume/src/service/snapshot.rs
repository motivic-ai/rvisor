//! Canonical `RVVR` Raft state-machine snapshots and deterministic [`VolumeStateMachineCore`].

use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet};

use rvisor_blob::{BlobStore, MemoryStore};
use rvisor_protocol::{BlobId, JobId, LeaderTerm, PlacementEpoch, WireError};

use super::SnapshotRecord;
use super::apply::apply_log_command;
use super::command::{LOG_CMD_VERSION, LogCommand};
use super::state::{
    DirLeaseState, FileLeaseState, LockedInterval, MIN_RECALL_HEAP_COMPACT_THRESHOLD, PauseState,
    RecallExpiryEntry, RecallExpiryTarget, RecallState, ServiceState, SessionState, VolumeState,
};
use crate::error::VolumeError;
use crate::log::VolumeLog;
use crate::proto::{
    BinReader, BinWriter, InodeId, LeaseMode, LockKind, RecallReason, VolumeId, decode_extent,
    decode_inode_attr, decode_response, decode_volume_config, encode_extent, encode_inode_attr,
    encode_response, encode_volume_config, validate_extent_wire_limits,
    validate_response_wire_limits, validate_wire_len, validate_wire_str,
};
use crate::tree::{CowVolumeTree, TreeInode, VolumeTreeSnapshot, shard_for_inode};

/// Magic bytes prefixing canonical CRC32C-verified `rvisor-infra-volume` Raft snapshots (`"RVVR"`).
pub const VOLUME_RAFT_SNAPSHOT_MAGIC: [u8; 4] = *b"RVVR";

/// Current wire version for [`VOLUME_RAFT_SNAPSHOT_MAGIC`] state-machine snapshots.
pub const VOLUME_RAFT_SNAPSHOT_VERSION: u16 = 8;

const SNAPSHOT_MIN_BYTES: usize = 4 + 2 + 8 + 8 + 4;
pub(super) const MAX_SNAPSHOT_SYNC_RETRIES: usize = 8;

pub(super) fn load_recovery_tree(
    store: &dyn BlobStore,
    root: BlobId,
) -> Result<Option<CowVolumeTree>, VolumeError> {
    match VolumeTreeSnapshot::load(store, root) {
        Ok((_, cow)) => Ok(Some(cow)),
        Err(err @ VolumeError::Wire(WireError::UnsupportedVersion(_))) => Err(err),
        Err(_) => Ok(None),
    }
}

pub(super) fn hydrate_cow_trees_from_store(
    state: &mut ServiceState,
    store: &dyn BlobStore,
) -> Result<(), VolumeError> {
    for vol in state.volumes.values_mut() {
        if vol.cow_tree.committed_root.is_zero() {
            continue;
        }
        match load_recovery_tree(store, vol.cow_tree.committed_root)? {
            Some(cow) => {
                vol.cow_tree = cow;
            }
            None => {
                // Fail-safe: mark every live inode's shard dirty and clear any partial shard
                // table so a subsequent `flush_volume` emits a complete tree instead of silently
                // dropping unchanged shards.
                vol.cow_tree.shard_blobs.clear();
                for &ino in vol.inodes.keys() {
                    vol.dirty_shards.insert(shard_for_inode(ino));
                }
            }
        }
    }
    Ok(())
}

pub(super) fn load_service_state_from_log(
    store: &dyn BlobStore,
    log: &dyn VolumeLog,
) -> Result<ServiceState, VolumeError> {
    let mut last_base_idx = 0u64;
    for _attempt in 0..MAX_SNAPSHOT_SYNC_RETRIES {
        if let Some(msg) = log.fatal_error() {
            return Err(VolumeError::CorruptLog(msg));
        }
        let (mut state, base_idx) = match log.state_snapshot()? {
            Some((snap_idx, snap_bytes)) if snap_idx > 0 => {
                let (decoded_idx, _term, mut restored) = decode_service_snapshot(&snap_bytes)?;
                if decoded_idx != snap_idx {
                    return Err(VolumeError::CorruptLog(format!(
                        "volume snapshot applied_index {decoded_idx} != provider index {snap_idx}"
                    )));
                }
                hydrate_cow_trees_from_store(&mut restored, store)?;
                (restored, snap_idx)
            }
            _ => (ServiceState::new(), 0),
        };
        last_base_idx = base_idx;

        let entries = log.replay_from(base_idx.saturating_add(1))?;
        let compacted = log.compacted_up_to();
        if let Some(msg) = log.fatal_error() {
            return Err(VolumeError::CorruptLog(msg));
        }
        if compacted > base_idx {
            // Compaction raced ahead of `base_idx` before `replay_from` completed; retry from
            // a fresher snapshot (or fail closed if stateless).
            continue;
        }
        for entry in entries {
            if entry.index <= state.last_applied_index {
                continue;
            }
            let cmd = LogCommand::decode(&entry.payload)?;
            apply_log_command(&mut state, store, entry.index, cmd, true)?;
            state.last_applied_index = entry.index;
        }
        if let Some(msg) = log.fatal_error() {
            return Err(VolumeError::CorruptLog(msg));
        }
        return Ok(state);
    }

    if let Some(msg) = log.fatal_error() {
        return Err(VolumeError::CorruptLog(msg));
    }
    let compacted = log.compacted_up_to();
    Err(VolumeError::CorruptLog(format!(
        "volume log compacted up to {compacted} past base index {last_base_idx} without a covering state snapshot"
    )))
}

fn encode_recall_state(w: &mut BinWriter, r: &Option<RecallState>) {
    match r {
        None => w.put_u8(0),
        Some(rs) => {
            w.put_u8(1);
            w.put_u64(rs.issued_at_ms);
            w.put_u64(rs.silence_deadline_ms);
            w.put_opt_u64(rs.last_bytes_remaining);
            w.put_u8(rs.reason as u8);
        }
    }
}

fn decode_recall_state(r: &mut BinReader<'_>) -> Result<Option<RecallState>, WireError> {
    match r.get_u8()? {
        0 => Ok(None),
        1 => Ok(Some(RecallState {
            issued_at_ms: r.get_u64()?,
            silence_deadline_ms: r.get_u64()?,
            last_bytes_remaining: r.get_opt_u64()?,
            reason: RecallReason::from_u8(r.get_u8()?)?,
        })),
        v => Err(WireError::InvalidDiscriminant {
            field: "recall_state",
            value: u64::from(v),
        }),
    }
}

pub(super) fn encode_service_snapshot(
    state: &ServiceState,
    applied_index: u64,
    applied_term: LeaderTerm,
) -> Result<Vec<u8>, VolumeError> {
    let mut w = BinWriter::new();
    for b in VOLUME_RAFT_SNAPSHOT_MAGIC {
        w.put_u8(b);
    }
    w.put_u16(VOLUME_RAFT_SNAPSHOT_VERSION);
    w.put_u64(applied_index);
    w.put_u64(applied_term.0);

    w.put_u64(state.next_session_id);
    w.put_u64(state.leader_grace_until_ms);
    w.put_u64(state.root_set_epoch);

    w.put_len(state.volumes.len())?;
    for (&vol_id, vol) in &state.volumes {
        w.put_u64(vol_id);
        encode_volume_config(&mut w, &vol.config);
        w.put_u64(vol.next_inode);
        w.put_u64(vol.next_lease_epoch);
        w.put_u64(vol.next_snapshot_id);
        w.put_u64(vol.used_bytes);
        w.put_u64(vol.used_inodes);
        w.put_u32(vol.dirty_ops);
        w.put_bool(vol.quiescing);

        w.put_blob_id(&vol.cow_tree.committed_root);
        w.put_u64(vol.cow_tree.committed_log_index);
        w.put_len(vol.cow_tree.shard_blobs.len())?;
        for (&shard_id, blob_id) in &vol.cow_tree.shard_blobs {
            w.put_u64(shard_id);
            w.put_blob_id(blob_id);
        }

        w.put_len(vol.dirty_shards.len())?;
        for &shard in &vol.dirty_shards {
            w.put_u64(shard);
        }

        w.put_len(vol.unflushed_tail_blobs.len())?;
        for blob_id in &vol.unflushed_tail_blobs {
            w.put_blob_id(blob_id);
        }

        w.put_len(vol.snapshots.len())?;
        for snap in &vol.snapshots {
            w.put_u64(snap.snapshot_id);
            w.put_blob_id(&snap.root_blob);
            w.put_u64(snap.log_index);
            w.put_u64(snap.created_unix_ms);
        }

        w.put_len(vol.inodes.len())?;
        for (&ino, node) in &vol.inodes {
            w.put_u64(ino);
            encode_inode_attr(&mut w, &node.attr)?;
            w.put_len(node.entries.len())?;
            for (name, &child_ino) in &node.entries {
                w.put_str(name)?;
                w.put_u64(child_ino);
            }
            w.put_len(node.extents.len())?;
            for (&offset, ext) in &node.extents {
                w.put_u64(offset);
                encode_extent(&mut w, ext)?;
            }
        }

        w.put_len(vol.file_leases.len())?;
        for (&inode, holders) in &vol.file_leases {
            w.put_u64(inode);
            w.put_len(holders.len())?;
            for (&job_id, fl) in holders {
                w.put_job_id(job_id);
                w.put_u8(fl.mode as u8);
                w.put_u64(fl.epoch);
                encode_recall_state(&mut w, &fl.recall);
            }
        }

        w.put_len(vol.dir_leases.len())?;
        for (&dir_inode, dl) in &vol.dir_leases {
            w.put_u64(dir_inode);
            w.put_job_id(dl.job_id);
            w.put_u64(dl.epoch);
            w.put_u64(dl.ino_start);
            w.put_u32(dl.ino_count);
            w.put_len(dl.used_inodes.len())?;
            for &used in &dl.used_inodes {
                w.put_u64(used);
            }
            w.put_len(dl.nested_dirs.len())?;
            for &nested in &dl.nested_dirs {
                w.put_u64(nested);
            }
            w.put_u64(dl.granted_at_ms);
            encode_recall_state(&mut w, &dl.recall);
        }

        w.put_len(vol.locks.len())?;
        for (&inode, by_owner) in &vol.locks {
            w.put_u64(inode);
            w.put_len(by_owner.len())?;
            for (&(job_id, owner), intervals) in by_owner {
                w.put_job_id(job_id);
                w.put_u64(owner);
                w.put_len(intervals.len())?;
                for iv in intervals {
                    w.put_u8(iv.kind as u8);
                    w.put_u64(iv.lo);
                    w.put_u64(iv.hi);
                }
            }
        }
    }

    w.put_len(state.active_sessions.len())?;
    for (&(vol_id, job_id), sess) in &state.active_sessions {
        w.put_u64(vol_id);
        w.put_job_id(job_id);
        w.put_u64(sess.session_id);
        w.put_u64(sess.tenant_id);
        w.put_u64(sess.placement_epoch.0);
        w.put_u64(sess.client_instance);
        w.put_bool(sess.snapshot_root.is_some());
        if let Some(root) = &sess.snapshot_root {
            w.put_blob_id(root);
        }
        w.put_len(sess.applied_seqs.len())?;
        for (&seq, resp) in &sess.applied_seqs {
            w.put_u64(seq);
            encode_response(&mut w, resp)?;
        }
    }

    w.put_len(state.fenced_sessions.len())?;
    for &sid in &state.fenced_sessions {
        w.put_u64(sid);
    }

    w.put_len(state.pauses.len())?;
    for (&job_id, &pause) in &state.pauses {
        w.put_job_id(job_id);
        w.put_u64(pause.until_unix_ms);
        w.put_u64(pause.announced_epoch.0);
    }

    let mut bytes = w.into_vec();
    let crc = rvisor_common::crc32c::crc32c(&bytes);
    bytes.extend_from_slice(&crc.to_le_bytes());
    Ok(bytes)
}

pub(super) fn decode_service_snapshot(
    bytes: &[u8],
) -> Result<(u64, LeaderTerm, ServiceState), VolumeError> {
    if bytes.len() < SNAPSHOT_MIN_BYTES {
        return Err(VolumeError::CorruptLog(format!(
            "volume snapshot too short: {} bytes (min {SNAPSHOT_MIN_BYTES})",
            bytes.len()
        )));
    }
    if bytes[0..4] != VOLUME_RAFT_SNAPSHOT_MAGIC {
        return Err(VolumeError::CorruptLog(
            "volume snapshot magic mismatch (expected RVVR)".into(),
        ));
    }
    let version = u16::from_le_bytes([bytes[4], bytes[5]]);
    if version != VOLUME_RAFT_SNAPSHOT_VERSION {
        return Err(VolumeError::Wire(WireError::UnsupportedVersion(version)));
    }
    let body_len = bytes.len() - 4;
    let stored_crc = u32::from_le_bytes(bytes[body_len..].try_into().expect("4 crc bytes"));
    let computed_crc = rvisor_common::crc32c::crc32c(&bytes[..body_len]);
    if stored_crc != computed_crc {
        return Err(VolumeError::CorruptLog(format!(
            "volume snapshot CRC32C mismatch (stored {stored_crc:#010x}, computed {computed_crc:#010x})"
        )));
    }

    let mut r = BinReader::new(&bytes[6..body_len]);
    let applied_index = r.get_u64()?;
    let applied_term = LeaderTerm(r.get_u64()?);
    let next_session_id = r.get_u64()?;
    let leader_grace_until_ms = r.get_u64()?;
    let root_set_epoch = r.get_u64()?;

    let mut state = ServiceState::new();
    state.last_applied_index = applied_index;
    state.next_session_id = next_session_id;
    state.leader_grace_until_ms = leader_grace_until_ms;
    state.root_set_epoch = root_set_epoch;

    let vol_count = r.get_len(8)?;
    for _ in 0..vol_count {
        let vol_id = r.get_u64()?;
        let config = decode_volume_config(&mut r)?;
        let next_inode = r.get_u64()?;
        let next_lease_epoch = r.get_u64()?;
        let next_snapshot_id = r.get_u64()?;
        let used_bytes = r.get_u64()?;
        let used_inodes = r.get_u64()?;
        let dirty_ops = r.get_u32()?;
        let quiescing = r.get_bool()?;

        let committed_root = r.get_blob_id()?;
        let committed_log_index = r.get_u64()?;
        let shard_count = r.get_len(8 + BlobId::WIRE_LEN)?;
        let mut shard_blobs = BTreeMap::new();
        for _ in 0..shard_count {
            let shard_id = r.get_u64()?;
            let blob_id = r.get_blob_id()?;
            shard_blobs.insert(shard_id, blob_id);
        }
        let cow_tree = CowVolumeTree {
            shard_blobs,
            committed_root,
            committed_log_index,
        };

        let dirty_shard_count = r.get_len(8)?;
        let mut dirty_shards = BTreeSet::new();
        for _ in 0..dirty_shard_count {
            dirty_shards.insert(r.get_u64()?);
        }

        let tail_blob_count = r.get_len(BlobId::WIRE_LEN)?;
        let mut unflushed_tail_blobs = BTreeSet::new();
        for _ in 0..tail_blob_count {
            unflushed_tail_blobs.insert(r.get_blob_id()?);
        }

        let snap_count = r.get_len(24 + BlobId::WIRE_LEN)?;
        let mut snapshots = Vec::with_capacity(snap_count);
        for _ in 0..snap_count {
            snapshots.push(SnapshotRecord {
                snapshot_id: r.get_u64()?,
                root_blob: r.get_blob_id()?,
                log_index: r.get_u64()?,
                created_unix_ms: r.get_u64()?,
            });
        }

        let inode_count = r.get_len(16)?;
        let mut inodes = BTreeMap::new();
        for _ in 0..inode_count {
            let ino = r.get_u64()?;
            let attr = decode_inode_attr(&mut r)?;
            if attr.inode != ino {
                return Err(VolumeError::CorruptLog(format!(
                    "volume {vol_id} snapshot inode key {ino} != attr.inode {}",
                    attr.inode
                )));
            }
            let entry_count = r.get_len(12)?;
            let mut entries = BTreeMap::new();
            for _ in 0..entry_count {
                let name = r.get_string()?;
                let child = r.get_u64()?;
                entries.insert(name, child);
            }
            let ext_count = r.get_len(24)?;
            let mut extents = BTreeMap::new();
            for _ in 0..ext_count {
                let offset = r.get_u64()?;
                let ext = decode_extent(&mut r)?;
                if ext.file_offset != offset {
                    return Err(VolumeError::CorruptLog(format!(
                        "volume {vol_id} inode {ino} extent key {offset} != file_offset {}",
                        ext.file_offset
                    )));
                }
                extents.insert(offset, ext);
            }
            if inodes
                .insert(
                    ino,
                    TreeInode {
                        attr,
                        entries,
                        extents,
                    },
                )
                .is_some()
            {
                return Err(VolumeError::CorruptLog(format!(
                    "volume {vol_id} snapshot has duplicate inode {ino}"
                )));
            }
        }

        let file_lease_inodes = r.get_len(12)?;
        let mut file_leases = BTreeMap::new();
        for _ in 0..file_lease_inodes {
            let inode = r.get_u64()?;
            let holder_count = r.get_len(JobId::WIRE_LEN + 10)?;
            let mut holders = BTreeMap::new();
            for _ in 0..holder_count {
                let job_id = r.get_job_id()?;
                let mode = LeaseMode::from_u8(r.get_u8()?)?;
                let epoch = r.get_u64()?;
                let recall = decode_recall_state(&mut r)?;
                if let Some(ref rs) = recall {
                    state.recall_heap.push(Reverse(RecallExpiryEntry {
                        deadline_ms: rs.silence_deadline_ms,
                        volume_id: vol_id,
                        target: RecallExpiryTarget::File {
                            inode,
                            job_id,
                            epoch,
                        },
                    }));
                }
                holders.insert(
                    job_id,
                    FileLeaseState {
                        job_id,
                        mode,
                        epoch,
                        recall,
                    },
                );
            }
            file_leases.insert(inode, holders);
        }

        let dir_lease_count = r.get_len(JobId::WIRE_LEN + 32)?;
        let mut dir_leases = BTreeMap::new();
        let mut dir_lease_owner_by_inode = BTreeMap::new();
        for _ in 0..dir_lease_count {
            let dir_inode = r.get_u64()?;
            let job_id = r.get_job_id()?;
            let epoch = r.get_u64()?;
            let ino_start = r.get_u64()?;
            let ino_count = r.get_u32()?;
            let used_cnt = r.get_len(8)?;
            let mut used_inodes_set = BTreeSet::new();
            for _ in 0..used_cnt {
                used_inodes_set.insert(r.get_u64()?);
            }
            let nested_cnt = r.get_len(8)?;
            let mut nested_dirs = BTreeSet::new();
            for _ in 0..nested_cnt {
                nested_dirs.insert(r.get_u64()?);
            }
            let granted_at_ms = r.get_u64()?;
            let recall = decode_recall_state(&mut r)?;
            if let Some(ref rs) = recall {
                state.recall_heap.push(Reverse(RecallExpiryEntry {
                    deadline_ms: rs.silence_deadline_ms,
                    volume_id: vol_id,
                    target: RecallExpiryTarget::Dir { dir_inode, epoch },
                }));
            }
            if dir_lease_owner_by_inode
                .insert(dir_inode, dir_inode)
                .is_some()
            {
                return Err(VolumeError::CorruptLog(format!(
                    "volume {vol_id} snapshot has overlapping dir-lease owner for inode {dir_inode}"
                )));
            }
            for &nested in &nested_dirs {
                if dir_lease_owner_by_inode.insert(nested, dir_inode).is_some() {
                    return Err(VolumeError::CorruptLog(format!(
                        "volume {vol_id} snapshot has overlapping dir-lease owner for nested inode {nested}"
                    )));
                }
            }
            dir_leases.insert(
                dir_inode,
                DirLeaseState {
                    dir_inode,
                    job_id,
                    epoch,
                    ino_start,
                    ino_count,
                    used_inodes: used_inodes_set,
                    nested_dirs,
                    granted_at_ms,
                    recall,
                },
            );
        }

        let lock_inodes = r.get_len(12)?;
        let mut locks = BTreeMap::new();
        for _ in 0..lock_inodes {
            let inode = r.get_u64()?;
            let owner_count = r.get_len(JobId::WIRE_LEN + 12)?;
            let mut by_owner = BTreeMap::new();
            for _ in 0..owner_count {
                let job_id = r.get_job_id()?;
                let owner = r.get_u64()?;
                let iv_count = r.get_len(17)?;
                let mut intervals = Vec::with_capacity(iv_count);
                for _ in 0..iv_count {
                    intervals.push(LockedInterval {
                        kind: LockKind::from_u8(r.get_u8()?)?,
                        lo: r.get_u64()?,
                        hi: r.get_u64()?,
                    });
                }
                by_owner.insert((job_id, owner), intervals);
            }
            locks.insert(inode, by_owner);
        }

        if state
            .volumes
            .insert(
                vol_id,
                VolumeState {
                    config,
                    next_inode,
                    next_lease_epoch,
                    next_snapshot_id,
                    inodes,
                    used_bytes,
                    used_inodes,
                    cow_tree,
                    dirty_shards,
                    dirty_ops,
                    unflushed_tail_blobs,
                    snapshots,
                    file_leases,
                    dir_leases,
                    dir_lease_owner_by_inode,
                    locks,
                    quiescing,
                },
            )
            .is_some()
        {
            return Err(VolumeError::CorruptLog(format!(
                "volume snapshot has duplicate volume_id {vol_id}"
            )));
        }
    }

    let sess_count = r.get_len(JobId::WIRE_LEN + 45)?;
    for _ in 0..sess_count {
        let vol_id = r.get_u64()?;
        let job_id = r.get_job_id()?;
        let session_id = r.get_u64()?;
        let tenant_id = r.get_u64()?;
        let placement_epoch = PlacementEpoch(r.get_u64()?);
        let client_instance = r.get_u64()?;
        let snapshot_root = if r.get_bool()? {
            Some(r.get_blob_id()?)
        } else {
            None
        };
        let seq_count = r.get_len(9)?;
        let mut applied_seqs = BTreeMap::new();
        for _ in 0..seq_count {
            let seq = r.get_u64()?;
            let resp = decode_response(&mut r)?;
            applied_seqs.insert(seq, resp);
        }
        let vol = state.volumes.get(&vol_id).ok_or_else(|| {
            VolumeError::CorruptLog(format!(
                "volume snapshot active session {session_id} references missing volume {vol_id}"
            ))
        })?;
        if vol.config.tenant_id != tenant_id {
            return Err(VolumeError::CorruptLog(format!(
                "volume snapshot active session {session_id} tenant {tenant_id} does not match volume {vol_id}"
            )));
        }
        if state
            .session_to_key
            .insert(session_id, (vol_id, job_id))
            .is_some()
        {
            return Err(VolumeError::CorruptLog(format!(
                "volume snapshot has duplicate active session_id {session_id}"
            )));
        }
        if state
            .active_sessions
            .insert(
                (vol_id, job_id),
                SessionState {
                    session_id,
                    tenant_id,
                    placement_epoch,
                    client_instance,
                    snapshot_root,
                    applied_seqs,
                },
            )
            .is_some()
        {
            return Err(VolumeError::CorruptLog(format!(
                "volume snapshot has duplicate active session for volume {vol_id} job {job_id:?}"
            )));
        }
    }

    let fenced_count = r.get_len(8)?;
    for _ in 0..fenced_count {
        state.fenced_sessions.insert(r.get_u64()?);
    }

    let pause_count = r.get_len(JobId::WIRE_LEN + 16)?;
    for _ in 0..pause_count {
        let job_id = r.get_job_id()?;
        let until_unix_ms = r.get_u64()?;
        let announced_epoch = PlacementEpoch(r.get_u64()?);
        state.pauses.insert(
            job_id,
            PauseState {
                until_unix_ms,
                announced_epoch,
            },
        );
    }

    r.finish()?;
    state.recall_heap_compact_at =
        MIN_RECALL_HEAP_COMPACT_THRESHOLD.max(state.recall_heap.len().saturating_mul(2));
    Ok((applied_index, applied_term, state))
}

/// Point-in-time frozen metadata clone captured on the Raft actor thread so binary encoding and
/// CRC32C checksum computation execute off the consensus loop without stalling heartbeats.
pub(crate) struct FrozenVolumeSnapshot {
    applied_index: u64,
    applied_term: LeaderTerm,
    state: ServiceState,
}

impl FrozenVolumeSnapshot {
    pub(crate) fn applied_index(&self) -> u64 {
        self.applied_index
    }

    /// Advance the recorded Raft log index up to a published `RaftNode::applied_index()` watermark
    /// known to have already been processed by the actor loop prior to snapshot capture (covering
    /// trailing `EntryKind::Noop` / `EntryKind::ConfigChange` entries that do not invoke
    /// `StateMachine::apply`).
    pub(crate) fn advance_applied_index(&mut self, index: u64) {
        if index > self.applied_index {
            self.applied_index = index;
        }
        if index > self.state.last_applied_index {
            self.state.last_applied_index = index;
        }
    }

    /// Pre-validate every collection length and string cap checked by [`encode_service_snapshot`]
    /// so `begin_async_snapshot` can fall back cleanly to synchronous `encode_snapshot` instead
    /// of panicking on the background Raft compaction thread.
    pub(crate) fn validate_wire_limits(&self) -> Result<(), VolumeError> {
        let s = &self.state;
        validate_wire_len(s.volumes.len())?;
        for vol in s.volumes.values() {
            validate_wire_len(vol.cow_tree.shard_blobs.len())?;
            validate_wire_len(vol.dirty_shards.len())?;
            validate_wire_len(vol.unflushed_tail_blobs.len())?;
            validate_wire_len(vol.snapshots.len())?;
            validate_wire_len(vol.inodes.len())?;
            for node in vol.inodes.values() {
                node.attr.checked_target()?;
                validate_wire_len(node.entries.len())?;
                for name in node.entries.keys() {
                    validate_wire_str(name)?;
                }
                validate_wire_len(node.extents.len())?;
                for ext in node.extents.values() {
                    validate_extent_wire_limits(ext)?;
                }
            }
            validate_wire_len(vol.file_leases.len())?;
            for holders in vol.file_leases.values() {
                validate_wire_len(holders.len())?;
            }
            validate_wire_len(vol.dir_leases.len())?;
            for dl in vol.dir_leases.values() {
                validate_wire_len(dl.used_inodes.len())?;
                validate_wire_len(dl.nested_dirs.len())?;
            }
            validate_wire_len(vol.locks.len())?;
            for by_owner in vol.locks.values() {
                validate_wire_len(by_owner.len())?;
                for intervals in by_owner.values() {
                    validate_wire_len(intervals.len())?;
                }
            }
        }
        validate_wire_len(s.active_sessions.len())?;
        for sess in s.active_sessions.values() {
            validate_wire_len(sess.applied_seqs.len())?;
            for resp in sess.applied_seqs.values() {
                validate_response_wire_limits(resp)?;
            }
        }
        validate_wire_len(s.fenced_sessions.len())?;
        validate_wire_len(s.pauses.len())?;
        Ok(())
    }

    pub(crate) fn encode(&self) -> Result<Vec<u8>, VolumeError> {
        encode_service_snapshot(&self.state, self.applied_index, self.applied_term)
    }
}

/// Outcome of applying one committed Raft log record to [`VolumeStateMachineCore`].
pub(crate) enum ApplyError {
    /// Record could not be decoded (unsupported `LOG_CMD_VERSION`, truncated, unknown tag).
    /// Fatal: `last_applied_index` is NOT advanced and the node must halt serving.
    FatalDecode { message: String },
    /// Record decoded cleanly and deterministic command execution returned an error.
    /// `last_applied_index` advances normally.
    Command(VolumeError),
}

fn format_log_cmd_decode_error(
    context: &str,
    index: u64,
    payload: &[u8],
    err: &VolumeError,
) -> String {
    if let VolumeError::Wire(WireError::UnsupportedVersion(found)) = err {
        format!(
            "{context} at index {index} has unsupported command version {found} (expected {LOG_CMD_VERSION})"
        )
    } else if payload.len() >= 2 {
        let found = u16::from_le_bytes([payload[0], payload[1]]);
        format!("{context} at index {index} (command version {found}) failed to decode: {err}")
    } else {
        format!(
            "{context} at index {index} (truncated, {} bytes) failed to decode: {err}",
            payload.len()
        )
    }
}

pub(crate) fn validate_log_command_payload(index: u64, payload: &[u8]) -> Result<(), VolumeError> {
    LogCommand::decode(payload).map(|_| ()).map_err(|err| {
        VolumeError::CorruptLog(format_log_cmd_decode_error(
            "recovered Raft log record",
            index,
            payload,
            &err,
        ))
    })
}

pub(crate) fn validate_snapshot_bytes(bytes: &[u8]) -> Result<(), VolumeError> {
    decode_service_snapshot(bytes).map(|_| ())
}

/// Internal deterministic volume state-machine core driven by [`crate::VolumeRaftStateMachine`].
pub(crate) struct VolumeStateMachineCore {
    noop_store: MemoryStore,
    state: ServiceState,
    last_applied_index: u64,
    last_applied_term: LeaderTerm,
}

impl VolumeStateMachineCore {
    pub(crate) fn new() -> Self {
        Self {
            noop_store: MemoryStore::new(),
            state: ServiceState::new(),
            last_applied_index: 0,
            last_applied_term: LeaderTerm(0),
        }
    }

    pub(crate) fn last_applied_index(&self) -> u64 {
        self.last_applied_index
    }

    pub(crate) fn last_applied_term(&self) -> LeaderTerm {
        self.last_applied_term
    }

    pub(crate) fn volume_count(&self) -> usize {
        self.state.volumes.len()
    }

    pub(crate) fn session_client_instance(
        &self,
        volume_id: VolumeId,
        job_id: JobId,
    ) -> Option<u64> {
        self.state
            .active_sessions
            .get(&(volume_id, job_id))
            .map(|s| s.client_instance)
    }

    pub(crate) fn session_applied_seq_count(
        &self,
        volume_id: VolumeId,
        job_id: JobId,
    ) -> Option<usize> {
        self.state
            .active_sessions
            .get(&(volume_id, job_id))
            .map(|s| s.applied_seqs.len())
    }

    pub(crate) fn pause_entry(&self, job_id: JobId) -> Option<(u64, PlacementEpoch)> {
        self.state
            .pauses
            .get(&job_id)
            .map(|p| (p.until_unix_ms, p.announced_epoch))
    }

    pub(crate) fn pause_count(&self) -> usize {
        self.state.pauses.len()
    }

    pub(crate) fn file_recall_silence_deadline(
        &self,
        volume_id: VolumeId,
        inode: InodeId,
        job_id: JobId,
    ) -> Option<u64> {
        self.state
            .volumes
            .get(&volume_id)
            .and_then(|v| v.file_leases.get(&inode))
            .and_then(|holders| holders.get(&job_id))
            .and_then(|l| l.recall.as_ref())
            .map(|r| r.silence_deadline_ms)
    }

    pub(crate) fn apply_committed(
        &mut self,
        index: u64,
        term: LeaderTerm,
        payload: &[u8],
    ) -> Result<(), ApplyError> {
        if index <= self.last_applied_index {
            return Ok(());
        }
        let cmd = LogCommand::decode(payload).map_err(|err| ApplyError::FatalDecode {
            message: format_log_cmd_decode_error("committed Raft log record", index, payload, &err),
        })?;
        let res = apply_log_command(&mut self.state, &self.noop_store, index, cmd, true);
        self.last_applied_index = index;
        self.state.last_applied_index = index;
        if term > self.last_applied_term {
            self.last_applied_term = term;
        }
        match res {
            Ok(_) => Ok(()),
            Err(err) => Err(ApplyError::Command(err)),
        }
    }

    pub(crate) fn on_leader_noop(&mut self, term: LeaderTerm) {
        if term > self.last_applied_term {
            self.last_applied_term = term;
        }
    }

    pub(crate) fn capture_frozen_snapshot(&self) -> FrozenVolumeSnapshot {
        FrozenVolumeSnapshot {
            applied_index: self.last_applied_index,
            applied_term: self.last_applied_term,
            state: self.state.clone(),
        }
    }

    pub(crate) fn encode_snapshot(&self) -> Result<Vec<u8>, VolumeError> {
        encode_service_snapshot(&self.state, self.last_applied_index, self.last_applied_term)
    }

    pub(crate) fn restore_snapshot(&mut self, bytes: &[u8]) -> Result<(), VolumeError> {
        let (applied_index, applied_term, restored) = decode_service_snapshot(bytes)?;
        self.state = restored;
        self.last_applied_index = applied_index;
        self.last_applied_term = applied_term;
        Ok(())
    }
}
