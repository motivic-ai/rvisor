//! Pluggable backing seam and strict binary encoding for [`crate::FunctionPoolStore`].
//!
//! Isolates function pool persistence behind [`FunctionStoreBacking`] (load all, read one,
//! compare-and-set one over raw bytes) with an in-memory default ([`MemoryFunctionBacking`])
//! and typed errors for store unavailability and lost compare-and-set races.
//!
//! ## Binary Entry Layout (version 2)
//!
//! Every stored value in the `functions` dict encodes one `FunctionPoolEntry` in canonical
//! little-endian binary format with explicit lengths, bounded counts, and no trailing bytes.
//! Unknown versions, invalid enum discriminants, unknown flag bits, non-UTF-8 strings,
//! unsorted/duplicate revision numbers, and trailing bytes are refused on decode.
//!
//! Note: the last `QueueSample` posted with `POST /v1/internal/functions/scale` is **not**
//! stored in this encoding; it is refreshed every few seconds by the autoscaler and is not
//! needed after an API restart.
//!
//! ## Pending-Slot Recovery and Orphan Bounds
//!
//! Replica start intents (`pending_slots`) rely on `rvisor-infra-log`'s `RequestId` dedup
//! table to recover a job id created before a crash or lost compare-and-set. The log retains
//! each create request id until the create's deadline (`DEFAULT_DEADLINE_OFFSET_MS`). Past
//! that deadline, if the log has forgotten (pruned) a request id, a retry creates a second job
//! and the first keeps running untracked; if the log answers `RequestExpired`, the slot is
//! dropped (which also leaves any still-running job for that slot untracked). While any API
//! process runs, the background poll (`FUNCTION_STORE_POLL_INTERVAL`) resolves pending slots
//! and undelivered stops well within that window.
//!
//! A process that creates a job for a pending slot and loses its compare-and-set stops that
//! job if the re-read entry neither tracks it nor still lists the slot as pending, or records it
//! as `stopping` (not `terminate_delivered`) on the same Function and revision when that terminate
//! fails so the poll finishes it. If that process dies before stopping or recording it, having
//! lost the race to a slot release, or if the terminate and its retry both fail when there is
//! nowhere to record it (entry deleted, deleted and recreated, revision retired, or replica list
//! at `MAX_ENCODED_REPLICAS_PER_REVISION`), that job remains running untracked.
//!
//! ```text
//! Offset / Field                  Type / Format
//! ------------------------------------------------------------------------
//! magic                           [u8; 4] = b"RVFN"
//! version                         u16 LE  = 2
//! generation                      u64 LE  (>= 1)
//! slot_seed                       [u8; 16]
//! highest_revision                u64 LE  (>= 1)
//!
//! -- current: FunctionPoolRecord --
//! tenant_id                       u64 LE
//! name                            u16 LE len (1..=63) + UTF-8 bytes
//! revision                        u64 LE  (1..=highest_revision, must exist in revisions)
//! image                           opt_str: u8 tag (0=None, 1=Some) [+ u32 LE len + UTF-8]
//! spec_digest                     opt_str: u8 tag (0=None, 1=Some) [+ u32 LE len + UTF-8]
//! queue_object_id                 u64 LE  (> 0)
//! shape_class                     u32 LE
//! cpu_millis                      u32 LE  (> 0)
//! memory_mib                      u32 LE  (> 0)
//! tier                            u8      (0=OnDemand, 1=Spot, 2=Batch)
//! runtime                         u8      (0=Rvisor, 1=Bare)
//! target_concurrency              u32 LE  (>= 1)
//! max_concurrency                 u32 LE  (>= target_concurrency)
//! min_replicas                    u32 LE  (<= max_replicas)
//! max_replicas                    u32 LE  (<= MAX_ENCODED_REPLICAS_PER_REVISION)
//! buffer_replicas                 u32 LE
//! scaleup_window_ms               u64 LE  (<= MAX_SCALE_WINDOW_MS)
//! scaledown_window_ms             u64 LE  (<= MAX_SCALE_WINDOW_MS)
//! stale_after_ms                  u64 LE  (> 0)
//! queue_age_target_ms             u8 tag (0=None, 1=Some) [+ u64 LE (> 0)]
//! max_queued                      u8 tag (0=None, 1=Some) [+ u64 LE (1..=MAX_FUNCTION_MAX_QUEUED)]
//! created_at_unix_ms              u64 LE
//! updated_at_unix_ms              u64 LE
//!
//! -- retained revisions (sorted strictly ascending by revision) --
//! revision_count                  u16 LE  (1..=MAX_FUNCTION_REVISIONS)
//! for each revision:
//!   revision                      u64 LE  (1..=highest_revision, strictly increasing)
//!   image                         opt_str
//!   spec_digest                   opt_str
//!   queue_object_id               u64 LE  (> 0)
//!   created_at_unix_ms            u64 LE
//!   desired_replicas              u32 LE
//!   next_replica_slot             u64 LE
//!   admission_hold_until_unix_ms  u64 LE
//!   replica_count                 u32 LE  (<= MAX_ENCODED_REPLICAS_PER_REVISION)
//!   for each tracked replica:
//!     job_id.shard                u16 LE
//!     job_id.sequence             u64 LE
//!     flags                       u8      (bit 0 = stopping; bit 1 = terminate_delivered,
//!                                          only valid when bit 0 is set; bits 2..=7 = 0)
//!   pending_slot_count            u32 LE  (<= MAX_ENCODED_REPLICAS_PER_REVISION)
//!   for each pending slot (strictly ascending, each < next_replica_slot):
//!     slot                        u64 LE
//! ```

use std::collections::BTreeMap;
use std::fmt;
use std::sync::{Mutex, RwLock};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_infra_data::{CreateOrOpenReq, DataClient, DataError, MAX_DATA_FRAME_LEN, ObjectKind};
use rvisor_protocol::{JobId, JobRuntime, JobTier, TenantId};

use crate::functions::{
    FunctionPoolEntry, FunctionPoolRecord, FunctionRevision, MAX_FUNCTION_NAME_LEN,
    MAX_FUNCTION_REVISIONS, StoredRevision, TrackedReplica, validate_function_name,
};

/// Namespace used in `rvisor-infra-data` for control-plane function pool state.
pub const FUNCTION_STORE_NAMESPACE: &str = "rvisor.control";

/// Dict name inside [`FUNCTION_STORE_NAMESPACE`] storing encoded function pool entries.
pub const FUNCTION_STORE_DICT: &str = "functions";

