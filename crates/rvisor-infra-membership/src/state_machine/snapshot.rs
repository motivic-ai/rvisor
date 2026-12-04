//! Snapshot serialization and restoration (`"RVMS"`, v3) for [`MembershipStateMachine`].

use std::collections::{BTreeMap, HashMap};
use std::time::{Duration, Instant};

use rvisor_protocol::{LeaseTerm, WorkerId};

use crate::codec::{
    Cursor, crc32, put_group_id, put_region_status_record, put_replicas, put_str, put_u16, put_u32,
    put_u64, put_worker_record,
};
use crate::types::{DepartureReason, MAX_LEASE_DURATION_MS, WorkerStatus};

use super::{LocalLeaseDeadline, MembershipStateMachine};

/// Binary magic prefix for serialized membership snapshots (`"RVMS"`).
pub const SNAPSHOT_MAGIC: [u8; 4] = rvisor_protocol::magic::MEMBERSHIP_SNAPSHOT_MAGIC;

/// Current membership snapshot schema version.
///
/// Version 3 unconditionally encodes inline `gpu_classes` counts inside every
/// `WorkerRecord`'s `HostProbe` and an explicit `regions` count; older versions
/// are refused.
pub const SNAPSHOT_VERSION: u16 = 3;

pub(super) fn encode_snapshot_impl(sm: &MembershipStateMachine) -> Result<Vec<u8>, String> {
    let mut out = Vec::with_capacity(
        64 + sm.workers.len() * 192 + sm.groups.len() * 64 + sm.regions.len() * 64,
    );
    out.extend_from_slice(&SNAPSHOT_MAGIC);
    put_u16(&mut out, SNAPSHOT_VERSION);
    put_u64(&mut out, sm.next_worker_id);
    put_u64(&mut out, sm.next_lease_term);
    put_u64(&mut out, sm.last_applied_index);

    let id_count = u32::try_from(sm.identity_to_worker.len())
        .map_err(|_| "identity map count overflow".to_owned())?;
    put_u32(&mut out, id_count);
    for (identity, &wid) in &sm.identity_to_worker {
        put_str(&mut out, identity, "snapshot.identity").map_err(|e| e.to_string())?;
        put_u64(&mut out, wid);
    }

    let worker_count =
        u32::try_from(sm.workers.len()).map_err(|_| "worker table count overflow".to_owned())?;
    put_u32(&mut out, worker_count);
    for rec in sm.workers.values() {
        put_worker_record(&mut out, rec).map_err(|e| e.to_string())?;
    }

    let group_count =
        u32::try_from(sm.groups.len()).map_err(|_| "group directory count overflow".to_owned())?;
    put_u32(&mut out, group_count);
    for (&gid, replicas) in &sm.groups {
        put_group_id(&mut out, gid);
        put_replicas(&mut out, replicas).map_err(|e| e.to_string())?;
    }

    let region_count = u32::try_from(sm.regions.len())
        .map_err(|_| "region status table count overflow".to_owned())?;
    put_u32(&mut out, region_count);
    for rec in sm.regions.values() {
        put_region_status_record(&mut out, rec).map_err(|e| e.to_string())?;
    }

    let checksum = crc32(&out);
    put_u32(&mut out, checksum);
    Ok(out)
}

