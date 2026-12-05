//! Pluggable backing seam and strict binary encoding for [`crate::FunctionPoolStore`].
//!
//! Isolates function pool persistence behind [`FunctionStoreBacking`] (load all, read one,
//! compare-and-set one over raw bytes) with an in-memory default ([`MemoryFunctionBacking`])
//! and typed errors for store unavailability and lost compare-and-set races.
//!
//! ## Binary Entry Layout (version 4)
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
//! version                         u16 LE  = 4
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
//! init_snapshot                   u8      (0=false, 1=true)
//! init_snapshot_id                opt_str (opaque `snap-*` ID)
//! base_snapshot_id                opt_str (opaque `snap-*` ID)
//! service_id                      opt_str (<= MAX_VARIANT_SERVICE_ID_LEN)
//! default_variant                 opt_str (<= MAX_VARIANT_NAME_LEN)
//! variant_rule_count              u16 LE  (<= MAX_VARIANT_RULES_PER_TEMPLATE)
//! for each variant rule:
//!   kind                          u8      (0=HeaderExact, 1=HeaderDispatch, 2=PathPrefix)
//!   ...                           fields per kind
//! variant_count                   u16 LE  (<= MAX_VARIANT_POOLS_PER_TEMPLATE, strictly ascending by variant)
//! for each variant pool:
//!   variant                       u16 LE len + UTF-8
//!   service_id                    u16 LE len + UTF-8
//!   init_snapshot                 u8      (0=false, 1=true)
//!   init_snapshot_id              opt_str (opaque `snap-*` ID)
//!   env_count                     u16 LE  (<= MAX_VARIANT_ENV_ENTRIES, strictly ascending by key)
//!   for each env entry:
//!     key                         u16 LE len + UTF-8
//!     value                       u16 LE len + UTF-8
//!   gpu_kind                      opt_str (<= MAX_VARIANT_GPU_KIND_LEN)
//!   gpu_count                     u16 LE
//!   created_at_unix_ms            u64 LE
//!   updated_at_unix_ms            u64 LE
//! created_at_unix_ms              u64 LE
//! updated_at_unix_ms              u64 LE
//!
//! -- retained revisions (sorted strictly ascending by revision) --
//! revision_count                  u16 LE  (1..=MAX_FUNCTION_REVISIONS)
//! for each revision:
//!   revision                      u64 LE  (1..=highest_revision, strictly increasing)
//!   image                         opt_str
//!   spec_digest                   opt_str
//!   init_snapshot_id              opt_str (opaque `snap-*` ID)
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
use rvisor_protocol::{JobId, JobRuntime, JobTier, ProjectId};