/// Response header attached to `/v1/functions*` and `/v1/internal/functions` read responses
/// when the backing store is unreachable and the response is served from the local cache.
pub const FUNCTION_CACHE_AGE_HEADER: &str = "X-Rvisor-Cache-Age-Ms";

/// Background poll interval for refreshing the in-process function pool cache from the backing.
pub const FUNCTION_STORE_POLL_INTERVAL: Duration = Duration::from_secs(1);

/// Maximum compare-and-set retries per mutation before answering `503` with a retryable code.
pub(crate) const MAX_FUNCTION_CAS_RETRIES: usize = 64;

const DATA_RPC_TIMEOUT: Duration = Duration::from_secs(2);
const DATA_FAILOVER_BUDGET: Duration = Duration::from_millis(2500);
const DATA_INITIAL_BACKOFF: Duration = Duration::from_millis(15);
const DATA_MAX_BACKOFF: Duration = Duration::from_millis(200);
const MAX_ALL_CONNECT_FAIL_ROUNDS: usize = 3;
const MAX_IDLE_DATA_CLIENTS: usize = 16;
const DICT_KEYS_PAGE_LIMIT: u32 = 1024;
/// Maximum keys fetched per `DictGet` batch so even a full batch of max-size entries fits
/// inside one `rvisor-infra-data` response frame (`MAX_DATA_FRAME_LEN`).
const DICT_GET_BATCH_SIZE: usize = 10;
const DICT_GET_RESPONSE_HEADER_BYTES: usize = 4;
const DICT_GET_RESPONSE_PER_ENTRY_OVERHEAD: usize = 1 + 8 + 4;

/// Magic header for encoded function pool entries.
pub(crate) const FUNCTION_ENTRY_MAGIC: [u8; 4] = *b"RVFN";
/// Current (and only accepted) binary encoding version.
pub(crate) const FUNCTION_ENTRY_VERSION: u16 = 2;
/// Maximum byte length of an encoded optional string (`image` or `spec_digest`).
pub(crate) const MAX_ENCODED_STRING_LEN: usize = 4096;
/// Maximum number of tracked replicas (and pending slots) encoded per retained revision.
pub(crate) const MAX_ENCODED_REPLICAS_PER_REVISION: usize = 4096;
/// Maximum total encoded byte length of one function pool entry (accommodates the largest
/// valid entry with 16 revisions, 4,096 replicas, 4,096 pending slots, and 4 KiB strings).
pub(crate) const MAX_ENCODED_ENTRY_BYTES: usize = 1_536 * 1024;

const REPLICA_FLAG_STOPPING: u8 = 0x01;
const REPLICA_FLAG_TERMINATE_DELIVERED: u8 = 0x02;
const REPLICA_FLAGS_KNOWN: u8 = REPLICA_FLAG_STOPPING | REPLICA_FLAG_TERMINATE_DELIVERED;
const ENCODED_REPLICA_BYTES: usize = 2 + 8 + 1;
const ENCODED_PENDING_SLOT_BYTES: usize = 8;

const ENCODED_OPT_STR_MAX_BYTES: usize = 1 + 4 + MAX_ENCODED_STRING_LEN;
const ENCODED_RECORD_MAX_BYTES: usize = 8
    + (2 + MAX_FUNCTION_NAME_LEN)
    + 8
    + ENCODED_OPT_STR_MAX_BYTES * 2
    + 8
    + 4 * 3
    + 2
    + 4 * 5
    + 8 * 3
    + (1 + 8) * 2
    + 8 * 2;
const ENCODED_REVISION_MAX_BYTES: usize = 8
    + ENCODED_OPT_STR_MAX_BYTES * 2
    + 8
    + 8
    + 4
    + 8
    + 8
    + 4
    + MAX_ENCODED_REPLICAS_PER_REVISION * ENCODED_REPLICA_BYTES
    + 4
    + MAX_ENCODED_REPLICAS_PER_REVISION * ENCODED_PENDING_SLOT_BYTES;
const WORST_CASE_ENCODED_ENTRY_BYTES: usize = 4
    + 2
    + 8
    + 16
    + 8
    + ENCODED_RECORD_MAX_BYTES
    + 2
    + MAX_FUNCTION_REVISIONS * ENCODED_REVISION_MAX_BYTES;

const _: () = assert!(WORST_CASE_ENCODED_ENTRY_BYTES <= MAX_ENCODED_ENTRY_BYTES);
const _: () = assert!(DICT_GET_BATCH_SIZE <= 14);
const _: () = assert!(
    DICT_GET_RESPONSE_HEADER_BYTES
        + DICT_GET_BATCH_SIZE * (DICT_GET_RESPONSE_PER_ENTRY_OVERHEAD + MAX_ENCODED_ENTRY_BYTES)
        <= MAX_DATA_FRAME_LEN as usize
);

/// Format the backing key (`<tenant_id>/<name>`) for one function pool entry.
pub(crate) fn function_store_key(tenant_id: TenantId, name: &str) -> String {
    format!("{tenant_id}/{name}")
}

/// Parse a `<tenant_id>/<name>` backing key, rejecting malformed keys.
pub(crate) fn parse_function_store_key(key: &str) -> Option<(TenantId, String)> {
    let (tid_str, name) = key.split_once('/')?;
    let tenant_id = tid_str.parse::<TenantId>().ok()?;
    validate_function_name(name).ok()?;
    Some((tenant_id, name.to_owned()))
}

/// Error returned while encoding or decoding a [`FunctionPoolEntry`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct EntryCodecError(pub(crate) String);

impl fmt::Display for EntryCodecError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for EntryCodecError {}

fn tier_to_byte(tier: JobTier) -> u8 {
    match tier {
        JobTier::OnDemand => 0,
        JobTier::Spot => 1,
        JobTier::Batch => 2,
    }
}

fn tier_from_byte(b: u8) -> Result<JobTier, EntryCodecError> {
    match b {
        0 => Ok(JobTier::OnDemand),
        1 => Ok(JobTier::Spot),
        2 => Ok(JobTier::Batch),
        other => Err(EntryCodecError(format!("unknown job tier byte {other}"))),
    }
}

fn runtime_to_byte(runtime: JobRuntime) -> u8 {
    match runtime {
        JobRuntime::Rvisor => 0,
        JobRuntime::Bare => 1,
        JobRuntime::Vivid => 2,
    }
}

