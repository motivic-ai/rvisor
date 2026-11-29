//! Snapshot, resume, and clone hygiene (`DataSessionSnapshot`) for warden-side data state.
//!
//! # Resume vs Clone Semantics
//!
//! - **Resume (`DataSessionSnapshot::restore_resume`):**
//!   - Preserves all open Ring reader cursors so stream consumption continues cleanly from the
//!     exact checkpoint sequence number.
//!   - Preserves previously held leases inside [`LeaseGuardian`] **marked as
//!     `needs_verification = true`** so local fast checks return
//!     [`super::guardian::LocalLeaseStatus::NeedsVerification`] and the warden MUST perform a
//!     server-side `check`/renewal before letting the guest resume under that lock.
//!   - Preserves recorded in-flight queue claims so the resumed sandbox can verify or nack them.
//!
//! - **Clone (`DataSessionSnapshot::restore_clone`):**
//!   - Preserves all read-only Ring reader cursor positions so the clone starts reading streams at
//!     the checkpoint offset.
//!   - **STRIPS 100% of held locks/leases** (clears `LeaseGuardian` and installs ZERO leases).
//!   - **STRIPS 100% of in-flight queue claims** (returns an empty `in_flight_claims` list).
//!   - Guarantees two clones can NEVER believe they share an exclusive lock or queue delivery!

use std::collections::HashSet;
use std::time::{Duration, Instant};

use rvisor_lease::FencingToken;

use super::client::WardenDataClient;
use super::error::WardenDataError;
use super::guardian::{HeldLeaseRecord, LeaseGuardian, LeaseKind};
use super::proto::{MAX_BATCH_ITEMS, MAX_NAME_LEN, WireReader, duration_to_ms_ceil};

/// Magic bytes prefixing every encoded [`DataSessionSnapshot`] (`"RVDS"`).
pub const DATA_SNAPSHOT_MAGIC: [u8; 4] = *b"RVDS";

/// Current binary version for [`DataSessionSnapshot`].
pub const WARDEN_DATA_SNAPSHOT_VERSION: u16 = 1;

/// Oldest binary version accepted by [`DataSessionSnapshot::decode`].
pub const MIN_WARDEN_DATA_SNAPSHOT_VERSION: u16 = 1;

/// Saved Ring reader cursor inside a [`DataSessionSnapshot`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SnapshotRingCursor {
    pub ring_name: String,
    pub reader_id: u64,
    pub cursor: u64,
}

/// Saved distributed lease record inside a [`DataSessionSnapshot`].
///
/// Stores portable wall-clock deadline and safety margin in milliseconds (never process-local
/// `Instant`) so snapshots remain portable across hosts and reboots.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SnapshotHeldLease {
    pub object_id: u64,
    pub resource: String,
    pub kind: LeaseKind,
    pub fencing_token: FencingToken,
    pub wall_deadline_ms: u64,
    pub safety_margin_ms: u64,
    pub reentrant_depth: u32,
}

impl From<&HeldLeaseRecord> for SnapshotHeldLease {
    fn from(rec: &HeldLeaseRecord) -> Self {
        Self {
            object_id: rec.object_id,
            resource: rec.resource.clone(),
            kind: rec.kind,
            fencing_token: rec.fencing_token,
            wall_deadline_ms: rec.wall_deadline_ms,
            safety_margin_ms: duration_to_ms_ceil(rec.safety_margin),
            reentrant_depth: rec.reentrant_depth,
        }
    }
}

/// Saved in-flight competing-queue delivery claim inside a [`DataSessionSnapshot`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SnapshotQueueClaim {
    pub queue_name: String,
    pub delivery_id: u64,
    pub seq: u64,
}

/// Whether a [`DataSessionSnapshot`] was restored as a same-identity resume or a fresh clone.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum RestoreMode {
    Resume,
    Clone,
}

/// Result of restoring a [`DataSessionSnapshot`] into a [`LeaseGuardian`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RestoredDataSession {
    pub mode: RestoreMode,
    pub sandbox_id: u64,
    /// Open read-only Ring cursors to seek on reconnect.
    pub ring_cursors: Vec<SnapshotRingCursor>,
    /// Leases restored onto `LeaseGuardian` with `needs_verification = true` (ALWAYS empty for
    /// [`RestoreMode::Clone`]).
    pub leases_requiring_verification: Vec<SnapshotHeldLease>,
    /// In-flight queue claims from the snapshot (ALWAYS empty for [`RestoreMode::Clone`]).
    pub in_flight_claims: Vec<SnapshotQueueClaim>,
}