use crate::functions::{
    FunctionPoolEntry, FunctionPoolRecord, FunctionRevision, MAX_FUNCTION_NAME_LEN,
    MAX_FUNCTION_REVISIONS, StoredRevision, TrackedReplica, validate_function_name,
};
use crate::variant_pools::{
    MAX_HEADER_NAME_LEN, MAX_VARIANT_ENV_ENTRIES, MAX_VARIANT_ENV_TOTAL_BYTES,
    MAX_VARIANT_GPU_KIND_LEN, MAX_VARIANT_NAME_LEN, MAX_VARIANT_POOLS_PER_TEMPLATE,
    MAX_VARIANT_RULE_VALUE_LEN, MAX_VARIANT_RULES_PER_TEMPLATE, MAX_VARIANT_SERVICE_ID_LEN,
    VariantPoolSpec, VariantRuleSpec,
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
pub(crate) const FUNCTION_ENTRY_VERSION: u16 = 4;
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
const ENCODED_OPT_SNAP_ID_MAX_BYTES: usize =
    1 + 4 + rvisor_common::id::ID_PREFIX_SNAP.len() + rvisor_common::id::OPAQUE_ID_BODY_LEN;
const ENCODED_VARIANT_RULE_MAX_BYTES: usize =
    1 + (2 + MAX_HEADER_NAME_LEN) + (2 + MAX_VARIANT_RULE_VALUE_LEN) + (2 + MAX_VARIANT_NAME_LEN);
const ENCODED_VARIANT_POOL_MAX_BYTES: usize = (2 + MAX_VARIANT_NAME_LEN)
    + (2 + MAX_VARIANT_SERVICE_ID_LEN)
    + 1
    + ENCODED_OPT_SNAP_ID_MAX_BYTES
    + (2 + MAX_VARIANT_ENV_ENTRIES * 4 + MAX_VARIANT_ENV_TOTAL_BYTES)
    + (1 + 4 + MAX_VARIANT_GPU_KIND_LEN)
    + 2
    + 8 * 2;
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
    + 1
    + ENCODED_OPT_SNAP_ID_MAX_BYTES * 2
    + (1 + 4 + MAX_VARIANT_SERVICE_ID_LEN)
    + (1 + 4 + MAX_VARIANT_NAME_LEN)
    + (2 + MAX_VARIANT_RULES_PER_TEMPLATE * ENCODED_VARIANT_RULE_MAX_BYTES)
    + (2 + MAX_VARIANT_POOLS_PER_TEMPLATE * ENCODED_VARIANT_POOL_MAX_BYTES)
    + 8 * 2;
const ENCODED_REVISION_MAX_BYTES: usize = 8
    + ENCODED_OPT_STR_MAX_BYTES * 2
    + ENCODED_OPT_SNAP_ID_MAX_BYTES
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
pub(crate) fn function_store_key(tenant_id: ProjectId, name: &str) -> String {
    format!("{tenant_id}/{name}")
}

/// Parse a `<tenant_id>/<name>` backing key, rejecting malformed keys.
pub(crate) fn parse_function_store_key(key: &str) -> Option<(ProjectId, String)> {
    let (tid_str, name) = key.split_once('/')?;
    let tenant_id = tid_str.parse::<ProjectId>().ok()?;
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
        JobRuntime::Warden => 0,
        JobRuntime::Bare => 1,
        JobRuntime::Vivid => 2,
    }
}