fn runtime_from_byte(b: u8) -> Result<JobRuntime, EntryCodecError> {
    match b {
        0 => Ok(JobRuntime::Rvisor),
        1 => Ok(JobRuntime::Bare),
        2 => Err(EntryCodecError(
            crate::routes::VIVID_SANDBOX_ONLY.to_owned(),
        )),
        other => Err(EntryCodecError(format!("unknown job runtime byte {other}"))),
    }
}

fn write_opt_str(
    out: &mut Vec<u8>,
    s: &Option<String>,
    field: &str,
) -> Result<(), EntryCodecError> {
    match s {
        None => {
            out.push(0);
            Ok(())
        }
        Some(v) => {
            if v.len() > MAX_ENCODED_STRING_LEN {
                return Err(EntryCodecError(format!(
                    "`{field}` length {} exceeds max {MAX_ENCODED_STRING_LEN}",
                    v.len()
                )));
            }
            out.push(1);
            out.extend_from_slice(&(v.len() as u32).to_le_bytes());
            out.extend_from_slice(v.as_bytes());
            Ok(())
        }
    }
}

/// Encode a [`FunctionPoolEntry`] into its canonical version-2 binary representation.
pub(crate) fn encode_entry(entry: &FunctionPoolEntry) -> Result<Vec<u8>, EntryCodecError> {
    if entry.generation == 0 {
        return Err(EntryCodecError("`generation` must be >= 1".to_owned()));
    }
    if entry.highest_revision == 0 {
        return Err(EntryCodecError(
            "`highest_revision` must be >= 1".to_owned(),
        ));
    }
    if entry.revisions.is_empty() || entry.revisions.len() > MAX_FUNCTION_REVISIONS {
        return Err(EntryCodecError(format!(
            "revision count {} out of bounds (1..={MAX_FUNCTION_REVISIONS})",
            entry.revisions.len()
        )));
    }
    if entry.current.name.len() > MAX_FUNCTION_NAME_LEN {
        return Err(EntryCodecError(format!(
            "`name` length {} exceeds max {MAX_FUNCTION_NAME_LEN}",
            entry.current.name.len()
        )));
    }

    let mut out = Vec::with_capacity(256);
    out.extend_from_slice(&FUNCTION_ENTRY_MAGIC);
    out.extend_from_slice(&FUNCTION_ENTRY_VERSION.to_le_bytes());
    out.extend_from_slice(&entry.generation.to_le_bytes());
    out.extend_from_slice(&entry.slot_seed);
    out.extend_from_slice(&entry.highest_revision.to_le_bytes());

    let cur = &entry.current;
    out.extend_from_slice(&cur.tenant_id.to_le_bytes());
    out.extend_from_slice(&(cur.name.len() as u16).to_le_bytes());
    out.extend_from_slice(cur.name.as_bytes());
    out.extend_from_slice(&cur.revision.to_le_bytes());
    write_opt_str(&mut out, &cur.image, "current.image")?;
    write_opt_str(&mut out, &cur.spec_digest, "current.spec_digest")?;
    out.extend_from_slice(&cur.queue_object_id.to_le_bytes());
    out.extend_from_slice(&cur.shape_class.to_le_bytes());
    out.extend_from_slice(&cur.cpu_millis.to_le_bytes());
    out.extend_from_slice(&cur.memory_mib.to_le_bytes());
    out.push(tier_to_byte(cur.tier));
    out.push(runtime_to_byte(cur.runtime));
    out.extend_from_slice(&cur.target_concurrency.to_le_bytes());
    out.extend_from_slice(&cur.max_concurrency.to_le_bytes());
    out.extend_from_slice(&cur.min_replicas.to_le_bytes());
    out.extend_from_slice(&cur.max_replicas.to_le_bytes());
    out.extend_from_slice(&cur.buffer_replicas.to_le_bytes());
    out.extend_from_slice(&cur.scaleup_window_ms.to_le_bytes());
    out.extend_from_slice(&cur.scaledown_window_ms.to_le_bytes());
    out.extend_from_slice(&cur.stale_after_ms.to_le_bytes());
    match cur.queue_age_target_ms {
        None => out.push(0),
        Some(ms) => {
            out.push(1);
            out.extend_from_slice(&ms.to_le_bytes());
        }
    }
    match cur.max_queued {
        None => out.push(0),
        Some(mq) => {
            out.push(1);
            out.extend_from_slice(&mq.to_le_bytes());
        }
    }
    out.extend_from_slice(&cur.created_at_unix_ms.to_le_bytes());
    out.extend_from_slice(&cur.updated_at_unix_ms.to_le_bytes());

    out.extend_from_slice(&(entry.revisions.len() as u16).to_le_bytes());
    for (&rev_key, rev) in &entry.revisions {
        if rev.meta.revision != rev_key {
            return Err(EntryCodecError(format!(
                "revision map key {rev_key} does not match meta.revision {}",
                rev.meta.revision
            )));
        }
        if rev.replicas.len() > MAX_ENCODED_REPLICAS_PER_REVISION {
            return Err(EntryCodecError(format!(
                "revision {} replica count {} exceeds max {MAX_ENCODED_REPLICAS_PER_REVISION}",
                rev.meta.revision,
                rev.replicas.len()
            )));
        }
        if rev.pending_slots.len() > MAX_ENCODED_REPLICAS_PER_REVISION {
            return Err(EntryCodecError(format!(
                "revision {} pending slot count {} exceeds max {MAX_ENCODED_REPLICAS_PER_REVISION}",
                rev.meta.revision,
                rev.pending_slots.len()
            )));
        }
        out.extend_from_slice(&rev.meta.revision.to_le_bytes());
        write_opt_str(&mut out, &rev.meta.image, "revision.image")?;
        write_opt_str(&mut out, &rev.meta.spec_digest, "revision.spec_digest")?;
        out.extend_from_slice(&rev.meta.queue_object_id.to_le_bytes());
        out.extend_from_slice(&rev.meta.created_at_unix_ms.to_le_bytes());
        out.extend_from_slice(&rev.desired_replicas.to_le_bytes());
        out.extend_from_slice(&rev.next_replica_slot.to_le_bytes());
        out.extend_from_slice(&rev.admission_hold_until_unix_ms.to_le_bytes());
        out.extend_from_slice(&(rev.replicas.len() as u32).to_le_bytes());
        for rep in &rev.replicas {
            if rep.terminate_delivered && !rep.stopping {
                return Err(EntryCodecError(
                    "tracked replica has `terminate_delivered` without `stopping`".to_owned(),
                ));
            }
            out.extend_from_slice(&rep.job_id.shard.to_le_bytes());
            out.extend_from_slice(&rep.job_id.sequence.to_le_bytes());
            let mut flags = 0u8;
            if rep.stopping {
                flags |= REPLICA_FLAG_STOPPING;
            }
            if rep.terminate_delivered {
                flags |= REPLICA_FLAG_TERMINATE_DELIVERED;
            }
            out.push(flags);
        }
        out.extend_from_slice(&(rev.pending_slots.len() as u32).to_le_bytes());
        let mut prev_slot: Option<u64> = None;
        for &slot in &rev.pending_slots {
            if slot >= rev.next_replica_slot {
                return Err(EntryCodecError(format!(
                    "revision {} pending slot {slot} >= next_replica_slot {}",
                    rev.meta.revision, rev.next_replica_slot
                )));
            }
            if let Some(prev) = prev_slot
                && slot <= prev
            {
                return Err(EntryCodecError(format!(
                    "revision {} pending slots must be strictly ascending: {slot} after {prev}",
                    rev.meta.revision
                )));
            }
            prev_slot = Some(slot);
            out.extend_from_slice(&slot.to_le_bytes());
        }
    }

    if out.len() > MAX_ENCODED_ENTRY_BYTES {
        return Err(EntryCodecError(format!(
            "encoded function entry size {} exceeds max {MAX_ENCODED_ENTRY_BYTES}",
            out.len()
        )));
    }
    Ok(out)
}