impl RestoredDataSession {
    /// Apply restored Ring cursors to a connected [`WardenDataClient`] and clear any stale local
    /// queue claims when restoring in [`RestoreMode::Clone`].
    pub fn apply_to_client(&self, client: &mut WardenDataClient) -> Result<(), WardenDataError> {
        if self.mode == RestoreMode::Clone {
            client.clear_in_flight_claims();
        }
        let _ = client.restore_ring_cursors(&self.ring_cursors)?;
        Ok(())
    }
}

/// Portable, versioned binary snapshot of a sandbox's warden-side data state (open Ring cursors,
/// held distributed leases, and in-flight Queue claims).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DataSessionSnapshot {
    pub version: u16,
    pub sandbox_id: u64,
    pub ring_cursors: Vec<SnapshotRingCursor>,
    pub held_leases: Vec<SnapshotHeldLease>,
    pub in_flight_claims: Vec<SnapshotQueueClaim>,
}

impl DataSessionSnapshot {
    /// Capture a snapshot from explicit components.
    pub fn capture(
        sandbox_id: u64,
        ring_cursors: Vec<SnapshotRingCursor>,
        guardian: &LeaseGuardian,
        in_flight_claims: Vec<SnapshotQueueClaim>,
    ) -> Self {
        let held_leases = guardian
            .held_leases()
            .iter()
            .map(SnapshotHeldLease::from)
            .collect();
        Self {
            version: WARDEN_DATA_SNAPSHOT_VERSION,
            sandbox_id,
            ring_cursors,
            held_leases,
            in_flight_claims,
        }
    }

    /// Capture a snapshot directly from a live [`WardenDataClient`] and [`LeaseGuardian`].
    pub fn capture_from_session(client: &WardenDataClient, guardian: &LeaseGuardian) -> Self {
        Self::capture(
            client.sandbox_id(),
            client.ring_cursors_snapshot(),
            guardian,
            client.in_flight_claims_snapshot(),
        )
    }

    /// Encode this snapshot into a deterministic little-endian binary buffer.
    pub fn encode(&self) -> Result<Vec<u8>, WardenDataError> {
        let mut out = Vec::with_capacity(128);
        out.extend_from_slice(&DATA_SNAPSHOT_MAGIC);
        out.extend_from_slice(&self.version.to_le_bytes());
        out.extend_from_slice(&self.sandbox_id.to_le_bytes());

        write_count(&mut out, self.ring_cursors.len(), "ring_cursors")?;
        for c in &self.ring_cursors {
            write_str(&mut out, &c.ring_name)?;
            out.extend_from_slice(&c.reader_id.to_le_bytes());
            out.extend_from_slice(&c.cursor.to_le_bytes());
        }

        write_count(&mut out, self.held_leases.len(), "held_leases")?;
        let mut seen_leases = HashSet::with_capacity(self.held_leases.len().min(1024));
        for l in &self.held_leases {
            if l.safety_margin_ms == 0 {
                return Err(WardenDataError::Snapshot(format!(
                    "held lease safety_margin_ms must be >= 1 for object_id={} resource={:?}",
                    l.object_id, l.resource
                )));
            }
            if !seen_leases.insert((l.object_id, l.resource.as_str())) {
                return Err(WardenDataError::Snapshot(format!(
                    "duplicate held lease entry for object_id={} resource={:?}",
                    l.object_id, l.resource
                )));
            }
            out.extend_from_slice(&l.object_id.to_le_bytes());
            write_str(&mut out, &l.resource)?;
            out.push(l.kind as u8);
            out.extend_from_slice(&l.fencing_token.0.to_le_bytes());
            out.extend_from_slice(&l.wall_deadline_ms.to_le_bytes());
            out.extend_from_slice(&l.safety_margin_ms.to_le_bytes());
            out.extend_from_slice(&l.reentrant_depth.to_le_bytes());
        }

        write_count(&mut out, self.in_flight_claims.len(), "in_flight_claims")?;
        for q in &self.in_flight_claims {
            write_str(&mut out, &q.queue_name)?;
            out.extend_from_slice(&q.delivery_id.to_le_bytes());
            out.extend_from_slice(&q.seq.to_le_bytes());
        }

        Ok(out)
    }