pub(super) fn restore_snapshot_impl(
    sm: &mut MembershipStateMachine,
    bytes: &[u8],
) -> Result<(), String> {
    if bytes.len() < 10 {
        return Err(format!(
            "membership snapshot too short: {} bytes",
            bytes.len()
        ));
    }
    let body_len = bytes.len() - 4;
    let expected_crc = u32::from_le_bytes(bytes[body_len..].try_into().unwrap());
    let actual_crc = crc32(&bytes[..body_len]);
    if expected_crc != actual_crc {
        return Err(format!(
            "membership snapshot CRC-32 mismatch: expected {expected_crc:#010x}, got {actual_crc:#010x}"
        ));
    }

    let mut cur = Cursor::new(&bytes[..body_len]);
    let magic = cur.get_array::<4>().map_err(|e| e.to_string())?;
    if magic != SNAPSHOT_MAGIC {
        return Err(format!("invalid membership snapshot magic: {magic:?}"));
    }
    let version = cur.get_u16().map_err(|e| e.to_string())?;
    if version != SNAPSHOT_VERSION {
        return Err(format!(
            "unsupported membership snapshot version: {version}"
        ));
    }

    let next_worker_id = cur.get_u64().map_err(|e| e.to_string())?;
    let next_lease_term = cur.get_u64().map_err(|e| e.to_string())?;
    let last_applied_index = cur.get_u64().map_err(|e| e.to_string())?;

    let id_count = cur.get_u32().map_err(|e| e.to_string())? as usize;
    if id_count.saturating_mul(10) > cur.remaining() {
        return Err("truncated membership snapshot identity table".into());
    }
    let mut identity_to_worker = BTreeMap::new();
    for _ in 0..id_count {
        let identity = cur
            .get_str("snapshot.identity")
            .map_err(|e| e.to_string())?;
        let wid = cur.get_u64().map_err(|e| e.to_string())?;
        identity_to_worker.insert(identity, wid);
    }

    let worker_count = cur.get_u32().map_err(|e| e.to_string())? as usize;
    if worker_count.saturating_mul(64) > cur.remaining() {
        return Err("truncated membership snapshot worker table".into());
    }
    let mut workers = BTreeMap::new();
    for _ in 0..worker_count {
        let rec = cur.get_worker_record().map_err(|e| e.to_string())?;
        workers.insert(rec.worker_id, rec);
    }

    let group_count = cur.get_u32().map_err(|e| e.to_string())? as usize;
    if group_count.saturating_mul(13) > cur.remaining() {
        return Err("truncated membership snapshot group directory".into());
    }
    let mut groups = BTreeMap::new();
    for _ in 0..group_count {
        let gid = cur.get_group_id().map_err(|e| e.to_string())?;
        let replicas = cur.get_replicas().map_err(|e| e.to_string())?;
        groups.insert(gid, replicas);
    }

    let region_count = cur.get_u32().map_err(|e| e.to_string())? as usize;
    // Minimum encoded size per RegionStatusRecord:
    // 2 (region_id len) + 1 (state) + 8 (epoch) + 8 (updated_at_unix_ms) + 2 (reason len) = 21 bytes.
    if region_count.saturating_mul(21) > cur.remaining() {
        return Err("truncated membership snapshot region status table".into());
    }
    let mut regions = BTreeMap::new();
    for _ in 0..region_count {
        let rec = cur.get_region_status_record().map_err(|e| e.to_string())?;
        regions.insert(rec.region_id.clone(), rec);
    }
    cur.ensure_empty().map_err(|e| e.to_string())?;

    // Rebuild local monotonic lease timers with a full safe grace window from `Instant::now()`
    // so snapshot install/recovery never prematurely fences live workers.
    let now = Instant::now();
    let mut local_deadlines = HashMap::with_capacity(workers.len());
    for (&wid, rec) in &workers {
        if !rec.status.is_departed() {
            let dur = Duration::from_millis(rec.lease_duration_ms.min(MAX_LEASE_DURATION_MS));
            if let Some(expires_at) = now.checked_add(dur) {
                let drain_deadline_at = match rec.status {
                    WorkerStatus::Draining { drain_until_ms } => now.checked_add(
                        Duration::from_millis(drain_until_ms.min(MAX_LEASE_DURATION_MS)),
                    ),
                    _ => None,
                };
                local_deadlines.insert(
                    wid,
                    LocalLeaseDeadline {
                        expires_at,
                        drain_deadline_at,
                    },
                );
            }
        }
    }

    // Identify any previously live workers that are now departed or absent in
    // the restored snapshot so departure hooks (switch/edge cache eviction) run.
    let mut newly_departed: Vec<(WorkerId, LeaseTerm, DepartureReason)> = Vec::new();
    for (&wid, old_rec) in &sm.workers {
        if old_rec.status.is_departed() {
            continue;
        }
        match workers.get(&wid) {
            Some(new_rec) => {
                if let WorkerStatus::Departed { reason } = new_rec.status {
                    newly_departed.push((wid, new_rec.lease_term, reason));
                }
            }
            None => {
                newly_departed.push((wid, old_rec.lease_term, DepartureReason::LeaseExpired));
            }
        }
    }

    sm.next_worker_id = next_worker_id.max(1);
    sm.next_lease_term = next_lease_term.max(1);
    sm.last_applied_index = last_applied_index;
    sm.last_event_seq = sm.events.current_seq();
    sm.identity_to_worker = identity_to_worker;
    sm.workers = workers;
    sm.groups = groups;
    sm.regions = regions;
    sm.local_deadlines = local_deadlines;

    // Disconnect existing event subscribers (while keeping the hub open for
    // reconnects) so lagged/snapshotted followers force clients to resync cleanly.
    sm.events.disconnect_subscribers();
    for (wid, lt, reason) in newly_departed {
        sm.events.notify_departure_hooks(wid, lt, reason);
    }
    Ok(())
}