struct Reader<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    fn new(buf: &'a [u8]) -> Self {
        Self { buf, pos: 0 }
    }

    fn remaining(&self) -> usize {
        self.buf.len().saturating_sub(self.pos)
    }

    fn take(&mut self, n: usize) -> Result<&'a [u8], EntryCodecError> {
        let end = self
            .pos
            .checked_add(n)
            .ok_or_else(|| EntryCodecError("cursor overflow".to_owned()))?;
        if end > self.buf.len() {
            return Err(EntryCodecError(format!(
                "truncated function entry at byte {}: need {n}, have {}",
                self.pos,
                self.remaining()
            )));
        }
        let slice = &self.buf[self.pos..end];
        self.pos = end;
        Ok(slice)
    }

    fn read_u8(&mut self) -> Result<u8, EntryCodecError> {
        Ok(self.take(1)?[0])
    }

    fn read_u16(&mut self) -> Result<u16, EntryCodecError> {
        let b = self.take(2)?;
        Ok(u16::from_le_bytes([b[0], b[1]]))
    }

    fn read_u32(&mut self) -> Result<u32, EntryCodecError> {
        let b = self.take(4)?;
        Ok(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    }

    fn read_u64(&mut self) -> Result<u64, EntryCodecError> {
        let b = self.take(8)?;
        Ok(u64::from_le_bytes([
            b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7],
        ]))
    }

    fn read_opt_str(&mut self, field: &str) -> Result<Option<String>, EntryCodecError> {
        match self.read_u8()? {
            0 => Ok(None),
            1 => {
                let len = self.read_u32()? as usize;
                if len > MAX_ENCODED_STRING_LEN {
                    return Err(EntryCodecError(format!(
                        "`{field}` length {len} exceeds max {MAX_ENCODED_STRING_LEN}"
                    )));
                }
                let raw = self.take(len)?;
                let s = std::str::from_utf8(raw)
                    .map_err(|_| EntryCodecError(format!("`{field}` is not valid UTF-8")))?;
                Ok(Some(s.to_owned()))
            }
            other => Err(EntryCodecError(format!(
                "invalid Option tag {other} for `{field}`"
            ))),
        }
    }
}