fn runtime_from_byte(b: u8) -> Result<JobRuntime, EntryCodecError> {
    match b {
        0 => Ok(JobRuntime::Warden),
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

fn write_u16_str(
    out: &mut Vec<u8>,
    s: &str,
    max_len: usize,
    field: &str,
) -> Result<(), EntryCodecError> {
    if s.len() > max_len {
        return Err(EntryCodecError(format!(
            "`{field}` length {} exceeds max {max_len}",
            s.len()
        )));
    }
    let len = u16::try_from(s.len())
        .map_err(|_| EntryCodecError(format!("`{field}` length {} exceeds u16::MAX", s.len())))?;
    out.extend_from_slice(&len.to_le_bytes());
    out.extend_from_slice(s.as_bytes());
    Ok(())
}

/// Encode a [`FunctionPoolEntry`] into its canonical version-4 binary representation.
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
    out.push(u8::from(cur.init_snapshot));
    write_opt_str(&mut out, &cur.init_snapshot_id, "current.init_snapshot_id")?;
    write_opt_str(&mut out, &cur.base_snapshot_id, "current.base_snapshot_id")?;
    write_opt_str(&mut out, &cur.service_id, "current.service_id")?;
    write_opt_str(&mut out, &cur.default_variant, "current.default_variant")?;
    if cur.variant_rules.len() > MAX_VARIANT_RULES_PER_TEMPLATE {
        return Err(EntryCodecError(format!(
            "`variant_rules` count {} exceeds max {MAX_VARIANT_RULES_PER_TEMPLATE}",
            cur.variant_rules.len()
        )));
    }
    out.extend_from_slice(&(cur.variant_rules.len() as u16).to_le_bytes());
    for rule in &cur.variant_rules {
        match rule {
            VariantRuleSpec::HeaderExact {
                header_name,
                value,
                variant,
            } => {
                out.push(0);
                write_u16_str(
                    &mut out,
                    header_name,
                    MAX_HEADER_NAME_LEN,
                    "variant_rule.header_name",
                )?;
                write_u16_str(
                    &mut out,
                    value,
                    MAX_VARIANT_RULE_VALUE_LEN,
                    "variant_rule.value",
                )?;
                write_u16_str(
                    &mut out,
                    variant,
                    MAX_VARIANT_NAME_LEN,
                    "variant_rule.variant",
                )?;
            }
            VariantRuleSpec::HeaderDispatch { header_name } => {
                out.push(1);
                write_u16_str(
                    &mut out,
                    header_name,
                    MAX_HEADER_NAME_LEN,
                    "variant_rule.header_name",
                )?;
            }
            VariantRuleSpec::PathPrefix {
                prefix,
                strip_prefix,
                variant,
            } => {
                out.push(2);
                write_u16_str(
                    &mut out,
                    prefix,
                    MAX_VARIANT_RULE_VALUE_LEN,
                    "variant_rule.prefix",
                )?;
                out.push(u8::from(*strip_prefix));
                write_u16_str(
                    &mut out,
                    variant,
                    MAX_VARIANT_NAME_LEN,
                    "variant_rule.variant",
                )?;
            }
        }
    }
    if cur.variants.len() > MAX_VARIANT_POOLS_PER_TEMPLATE {
        return Err(EntryCodecError(format!(
            "`variants` count {} exceeds max {MAX_VARIANT_POOLS_PER_TEMPLATE}",
            cur.variants.len()
        )));
    }
    out.extend_from_slice(&(cur.variants.len() as u16).to_le_bytes());
    let mut prev_variant: Option<&str> = None;
    for vp in &cur.variants {
        if let Some(prev) = prev_variant
            && vp.variant.as_str() <= prev
        {
            return Err(EntryCodecError(format!(
                "`variants` must be strictly ascending: `{}` after `{prev}`",
                vp.variant
            )));
        }
        prev_variant = Some(vp.variant.as_str());
        write_u16_str(&mut out, &vp.variant, MAX_VARIANT_NAME_LEN, "variant.name")?;
        write_u16_str(
            &mut out,
            &vp.service_id,
            MAX_VARIANT_SERVICE_ID_LEN,
            "variant.service_id",
        )?;
        out.push(u8::from(vp.init_snapshot));
        write_opt_str(&mut out, &vp.init_snapshot_id, "variant.init_snapshot_id")?;
        if vp.env.len() > MAX_VARIANT_ENV_ENTRIES {
            return Err(EntryCodecError(format!(
                "variant `{}` env count {} exceeds max {MAX_VARIANT_ENV_ENTRIES}",
                vp.variant,
                vp.env.len()
            )));
        }
        out.extend_from_slice(&(vp.env.len() as u16).to_le_bytes());
        let mut total_env_bytes: usize = 0;
        for (k, v) in &vp.env {
            total_env_bytes = total_env_bytes
                .saturating_add(k.len())
                .saturating_add(v.len());
            if total_env_bytes > MAX_VARIANT_ENV_TOTAL_BYTES {
                return Err(EntryCodecError(format!(
                    "variant `{}` env total bytes exceed max {MAX_VARIANT_ENV_TOTAL_BYTES}",
                    vp.variant
                )));
            }
            write_u16_str(&mut out, k, MAX_VARIANT_ENV_TOTAL_BYTES, "variant.env.key")?;
            write_u16_str(
                &mut out,
                v,
                MAX_VARIANT_ENV_TOTAL_BYTES,
                "variant.env.value",
            )?;
        }
        write_opt_str(&mut out, &vp.gpu_kind, "variant.gpu_kind")?;
        out.extend_from_slice(&vp.gpu_count.to_le_bytes());
        out.extend_from_slice(&vp.created_at_unix_ms.to_le_bytes());
        out.extend_from_slice(&vp.updated_at_unix_ms.to_le_bytes());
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
        write_opt_str(
            &mut out,
            &rev.meta.init_snapshot_id,
            "revision.init_snapshot_id",
        )?;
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
    fn read_u16_str(&mut self, max_len: usize, field: &str) -> Result<String, EntryCodecError> {
        let len = self.read_u16()? as usize;
        if len > max_len {
            return Err(EntryCodecError(format!(
                "`{field}` length {len} exceeds max {max_len}"
            )));
        }
        let raw = self.take(len)?;
        let s = std::str::from_utf8(raw)
            .map_err(|_| EntryCodecError(format!("`{field}` is not valid UTF-8")))?;
        Ok(s.to_owned())
    }
}

/// Strictly decode one version-4 binary [`FunctionPoolEntry`], rejecting unknown versions,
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
    let init_snapshot = match r.read_u8()? {
        0 => false,
        1 => true,
        other => {
            return Err(EntryCodecError(format!(
                "invalid bool tag {other} for `init_snapshot`"
            )));
        }
    };
    let init_snapshot_id = r.read_opt_str("current.init_snapshot_id")?;
    let base_snapshot_id = r.read_opt_str("current.base_snapshot_id")?;
    let service_id = r.read_opt_str("current.service_id")?;
    let default_variant = r.read_opt_str("current.default_variant")?;
    let rule_count = r.read_u16()? as usize;
    if rule_count > MAX_VARIANT_RULES_PER_TEMPLATE {
        return Err(EntryCodecError(format!(
            "`variant_rules` count {rule_count} exceeds max {MAX_VARIANT_RULES_PER_TEMPLATE}"
        )));
    }
    let mut variant_rules = Vec::with_capacity(rule_count);
    for _ in 0..rule_count {
        let kind = r.read_u8()?;
        let rule = match kind {
            0 => VariantRuleSpec::HeaderExact {
                header_name: r.read_u16_str(MAX_HEADER_NAME_LEN, "variant_rule.header_name")?,
                value: r.read_u16_str(MAX_VARIANT_RULE_VALUE_LEN, "variant_rule.value")?,
                variant: r.read_u16_str(MAX_VARIANT_NAME_LEN, "variant_rule.variant")?,
            },
            1 => VariantRuleSpec::HeaderDispatch {
                header_name: r.read_u16_str(MAX_HEADER_NAME_LEN, "variant_rule.header_name")?,
            },
            2 => {
                let prefix = r.read_u16_str(MAX_VARIANT_RULE_VALUE_LEN, "variant_rule.prefix")?;
                let strip_prefix = match r.read_u8()? {
                    0 => false,
                    1 => true,
                    other => {
                        return Err(EntryCodecError(format!(
                            "invalid bool tag {other} for `variant_rule.strip_prefix`"
                        )));
                    }
                };
                let variant = r.read_u16_str(MAX_VARIANT_NAME_LEN, "variant_rule.variant")?;
                VariantRuleSpec::PathPrefix {
                    prefix,
                    strip_prefix,
                    variant,
                }
            }
            other => {
                return Err(EntryCodecError(format!(
                    "unknown variant rule kind byte {other}"
                )));
            }
        };
        variant_rules.push(rule);
    }
    let variant_count = r.read_u16()? as usize;
    if variant_count > MAX_VARIANT_POOLS_PER_TEMPLATE {
        return Err(EntryCodecError(format!(
            "`variants` count {variant_count} exceeds max {MAX_VARIANT_POOLS_PER_TEMPLATE}"
        )));
    }
    let mut variants = Vec::with_capacity(variant_count);
    for _ in 0..variant_count {
        let v_name = r.read_u16_str(MAX_VARIANT_NAME_LEN, "variant.name")?;
        let v_service_id = r.read_u16_str(MAX_VARIANT_SERVICE_ID_LEN, "variant.service_id")?;
        let v_init_snapshot = match r.read_u8()? {
            0 => false,
            1 => true,
            other => {
                return Err(EntryCodecError(format!(
                    "invalid bool tag {other} for `variant.init_snapshot`"
                )));
            }
        };
        let v_init_snapshot_id = r.read_opt_str("variant.init_snapshot_id")?;
        let env_count = r.read_u16()? as usize;
        if env_count > MAX_VARIANT_ENV_ENTRIES {
            return Err(EntryCodecError(format!(
                "variant `{v_name}` env count {env_count} exceeds max {MAX_VARIANT_ENV_ENTRIES}"
            )));
        }
        let mut env = BTreeMap::new();
        let mut prev_env_key: Option<String> = None;
        let mut total_env_bytes: usize = 0;
        for _ in 0..env_count {
            let k = r.read_u16_str(MAX_VARIANT_ENV_TOTAL_BYTES, "variant.env.key")?;
            let v = r.read_u16_str(MAX_VARIANT_ENV_TOTAL_BYTES, "variant.env.value")?;
            if let Some(ref prev) = prev_env_key
                && k.as_str() <= prev.as_str()
            {
                return Err(EntryCodecError(format!(
                    "variant `{v_name}` env keys must be strictly ascending: `{k}` after `{prev}`"
                )));
            }
            total_env_bytes = total_env_bytes
                .saturating_add(k.len())
                .saturating_add(v.len());
            if total_env_bytes > MAX_VARIANT_ENV_TOTAL_BYTES {
                return Err(EntryCodecError(format!(
                    "variant `{v_name}` env total bytes exceed max {MAX_VARIANT_ENV_TOTAL_BYTES}"
                )));
            }
            prev_env_key = Some(k.clone());
            env.insert(k, v);
        }
        let v_gpu_kind = r.read_opt_str("variant.gpu_kind")?;
        let v_gpu_count = r.read_u16()?;
        let v_created_at = r.read_u64()?;
        let v_updated_at = r.read_u64()?;
        variants.push(VariantPoolSpec {
            variant: v_name,
            template_name: name.clone(),
            tenant_id,
            service_id: v_service_id,
            init_snapshot: v_init_snapshot,
            init_snapshot_id: v_init_snapshot_id,
            env,
            gpu_kind: v_gpu_kind,
            gpu_count: v_gpu_count,
            created_at_unix_ms: v_created_at,
            updated_at_unix_ms: v_updated_at,
        });
    }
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
        init_snapshot,
        init_snapshot_id,
        base_snapshot_id,
        service_id,
        default_variant,
        variant_rules,
        variants,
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
        if rev_image.is_none()
            && rev_spec_digest.is_none()
            && current.base_snapshot_id.is_none()
            && !current.is_server_template()
        {
            return Err(EntryCodecError(format!(
                "revision {rev_num} has neither `image` nor `spec_digest`"
            )));
        }
        let rev_init_snapshot_id = r.read_opt_str("revision.init_snapshot_id")?;
        crate::functions::validate_optional_snapshot_id(
            &rev_init_snapshot_id,
            "revision.init_snapshot_id",
        )
        .map_err(|err| EntryCodecError(format!("revision {rev_num}: {err}")))?;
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
                    init_snapshot_id: rev_init_snapshot_id,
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
        || cur_rev.meta.init_snapshot_id != current.init_snapshot_id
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

    /// Provision (create-or-open) the `rvisor-infra-data` queue for `(tenant_id, name, revision)`
    /// in tenant namespace `tenant-<tenant_id>` under name `fn/<name>/rev/<revision>`.
    ///
    /// Returns `Ok(Some(object_id))` when backed by `rvisor-infra-data`, or `Ok(None)` for
    /// in-memory stores (which derive a deterministic non-zero `queue_object_id`).
    fn provision_queue(
        &self,
        _tenant_id: ProjectId,
        _name: &str,
        _revision: u64,
    ) -> Result<Option<u64>, FunctionBackingError> {
        Ok(None)
    }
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

    fn provision_queue(
        &self,
        tenant_id: ProjectId,
        name: &str,
        revision: u64,
    ) -> Result<Option<u64>, FunctionBackingError> {
        let namespace = format!("tenant-{tenant_id}");
        let queue_name = crate::functions::function_queue_name(name, revision);
        self.run_with_failover(DATA_FAILOVER_BUDGET, true, |pooled, _dict_id| {
            let req = CreateOrOpenReq::named(ObjectKind::Queue, &namespace, &queue_name);
            let resp = pooled
                .client
                .create_or_open(&req)
                .map_err(FailoverStepError::Data)?;
            Ok(Some(resp.object_id))
        })
        .map_err(FailoverOutcome::into_backing)
    }
}

#[cfg(test)]
#[path = "function_store_test.rs"]
mod tests;