    /// Decode and validate a [`DataSessionSnapshot`] from its versioned binary format.
    pub fn decode(bytes: &[u8]) -> Result<Self, WardenDataError> {
        let mut r = WireReader::new(bytes);
        let magic = r
            .take(4)
            .map_err(|e| WardenDataError::Snapshot(e.to_string()))?;
        if magic != DATA_SNAPSHOT_MAGIC {
            return Err(WardenDataError::Snapshot(
                "invalid DataSessionSnapshot magic".into(),
            ));
        }
        let version = r
            .get_u16()
            .map_err(|e| WardenDataError::Snapshot(e.to_string()))?;
        if !(MIN_WARDEN_DATA_SNAPSHOT_VERSION..=WARDEN_DATA_SNAPSHOT_VERSION).contains(&version) {
            return Err(WardenDataError::UnsupportedVersion {
                found: version,
                min: MIN_WARDEN_DATA_SNAPSHOT_VERSION,
                max: WARDEN_DATA_SNAPSHOT_VERSION,
            });
        }
        let sandbox_id = r
            .get_u64()
            .map_err(|e| WardenDataError::Snapshot(e.to_string()))?;

        let n_rings = read_count(&mut r, "ring_cursors")?;
        let mut ring_cursors = Vec::with_capacity(n_rings.min(1024));
        for _ in 0..n_rings {
            let ring_name = r
                .get_str(MAX_NAME_LEN)
                .map_err(|e| WardenDataError::Snapshot(e.to_string()))?
                .to_owned();
            let reader_id = r
                .get_u64()
                .map_err(|e| WardenDataError::Snapshot(e.to_string()))?;
            let cursor = r
                .get_u64()
                .map_err(|e| WardenDataError::Snapshot(e.to_string()))?;
            ring_cursors.push(SnapshotRingCursor {
                ring_name,
                reader_id,
                cursor,
            });
        }

        let n_leases = read_count(&mut r, "held_leases")?;
        let mut held_leases = Vec::with_capacity(n_leases.min(1024));
        let mut seen_leases = HashSet::with_capacity(n_leases.min(1024));
        for _ in 0..n_leases {
            let object_id = r
                .get_u64()
                .map_err(|e| WardenDataError::Snapshot(e.to_string()))?;
            let resource = r
                .get_str(MAX_NAME_LEN)
                .map_err(|e| WardenDataError::Snapshot(e.to_string()))?
                .to_owned();
            if !seen_leases.insert((object_id, resource.clone())) {
                return Err(WardenDataError::Snapshot(format!(
                    "duplicate held lease entry for object_id={object_id} resource={resource:?}"
                )));
            }
            let kind_raw = r
                .get_u8()
                .map_err(|e| WardenDataError::Snapshot(e.to_string()))?;
            let kind = LeaseKind::from_u8(kind_raw).ok_or_else(|| {
                WardenDataError::Snapshot(format!("unknown LeaseKind discriminant {kind_raw}"))
            })?;
            let fencing_token = FencingToken(
                r.get_u64()
                    .map_err(|e| WardenDataError::Snapshot(e.to_string()))?,
            );
            let wall_deadline_ms = r
                .get_u64()
                .map_err(|e| WardenDataError::Snapshot(e.to_string()))?;
            let safety_margin_ms = r
                .get_u64()
                .map_err(|e| WardenDataError::Snapshot(e.to_string()))?;
            if safety_margin_ms == 0 {
                return Err(WardenDataError::Snapshot(format!(
                    "held lease safety_margin_ms must be >= 1 for object_id={object_id} resource={resource:?}"
                )));
            }
            let reentrant_depth = r
                .get_u32()
                .map_err(|e| WardenDataError::Snapshot(e.to_string()))?;
            held_leases.push(SnapshotHeldLease {
                object_id,
                resource,
                kind,
                fencing_token,
                wall_deadline_ms,
                safety_margin_ms,
                reentrant_depth: reentrant_depth.max(1),
            });
        }

        let n_claims = read_count(&mut r, "in_flight_claims")?;
        let mut in_flight_claims = Vec::with_capacity(n_claims.min(1024));
        for _ in 0..n_claims {
            let queue_name = r
                .get_str(MAX_NAME_LEN)
                .map_err(|e| WardenDataError::Snapshot(e.to_string()))?
                .to_owned();
            let delivery_id = r
                .get_u64()
                .map_err(|e| WardenDataError::Snapshot(e.to_string()))?;
            let seq = r
                .get_u64()
                .map_err(|e| WardenDataError::Snapshot(e.to_string()))?;
            in_flight_claims.push(SnapshotQueueClaim {
                queue_name,
                delivery_id,
                seq,
            });
        }

        r.expect_eof()
            .map_err(|e| WardenDataError::Snapshot(e.to_string()))?;

        Ok(Self {
            version,
            sandbox_id,
            ring_cursors,
            held_leases,
            in_flight_claims,
        })
    }