/// Strictly decode one version-2 binary [`FunctionPoolEntry`], rejecting unknown versions,
/// truncation, out-of-bounds counts, invalid invariants, and trailing bytes.
pub(crate) fn decode_entry(bytes: &[u8]) -> Result<FunctionPoolEntry, EntryCodecError> {
    if bytes.len() > MAX_ENCODED_ENTRY_BYTES {
        return Err(EntryCodecError(format!(
            "encoded function entry size {} exceeds max {MAX_ENCODED_ENTRY_BYTES}",
            bytes.len()
        )));
    }
    let mut r = Reader::new(bytes);

    let magic = r.take(4)?;
    if magic != FUNCTION_ENTRY_MAGIC {
        return Err(EntryCodecError("invalid function entry magic".to_owned()));
    }
    let version = r.read_u16()?;
    if version != FUNCTION_ENTRY_VERSION {
        return Err(EntryCodecError(format!(
            "unsupported function entry version {version} (expected {FUNCTION_ENTRY_VERSION})"
        )));
    }
    let generation = r.read_u64()?;
    if generation == 0 {
        return Err(EntryCodecError("`generation` must be >= 1".to_owned()));
    }
    let mut slot_seed = [0u8; 16];
    slot_seed.copy_from_slice(r.take(16)?);
    let highest_revision = r.read_u64()?;
    if highest_revision == 0 {
        return Err(EntryCodecError(
            "`highest_revision` must be >= 1".to_owned(),
        ));
    }

    let tenant_id = r.read_u64()?;
    let name_len = r.read_u16()? as usize;
    if name_len == 0 || name_len > MAX_FUNCTION_NAME_LEN {
        return Err(EntryCodecError(format!(
            "`name` length {name_len} out of bounds (1..={MAX_FUNCTION_NAME_LEN})"
        )));
    }
    let name = std::str::from_utf8(r.take(name_len)?)
        .map_err(|_| EntryCodecError("`name` is not valid UTF-8".to_owned()))?
        .to_owned();
    let revision = r.read_u64()?;
    let image = r.read_opt_str("current.image")?;
    let spec_digest = r.read_opt_str("current.spec_digest")?;
    let queue_object_id = r.read_u64()?;
    let shape_class = r.read_u32()?;
    let cpu_millis = r.read_u32()?;
    let memory_mib = r.read_u32()?;
    let tier = tier_from_byte(r.read_u8()?)?;
    let runtime = runtime_from_byte(r.read_u8()?)?;
    let target_concurrency = r.read_u32()?;
    let max_concurrency = r.read_u32()?;
    let min_replicas = r.read_u32()?;
    let max_replicas = r.read_u32()?;
    let buffer_replicas = r.read_u32()?;
    let scaleup_window_ms = r.read_u64()?;
    let scaledown_window_ms = r.read_u64()?;
    let stale_after_ms = r.read_u64()?;
    let queue_age_target_ms = match r.read_u8()? {
        0 => None,
        1 => Some(r.read_u64()?),
        other => {
            return Err(EntryCodecError(format!(
                "invalid Option tag {other} for `queue_age_target_ms`"
            )));
        }
    };
    let max_queued = match r.read_u8()? {
        0 => None,
        1 => Some(r.read_u64()?),
        other => {
            return Err(EntryCodecError(format!(
                "invalid Option tag {other} for `max_queued`"
            )));
        }
    };
    let created_at_unix_ms = r.read_u64()?;
    let updated_at_unix_ms = r.read_u64()?;

    let current = FunctionPoolRecord {
        name,
        tenant_id,
        revision,
        image,
        spec_digest,
        queue_object_id,
        shape_class,
        cpu_millis,
        memory_mib,
        tier,
        runtime,
        target_concurrency,
        max_concurrency,
        min_replicas,
        max_replicas,
        buffer_replicas,
        scaleup_window_ms,
        scaledown_window_ms,
        stale_after_ms,
        queue_age_target_ms,
        max_queued,
        created_at_unix_ms,
        updated_at_unix_ms,
    };
    current
        .validate()
        .map_err(|err| EntryCodecError(format!("invalid current record: {err}")))?;
    if current.revision > highest_revision {
        return Err(EntryCodecError(format!(
            "`current.revision` {} exceeds `highest_revision` {highest_revision}",
            current.revision
        )));
    }

    let rev_count = r.read_u16()? as usize;
    if rev_count == 0 || rev_count > MAX_FUNCTION_REVISIONS {
        return Err(EntryCodecError(format!(
            "revision count {rev_count} out of bounds (1..={MAX_FUNCTION_REVISIONS})"
        )));
    }
    let mut revisions = BTreeMap::new();
    let mut prev_rev: Option<u64> = None;
    for _ in 0..rev_count {
        let rev_num = r.read_u64()?;
        if rev_num == 0 || rev_num > highest_revision {
            return Err(EntryCodecError(format!(
                "revision {rev_num} out of bounds (1..={highest_revision})"
            )));
        }
        if let Some(prev) = prev_rev
            && rev_num <= prev
        {
            return Err(EntryCodecError(format!(
                "revisions must be strictly ascending: {rev_num} after {prev}"
            )));
        }
        prev_rev = Some(rev_num);

        let rev_image = r.read_opt_str("revision.image")?;
        let rev_spec_digest = r.read_opt_str("revision.spec_digest")?;
        if rev_image.is_none() && rev_spec_digest.is_none() {
            return Err(EntryCodecError(format!(
                "revision {rev_num} has neither `image` nor `spec_digest`"
            )));
        }
        let rev_queue_id = r.read_u64()?;
        if rev_queue_id == 0 {
            return Err(EntryCodecError(format!(
                "revision {rev_num} has `queue_object_id` == 0"
            )));
        }
        let rev_created_at = r.read_u64()?;
        let desired_replicas = r.read_u32()?;
        let next_replica_slot = r.read_u64()?;
        let admission_hold_until_unix_ms = r.read_u64()?;
        let replica_count = r.read_u32()? as usize;
        if replica_count > MAX_ENCODED_REPLICAS_PER_REVISION {
            return Err(EntryCodecError(format!(
                "revision {rev_num} replica count {replica_count} exceeds max {MAX_ENCODED_REPLICAS_PER_REVISION}"
            )));
        }
        let needed_bytes = replica_count
            .checked_mul(ENCODED_REPLICA_BYTES)
            .ok_or_else(|| EntryCodecError("replica byte count overflow".to_owned()))?;
        if needed_bytes > r.remaining() {
            return Err(EntryCodecError(format!(
                "truncated replica list for revision {rev_num}: need {needed_bytes} bytes, have {}",
                r.remaining()
            )));
        }
        let mut replicas = Vec::with_capacity(replica_count);
        for _ in 0..replica_count {
            let shard = r.read_u16()?;
            let sequence = r.read_u64()?;
            let flags = r.read_u8()?;
            if flags & !REPLICA_FLAGS_KNOWN != 0 {
                return Err(EntryCodecError(format!(
                    "unknown tracked replica flag bits 0x{flags:02x}"
                )));
            }
            let stopping = (flags & REPLICA_FLAG_STOPPING) != 0;
            let terminate_delivered = (flags & REPLICA_FLAG_TERMINATE_DELIVERED) != 0;
            if terminate_delivered && !stopping {
                return Err(EntryCodecError(
                    "tracked replica has `terminate_delivered` flag without `stopping`".to_owned(),
                ));
            }
            replicas.push(TrackedReplica {
                job_id: JobId { shard, sequence },
                stopping,
                terminate_delivered,
            });
        }
        let pending_count = r.read_u32()? as usize;
        if pending_count > MAX_ENCODED_REPLICAS_PER_REVISION {
            return Err(EntryCodecError(format!(
                "revision {rev_num} pending slot count {pending_count} exceeds max {MAX_ENCODED_REPLICAS_PER_REVISION}"
            )));
        }
        let needed_pending_bytes = pending_count
            .checked_mul(ENCODED_PENDING_SLOT_BYTES)
            .ok_or_else(|| EntryCodecError("pending slot byte count overflow".to_owned()))?;
        if needed_pending_bytes > r.remaining() {
            return Err(EntryCodecError(format!(
                "truncated pending slot list for revision {rev_num}: need {needed_pending_bytes} bytes, have {}",
                r.remaining()
            )));
        }
        let mut pending_slots = Vec::with_capacity(pending_count);
        let mut prev_slot: Option<u64> = None;
        for _ in 0..pending_count {
            let slot = r.read_u64()?;
            if slot >= next_replica_slot {
                return Err(EntryCodecError(format!(
                    "revision {rev_num} pending slot {slot} >= next_replica_slot {next_replica_slot}"
                )));
            }
            if let Some(prev) = prev_slot
                && slot <= prev
            {
                return Err(EntryCodecError(format!(
                    "revision {rev_num} pending slots must be strictly ascending: {slot} after {prev}"
                )));
            }
            prev_slot = Some(slot);
            pending_slots.push(slot);
        }
        revisions.insert(
            rev_num,
            StoredRevision {
                meta: FunctionRevision {
                    revision: rev_num,
                    image: rev_image,
                    spec_digest: rev_spec_digest,
                    queue_object_id: rev_queue_id,
                    created_at_unix_ms: rev_created_at,
                },
                replicas,
                pending_slots,
                desired_replicas,
                next_replica_slot,
                admission_hold_until_unix_ms,
            },
        );
    }

    if r.remaining() != 0 {
        return Err(EntryCodecError(format!(
            "unexpected {} trailing bytes in function entry",
            r.remaining()
        )));
    }

    let Some(cur_rev) = revisions.get(&current.revision) else {
        return Err(EntryCodecError(format!(
            "`current.revision` {} missing from retained revisions",
            current.revision
        )));
    };
    if cur_rev.meta.image != current.image
        || cur_rev.meta.spec_digest != current.spec_digest
        || cur_rev.meta.queue_object_id != current.queue_object_id
    {
        return Err(EntryCodecError(format!(
            "`current` metadata disagrees with retained revision {}",
            current.revision
        )));
    }

    Ok(FunctionPoolEntry {
        generation,
        slot_seed,
        current,
        highest_revision,
        revisions,
    })
}

/// Error returned by a [`FunctionStoreBacking`] operation.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum FunctionBackingError {
    /// The backing store could not be reached or failed a transport/quorum operation.
    Unavailable(String),
    /// Compare-and-set did not match the stored bytes; carries the latest bytes observed.
    CasMismatch { current: Option<Vec<u8>> },
}

impl fmt::Display for FunctionBackingError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unavailable(msg) => write!(f, "function store unavailable: {msg}"),
            Self::CasMismatch { .. } => f.write_str("function store compare-and-set mismatch"),
        }
    }
}

impl std::error::Error for FunctionBackingError {}

/// Backing store seam for [`crate::FunctionPoolStore`].
pub(crate) trait FunctionStoreBacking: Send + Sync {
    /// Load every stored function pool entry as `(key, encoded_bytes)`.
    fn load_all(&self) -> Result<Vec<(String, Vec<u8>)>, FunctionBackingError>;

    /// Read one encoded function pool entry by `<tenant_id>/<name>` key.
    fn get(&self, key: &str) -> Result<Option<Vec<u8>>, FunctionBackingError>;

    /// Atomically replace `key` when the stored bytes equal `expected` (`None` = absent).
    /// Passing `new_value = None` deletes the key.
    fn cas(
        &self,
        key: &str,
        expected: Option<&[u8]>,
        new_value: Option<&[u8]>,
    ) -> Result<(), FunctionBackingError>;
}

/// Default in-process memory backing for [`crate::FunctionPoolStore`].
#[derive(Default)]
pub(crate) struct MemoryFunctionBacking {
    entries: RwLock<BTreeMap<String, Vec<u8>>>,
}

impl MemoryFunctionBacking {
    pub(crate) fn new() -> Self {
        Self::default()
    }
}

impl FunctionStoreBacking for MemoryFunctionBacking {
    fn load_all(&self) -> Result<Vec<(String, Vec<u8>)>, FunctionBackingError> {
        let guard = self.entries.read().unwrap_or_else(|e| e.into_inner());
        Ok(guard.iter().map(|(k, v)| (k.clone(), v.clone())).collect())
    }

    fn get(&self, key: &str) -> Result<Option<Vec<u8>>, FunctionBackingError> {
        let guard = self.entries.read().unwrap_or_else(|e| e.into_inner());
        Ok(guard.get(key).cloned())
    }

    fn cas(
        &self,
        key: &str,
        expected: Option<&[u8]>,
        new_value: Option<&[u8]>,
    ) -> Result<(), FunctionBackingError> {
        let mut guard = self.entries.write().unwrap_or_else(|e| e.into_inner());
        let current = guard.get(key).map(Vec::as_slice);
        if current != expected {
            return Err(FunctionBackingError::CasMismatch {
                current: current.map(ToOwned::to_owned),
            });
        }
        match new_value {
            Some(bytes) => {
                guard.insert(key.to_owned(), bytes.to_vec());
            }
            None => {
                guard.remove(key);
            }
        }
        Ok(())
    }
}

struct PooledDataClient {
    addr: String,
    client: DataClient,
}

struct DataPoolState {
    preferred_leader: Option<String>,
    object_id: Option<u64>,
    idle: Vec<PooledDataClient>,
    next_seed_idx: usize,
}

/// Durable `rvisor-infra-data` backing storing encoded function pool entries in namespace
/// `rvisor.control`, dict `functions`, keyed by `<tenant_id>/<name>`, with `durable = true`
/// on every write.
pub(crate) struct DataFunctionBacking {
    addrs: Vec<String>,
    pool: Mutex<DataPoolState>,
}

impl DataFunctionBacking {
    pub(crate) fn new(addrs: Vec<String>) -> Self {
        Self {
            addrs,
            pool: Mutex::new(DataPoolState {
                preferred_leader: None,
                object_id: None,
                idle: Vec::new(),
                next_seed_idx: 0,
            }),
        }
    }

    fn checkout_or_connect(&self) -> Result<PooledDataClient, String> {
        let candidates = {
            let mut guard = self.pool.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(ref preferred) = guard.preferred_leader {
                if let Some(pos) = guard.idle.iter().position(|c| &c.addr == preferred) {
                    return Ok(guard.idle.swap_remove(pos));
                }
            } else if let Some(pooled) = guard.idle.pop() {
                return Ok(pooled);
            }

            let mut list = Vec::with_capacity(self.addrs.len() + 1);
            if let Some(ref preferred) = guard.preferred_leader {
                list.push(preferred.clone());
            }
            if !self.addrs.is_empty() {
                let start = guard.next_seed_idx % self.addrs.len();
                guard.next_seed_idx = guard.next_seed_idx.wrapping_add(1);
                for offset in 0..self.addrs.len() {
                    let addr = &self.addrs[(start + offset) % self.addrs.len()];
                    if !list.iter().any(|existing| existing == addr) {
                        list.push(addr.clone());
                    }
                }
            }
            list
        };

        if candidates.is_empty() {
            return Err("no data service addresses configured".to_owned());
        }

        let mut last_err = String::new();
        for addr in candidates {
            match DataClient::connect_str(&addr) {
                Ok(client) => {
                    if let Err(err) =
                        client.set_timeouts(Some(DATA_RPC_TIMEOUT), Some(DATA_RPC_TIMEOUT))
                    {
                        last_err = format!("{addr}: {err}");
                        continue;
                    }
                    return Ok(PooledDataClient { addr, client });
                }
                Err(err) => {
                    last_err = format!("{addr}: {err}");
                }
            }
        }
        Err(last_err)
    }