    /// Restore this snapshot for a **resume** of the same sandbox identity:
    /// - Validates all held leases (unique `(object_id, resource)`, `safety_margin_ms >= 1`)
    ///   atomically BEFORE clearing or mutating `guardian`.
    /// - Preserves open Ring cursors.
    /// - Installs all previously held leases onto `guardian` marked with
    ///   `needs_verification = true` so the warden MUST verify each lease with the server before
    ///   resuming guest execution.
    pub fn restore_resume(
        &self,
        guardian: &LeaseGuardian,
        now: Instant,
    ) -> Result<RestoredDataSession, WardenDataError> {
        let mut seen = HashSet::with_capacity(self.held_leases.len());
        let mut pending = Vec::with_capacity(self.held_leases.len());
        for lease in &self.held_leases {
            if lease.safety_margin_ms == 0 {
                return Err(WardenDataError::Snapshot(format!(
                    "held lease safety_margin_ms must be >= 1 for object_id={} resource={:?}",
                    lease.object_id, lease.resource
                )));
            }
            if !seen.insert((lease.object_id, lease.resource.as_str())) {
                return Err(WardenDataError::Snapshot(format!(
                    "duplicate held lease entry for object_id={} resource={:?}",
                    lease.object_id, lease.resource
                )));
            }
            pending.push(
                HeldLeaseRecord::new_pending_verification(
                    lease.object_id,
                    lease.resource.clone(),
                    lease.kind,
                    lease.fencing_token,
                    now,
                    lease.wall_deadline_ms,
                    Duration::from_millis(lease.safety_margin_ms),
                )
                .with_reentrant_depth(lease.reentrant_depth),
            );
        }

        guardian.clear_all_leases();
        for rec in pending {
            guardian.register_lease(rec)?;
        }

        Ok(RestoredDataSession {
            mode: RestoreMode::Resume,
            sandbox_id: self.sandbox_id,
            ring_cursors: self.ring_cursors.clone(),
            leases_requiring_verification: self.held_leases.clone(),
            in_flight_claims: self.in_flight_claims.clone(),
        })
    }

    /// Restore this snapshot for a **clone** with a new sandbox identity:
    /// - Preserves read-only Ring cursor positions.
    /// - **Strips 100% of held locks/leases** from `guardian` (zero leases inherited!).
    /// - **Strips 100% of in-flight queue claims** (zero claims inherited!).
    pub fn restore_clone(
        &self,
        new_sandbox_id: u64,
        guardian: &LeaseGuardian,
    ) -> RestoredDataSession {
        guardian.clear_all_leases();
        RestoredDataSession {
            mode: RestoreMode::Clone,
            sandbox_id: new_sandbox_id,
            ring_cursors: self.ring_cursors.clone(),
            leases_requiring_verification: Vec::new(),
            in_flight_claims: Vec::new(),
        }
    }
}

fn write_count(out: &mut Vec<u8>, len: usize, label: &str) -> Result<(), WardenDataError> {
    if len > MAX_BATCH_ITEMS {
        return Err(WardenDataError::Snapshot(format!(
            "{label} length {len} exceeds maximum {MAX_BATCH_ITEMS}"
        )));
    }
    out.extend_from_slice(&(len as u32).to_le_bytes());
    Ok(())
}

fn read_count(r: &mut WireReader<'_>, label: &str) -> Result<usize, WardenDataError> {
    let n = r
        .get_u32()
        .map_err(|e| WardenDataError::Snapshot(e.to_string()))? as usize;
    if n > MAX_BATCH_ITEMS {
        return Err(WardenDataError::Snapshot(format!(
            "{label} count {n} exceeds maximum {MAX_BATCH_ITEMS}"
        )));
    }
    Ok(n)
}

fn write_str(out: &mut Vec<u8>, s: &str) -> Result<(), WardenDataError> {
    if s.len() > MAX_NAME_LEN {
        return Err(WardenDataError::Snapshot(format!(
            "string length {} exceeds maximum {MAX_NAME_LEN}",
            s.len()
        )));
    }
    out.extend_from_slice(&(s.len() as u32).to_le_bytes());
    out.extend_from_slice(s.as_bytes());
    Ok(())
}