    fn return_client(&self, pooled: PooledDataClient) {
        let mut guard = self.pool.lock().unwrap_or_else(|e| e.into_inner());
        guard.preferred_leader = Some(pooled.addr.clone());
        if guard.idle.len() < MAX_IDLE_DATA_CLIENTS {
            guard.idle.push(pooled);
        }
    }

    fn note_not_leader(&self, failed_addr: &str, leader_addr: &str) {
        let mut guard = self.pool.lock().unwrap_or_else(|e| e.into_inner());
        guard.idle.clear();
        let trimmed = leader_addr.trim();
        if !trimmed.is_empty() {
            guard.preferred_leader = Some(trimmed.to_owned());
        } else if guard.preferred_leader.as_deref() == Some(failed_addr) {
            guard.preferred_leader = None;
        }
    }

    fn note_transport_failure(&self, failed_addr: &str) {
        let mut guard = self.pool.lock().unwrap_or_else(|e| e.into_inner());
        guard.idle.clear();
        if guard.preferred_leader.as_deref() == Some(failed_addr) {
            guard.preferred_leader = None;
        }
    }

    fn clear_object_id(&self) {
        let mut guard = self.pool.lock().unwrap_or_else(|e| e.into_inner());
        guard.object_id = None;
    }

    fn ensure_object_id(&self, pooled: &mut PooledDataClient) -> Result<u64, DataError> {
        if let Some(id) = self
            .pool
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .object_id
        {
            return Ok(id);
        }
        let req = CreateOrOpenReq::named(
            ObjectKind::Dict,
            FUNCTION_STORE_NAMESPACE,
            FUNCTION_STORE_DICT,
        );
        let resp = pooled.client.create_or_open(&req)?;
        let mut guard = self.pool.lock().unwrap_or_else(|e| e.into_inner());
        guard.object_id = Some(resp.object_id);
        guard.preferred_leader = Some(pooled.addr.clone());
        Ok(resp.object_id)
    }

    /// Execute one operation against the `rvisor-infra-data` dict with connection pooling,
    /// leader redirect following, and bounded backoff across transport failures.
    ///
    /// When `retry_unknown` is `false`, an outcome-unknown error returned by `op` is surfaced
    /// immediately as [`FailoverOutcome::OutcomeUnknown`] without re-running `op` (used by
    /// `cas` so a potentially committed write is never re-executed).
    fn run_with_failover<T, F>(
        &self,
        budget: Duration,
        retry_unknown: bool,
        mut op: F,
    ) -> Result<T, FailoverOutcome>
    where
        F: FnMut(&mut PooledDataClient, u64) -> Result<T, FailoverStepError>,
    {
        let deadline = Instant::now() + budget;
        let mut backoff = DATA_INITIAL_BACKOFF;
        let mut connect_fail_rounds = 0usize;

        loop {
            let mut pooled = match self.checkout_or_connect() {
                Ok(c) => {
                    connect_fail_rounds = 0;
                    c
                }
                Err(err) => {
                    connect_fail_rounds += 1;
                    if connect_fail_rounds >= MAX_ALL_CONNECT_FAIL_ROUNDS
                        || Instant::now() >= deadline
                    {
                        return Err(FailoverOutcome::Backing(FunctionBackingError::Unavailable(
                            err,
                        )));
                    }
                    thread::sleep(backoff);
                    backoff = (backoff * 2).min(DATA_MAX_BACKOFF);
                    continue;
                }
            };

            let (step_res, allow_unknown_retry) = match self.ensure_object_id(&mut pooled) {
                Ok(object_id) => (op(&mut pooled, object_id), retry_unknown),
                Err(err) => (Err(FailoverStepError::Data(err)), true),
            };

            match step_res {
                Ok(val) => {
                    self.return_client(pooled);
                    return Ok(val);
                }
                Err(FailoverStepError::Terminal(err)) => {
                    self.return_client(pooled);
                    return Err(FailoverOutcome::Backing(err));
                }
                Err(FailoverStepError::Data(DataError::NotFound(_))) => {
                    self.clear_object_id();
                    self.return_client(pooled);
                    if Instant::now() >= deadline {
                        return Err(FailoverOutcome::Backing(FunctionBackingError::Unavailable(
                            "functions dict disappeared".to_owned(),
                        )));
                    }
                }
                Err(FailoverStepError::Data(DataError::NotLeader { leader_addr, .. })) => {
                    let has_hint = !leader_addr.trim().is_empty() && leader_addr != pooled.addr;
                    self.note_not_leader(&pooled.addr, &leader_addr);
                    if Instant::now() >= deadline {
                        return Err(FailoverOutcome::Backing(FunctionBackingError::Unavailable(
                            "data service has no reachable leader".to_owned(),
                        )));
                    }
                    if !has_hint {
                        thread::sleep(backoff);
                        backoff = (backoff * 2).min(DATA_MAX_BACKOFF);
                    }
                }
                Err(FailoverStepError::Data(DataError::Draining(msg))) => {
                    self.note_transport_failure(&pooled.addr);
                    if Instant::now() >= deadline {
                        return Err(FailoverOutcome::Backing(FunctionBackingError::Unavailable(
                            msg,
                        )));
                    }
                    thread::sleep(backoff);
                    backoff = (backoff * 2).min(DATA_MAX_BACKOFF);
                }
                Err(FailoverStepError::Data(err)) if err.outcome_unknown() => {
                    self.note_transport_failure(&pooled.addr);
                    if !allow_unknown_retry {
                        return Err(FailoverOutcome::OutcomeUnknown(err));
                    }
                    if Instant::now() >= deadline {
                        return Err(FailoverOutcome::Backing(FunctionBackingError::Unavailable(
                            err.to_string(),
                        )));
                    }
                    thread::sleep(backoff);
                    backoff = (backoff * 2).min(DATA_MAX_BACKOFF);
                }
                Err(FailoverStepError::Data(err)) => {
                    self.return_client(pooled);
                    return Err(FailoverOutcome::Backing(FunctionBackingError::Unavailable(
                        err.to_string(),
                    )));
                }
            }
        }
    }

    fn get_with_budget(
        &self,
        key: &str,
        budget: Duration,
    ) -> Result<Option<Vec<u8>>, FunctionBackingError> {
        self.run_with_failover(budget, true, |pooled, object_id| {
            let mut items = pooled
                .client
                .dict_get(object_id, &[key.as_bytes()], false)
                .map_err(FailoverStepError::Data)?;
            Ok(items.pop().flatten().map(|item| item.value))
        })
        .map_err(FailoverOutcome::into_backing)
    }
}

enum FailoverStepError {
    Data(DataError),
    Terminal(FunctionBackingError),
}

enum FailoverOutcome {
    Backing(FunctionBackingError),
    OutcomeUnknown(DataError),
}

impl FailoverOutcome {
    fn into_backing(self) -> FunctionBackingError {
        match self {
            Self::Backing(err) => err,
            Self::OutcomeUnknown(err) => FunctionBackingError::Unavailable(err.to_string()),
        }
    }
}

impl FunctionStoreBacking for DataFunctionBacking {
    fn load_all(&self) -> Result<Vec<(String, Vec<u8>)>, FunctionBackingError> {
        self.run_with_failover(DATA_FAILOVER_BUDGET, true, |pooled, object_id| {
            let mut all_keys: Vec<Vec<u8>> = Vec::new();
            let mut cursor = 0u64;
            loop {
                let page = pooled
                    .client
                    .dict_keys(object_id, b"", cursor, DICT_KEYS_PAGE_LIMIT, false)
                    .map_err(FailoverStepError::Data)?;
                all_keys.extend(page.keys);
                if page.done {
                    break;
                }
                cursor = page.next_cursor;
            }

            let mut out = Vec::with_capacity(all_keys.len());
            for chunk in all_keys.chunks(DICT_GET_BATCH_SIZE) {
                let values = pooled
                    .client
                    .dict_get(object_id, chunk, false)
                    .map_err(FailoverStepError::Data)?;
                for (raw_key, val_opt) in chunk.iter().zip(values) {
                    if let Some(item) = val_opt
                        && let Ok(key_str) = String::from_utf8(raw_key.clone())
                    {
                        out.push((key_str, item.value));
                    }
                }
            }
            Ok(out)
        })
        .map_err(FailoverOutcome::into_backing)
    }

    fn get(&self, key: &str) -> Result<Option<Vec<u8>>, FunctionBackingError> {
        self.get_with_budget(key, DATA_FAILOVER_BUDGET)
    }

    /// Execute a durable compare-and-set on `key`.
    ///
    /// If the transport returns an outcome-unknown error after sending `DictCas`, the operation
    /// is never re-run; instead, `key` is read back once from a surviving leader. Only when the
    /// read-back value equals `new_value` is `Ok(())` returned. In every other case (including
    /// when another writer concurrently overwrote the key), this returns
    /// [`FunctionBackingError::Unavailable`] and never [`FunctionBackingError::CasMismatch`],
    /// because whether our CAS committed cannot be distinguished from a lost CAS.
    fn cas(
        &self,
        key: &str,
        expected: Option<&[u8]>,
        new_value: Option<&[u8]>,
    ) -> Result<(), FunctionBackingError> {
        match self.run_with_failover(DATA_FAILOVER_BUDGET, false, |pooled, object_id| {
            let resp = pooled
                .client
                .dict_cas(object_id, key.as_bytes(), expected, new_value, true)
                .map_err(FailoverStepError::Data)?;
            if resp.swapped {
                Ok(())
            } else {
                Err(FailoverStepError::Terminal(
                    FunctionBackingError::CasMismatch {
                        current: resp.current,
                    },
                ))
            }
        }) {
            Ok(()) => Ok(()),
            Err(FailoverOutcome::Backing(err)) => Err(err),
            Err(FailoverOutcome::OutcomeUnknown(err)) => {
                let actual = self.get_with_budget(key, DATA_FAILOVER_BUDGET)?;
                if actual.as_deref() == new_value {
                    Ok(())
                } else {
                    Err(FunctionBackingError::Unavailable(format!(
                        "data service compare-and-set outcome unknown: {err}"
                    )))
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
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
        current.runtime = JobRuntime::Bare;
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
        current.created_at_unix_ms = 1_700_000_000_000;
        current.updated_at_unix_ms = 1_700_000_010_000;

        let rev1 = StoredRevision {
            meta: FunctionRevision {
                revision: 1,
                image: Some("registry.local/infer:v1".to_owned()),
                spec_digest: None,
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

        // Unsupported versions (0, 1, and 3).
        for bad_ver in [0u16, 1u16, 3u16, u16::MAX] {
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
        raw_too_many_revs[rev_count_offset..rev_count_offset + 2]
            .copy_from_slice(&over.to_le_bytes());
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

    struct TempDirGuard(std::path::PathBuf);

    impl TempDirGuard {
        fn new(label: &str) -> Self {
            static SEQ: AtomicUsize = AtomicUsize::new(0);
            let n = SEQ.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!(
                "rvisor-fn-store-test-{label}-{}-{n}",
                std::process::id()
            ));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
    }

    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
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
        let dir = TempDirGuard::new("data-share");
        let (handle, addr) = start_test_data_server(
            &dir.0,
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
        store_a.create(rec).unwrap();

        assert!(store_b.poll_now());
        assert_eq!(store_b.get(9, "embed").unwrap().queue_object_id, 77);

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
        let dir = TempDirGuard::new("data-down");
        let sock_path = dir.0.join("data.sock");
        let addr_spec = format!("unix://{}", sock_path.display());

        // Start store before the data service exists.
        let store = FunctionPoolStore::with_backing(
            Arc::new(DataFunctionBacking::new(vec![addr_spec])),
            None,
        );
        assert!(store.stale_cache_age_ms().is_some());
        let mut rec = FunctionPoolRecord::new(5, "cold", 88);
        rec.image = Some("img:v1".to_owned());
        assert!(matches!(
            store.create(rec.clone()),
            Err(FunctionPoolError::Unavailable(_))
        ));

        // Bring data service up on the socket; poll recovers and mutations succeed.
        let (handle, _) =
            start_test_data_server(&dir.0, rvisor_infra_data::ListenEndpoint::Unix(sock_path));
        assert!(store.poll_now());
        assert!(store.stale_cache_age_ms().is_none());
        let created = store.create(rec).unwrap();
        assert_eq!(created.name, "cold");

        handle.shutdown();
    }

    #[test]
    fn load_all_handles_over_twenty_max_size_entries_through_real_data_server() {
        let dir = TempDirGuard::new("max-batch");
        let (handle, addr) = start_test_data_server(
            &dir.0,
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
        let dir = TempDirGuard::new("start-v1");
        let (handle, addr) = start_test_data_server(
            &dir.0,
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
}
