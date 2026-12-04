//! Function pool CRUD & admin discovery API (`/v1/functions*`, `/v1/internal/functions`).
//!
//! Roadmap Step 4 (Part of #216 / #210 / #538):
//! - Strictly tenant-scoped [`FunctionPoolStore`] keyed by `(TenantId, name)`.
//! - Scaling parameters mirror `rvisor_infra_autoscaler::PoolScalerConfig` so the autoscaler can
//!   poll `GET /v1/internal/functions` and feed every active function pool directly into its
//!   `PoolScaler`.
//! - Fail-closed authentication matching `service_auth.rs` and `routes.rs`: unauthenticated
//!   callers receive `401`, non-admin callers requesting `runtime: "bare"` receive `403`,
//!   cross-tenant `GET`/`PATCH`/`DELETE` returns `404` (zero existence oracle), and
//!   `GET /v1/internal/functions` is admin-only (`401` unauthenticated, `403` tenant key).
//! - Side-effect rules (every replica decision comes from the stored entry):
//!   1. **Resolving a pending slot never stops anything.** `resolve_intents` takes no target.
//!      For each pending slot it issues the idempotent create: an existing or created job is
//!      attached as a non-stopping tracked replica, `SkipSlot` drops the slot, and an error
//!      leaves that slot and the rest pending. It terminates only replicas the stored entry
//!      already marks `stopping` and not `terminate_delivered`.
//!   2. **Every stop goes through a stored `stopping` mark first.** Scale-down, retire, delete,
//!      and any excess after resolution first compare-and-set the entry with those replicas
//!      marked `stopping` and `desired_replicas` updated, then terminate, then compare-and-set
//!      the result. Rollback writes the target revision's `desired_replicas`
//!      (`max(stored desired, min_replicas)`) in the same compare-and-set that reserves slots.
//!      Retire checks on the freshly loaded entry that the revision is not current and answers
//!      `400` before any effect, then resolves, marks that revision's replicas `stopping` with
//!      desired `0`, terminates, and removes the revision. Delete resolves, sets every
//!      revision's desired to `0` and marks every replica `stopping` in one compare-and-set,
//!      terminates, and deletes an entry with no intents; a delete interrupted after its first
//!      compare-and-set leaves a Function scaled to zero whose stops any process finishes.
//!   3. **Slot releases and orphan cleanup.** A slot leaves `pending_slots` only when its job
//!      is attached, on `SkipSlot`, or by a release after a refusal (`< 500` releases that slot
//!      and the unattempted tail; `5xx` keeps the slot and releases the tail; the skip limit
//!      releases the tail). Any path that creates jobs for pending slots and loses its
//!      compare-and-set (`resolve_intents`, `reserve_and_spawn_slots`) re-reads the entry and
//!      terminates each created job that is neither a tracked replica nor still pending there
//!      (used only to stop orphans, never to attach; slot numbers are never reused). When that
//!      terminate fails while the same Function and revision remain in the store, the job is
//!      recorded on that revision as `stopping` and not `terminate_delivered` by compare-and-set
//!      so `resolve_intents` and the background poll finish the stop.
//! - Bounds:
//!   - Finishing a pending slot recovers the job id through the log's `RequestId` dedup table,
//!     which lasts for `DEFAULT_DEADLINE_OFFSET_MS`. Past that window, if the log has forgotten
//!     a request id the create makes a second job and the first keeps running untracked, and if
//!     the log answers `RequestExpired` the slot is dropped. While any API process runs, the
//!     background poll finishes intents within `FUNCTION_STORE_POLL_INTERVAL`.
//!   - A process that dies between its create and its orphan stop (or before recording a failed
//!     orphan stop), having lost the race to a slot release, leaves a running job nobody tracks.
//!     The same bound applies when an orphan terminate and its retry both fail after the entry
//!     is deleted, deleted and recreated, or its revision retired (or when the revision's
//!     replica list is already at `MAX_ENCODED_REPLICAS_PER_REVISION`), where there is nowhere
//!     to record the stop.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, RwLock, Weak};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use rvisor_infra_log::JobState;
use rvisor_protocol::{
    AffinityHint, BlobClass, BlobTag, CreateFlags, CreateMode, Digest, HashAlgorithm,
    JobCreateRequest, JobId, JobKind, JobRuntime, JobTier, RECORD_VERSION, RequestId, TenantId,
    TerminateStatus,
};

use crate::function_store::{
    EntryCodecError, FUNCTION_CACHE_AGE_HEADER, FunctionBackingError, FunctionStoreBacking,
    MAX_ENCODED_REPLICAS_PER_REVISION, MAX_ENCODED_STRING_LEN, MAX_FUNCTION_CAS_RETRIES,
    MemoryFunctionBacking, decode_entry, encode_entry, function_store_key,
    parse_function_store_key,
};
use crate::http::{HttpRequest, HttpResponse};
use crate::json::{JsonObject, JsonValue};
use crate::routes::{
    ApiState, DEFAULT_CPU_MILLIS, DEFAULT_DEADLINE_OFFSET_MS, DEFAULT_MEMORY_MIB,
    DEFAULT_TERMINATE_GRACE_MS, OPERATOR_TENANT_ID, RoutedCreateError, TerminateOpError,
    backend_unavailable_response, compose_error_response, execute_terminate, generate_request_id,
    get_non_null, now_unix_ms, parse_digest, parse_json_u32, spec_store_unavailable,
    submit_routed_create, terminate_error_response,
};
use crate::routes_m5::{parse_json_body_object, require_authenticated};
use crate::spec::{ComposedSpec, InlineSpec, parse_argv, parse_env};
use crate::tenancy::{AuthIdentity, encode_hex};

/// Maximum length of a function pool name (DNS-label style: `1..=63` ASCII chars).
pub const MAX_FUNCTION_NAME_LEN: usize = 63;
/// Maximum number of retained revisions per function pool (including the current revision).
pub const MAX_FUNCTION_REVISIONS: usize = 16;
/// Maximum allowed `scaleup_window_ms` or `scaledown_window_ms` (1 hour, matching
/// `rvisor_infra_autoscaler::MAX_POOL_WINDOW`).
pub const MAX_SCALE_WINDOW_MS: u64 = 3_600_000;

/// Default scaling parameters mirroring `rvisor_infra_autoscaler::PoolScalerConfig::default()`.
pub const DEFAULT_TARGET_CONCURRENCY: u32 = 1;
pub const DEFAULT_MIN_REPLICAS: u32 = 0;
pub const DEFAULT_MAX_REPLICAS: u32 = 16;
pub const DEFAULT_BUFFER_REPLICAS: u32 = 0;
pub const DEFAULT_SCALEUP_WINDOW_MS: u64 = 0;
pub const DEFAULT_SCALEDOWN_WINDOW_MS: u64 = 60_000;
pub const DEFAULT_STALE_AFTER_MS: u64 = 10_000;

/// Hold duration keeping a revision's desired count at least 1 after an admission so the
/// autoscaler does not scale it back to zero before the caller pushes its input.
///
/// Warm admissions only refresh the stored hold when it would advance by more than a quarter
/// of the configured hold (`hold / 4`), so the hold a scale call sees can be up to a quarter
/// of the hold shorter than `ADMISSION_HOLD` after the last admission (and never longer).
pub const ADMISSION_HOLD: Duration = Duration::from_secs(30);
/// Fraction divisor of the configured admission hold below which a warm admission skips
/// refreshing the stored hold deadline (`hold / 4`).
const ADMISSION_HOLD_REFRESH_DIVISOR: u64 = 4;
/// Warm admission validity window in milliseconds returned when at least one replica is ready.
pub const ADMISSION_VALID: u64 = 2_000;
/// Maximum age of the last autoscaler queue sample used to enforce `max_queued` backpressure.
/// When no sample newer than this bound is present, admissions are not refused on depth because
/// the API has no data client and will not guess.
///
/// The sample and admitted-since-sample counter are kept in memory per API process: with
/// several API processes `max_queued` can be exceeded by what the other processes admitted
/// between samples, and an admission racing a newly posted sample may not be counted against it.
pub const ADMISSION_SAMPLE_STALE: Duration = Duration::from_secs(15);
/// Maximum `count` accepted in a single `POST /v1/functions/<name>/admissions` request.
pub const MAX_ADMISSION_COUNT: u64 = 10_000;
/// Maximum allowed value for the optional per-pool `max_queued` backpressure cap.
pub const MAX_FUNCTION_MAX_QUEUED: u64 = 10_000_000;

/// Last queue sample posted to `POST /v1/internal/functions/scale` for one revision.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct QueueSample {
    pub queued: u64,
    pub in_flight: u64,
    pub oldest_queued_age_ms: u64,
    pub sampled_at_unix_ms: u64,
}

/// Metadata for one retained revision of a function pool.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FunctionRevision {
    pub revision: u64,
    pub image: Option<String>,
    pub spec_digest: Option<String>,
    pub queue_object_id: u64,
    pub created_at_unix_ms: u64,
}

/// Stored definition of one tenant-scoped function pool.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FunctionPoolRecord {
    pub name: String,
    pub tenant_id: TenantId,
    pub revision: u64,
    pub image: Option<String>,
    pub spec_digest: Option<String>,
    pub queue_object_id: u64,
    pub shape_class: u32,
    pub cpu_millis: u32,
    pub memory_mib: u32,
    pub tier: JobTier,
    pub runtime: JobRuntime,
    pub target_concurrency: u32,
    pub max_concurrency: u32,
    pub min_replicas: u32,
    pub max_replicas: u32,
    pub buffer_replicas: u32,
    pub scaleup_window_ms: u64,
    pub scaledown_window_ms: u64,
    pub stale_after_ms: u64,
    pub queue_age_target_ms: Option<u64>,
    pub max_queued: Option<u64>,
    pub created_at_unix_ms: u64,
    pub updated_at_unix_ms: u64,
}

impl FunctionPoolRecord {
    /// Construct a record with default resource, tier (`JobTier::Spot`), runtime
    /// (`JobRuntime::Rvisor`), and `PoolScalerConfig` scaling fields.
    pub fn new(tenant_id: TenantId, name: impl Into<String>, queue_object_id: u64) -> Self {
        Self {
            name: name.into(),
            tenant_id,
            revision: 1,
            image: None,
            spec_digest: None,
            queue_object_id,
            shape_class: 0,
            cpu_millis: DEFAULT_CPU_MILLIS,
            memory_mib: DEFAULT_MEMORY_MIB,
            tier: JobTier::Spot,
            runtime: JobRuntime::Rvisor,
            target_concurrency: DEFAULT_TARGET_CONCURRENCY,
            max_concurrency: DEFAULT_TARGET_CONCURRENCY,
            min_replicas: DEFAULT_MIN_REPLICAS,
            max_replicas: DEFAULT_MAX_REPLICAS,
            buffer_replicas: DEFAULT_BUFFER_REPLICAS,
            scaleup_window_ms: DEFAULT_SCALEUP_WINDOW_MS,
            scaledown_window_ms: DEFAULT_SCALEDOWN_WINDOW_MS,
            stale_after_ms: DEFAULT_STALE_AFTER_MS,
            queue_age_target_ms: None,
            max_queued: None,
            created_at_unix_ms: 0,
            updated_at_unix_ms: 0,
        }
    }

    /// Validate all record invariants.
    pub fn validate(&self) -> Result<(), FunctionPoolError> {
        validate_function_name(&self.name)?;
        if matches!(self.runtime, JobRuntime::Vivid) {
            return Err(FunctionPoolError::InvalidInput(
                crate::routes::VIVID_SANDBOX_ONLY.to_owned(),
            ));
        }
        if self.revision == 0 {
            return Err(FunctionPoolError::InvalidInput(
                "`revision` must be >= 1".to_owned(),
            ));
        }
        validate_optional_non_empty(&self.image, "image")?;
        validate_optional_non_empty(&self.spec_digest, "spec_digest")?;
        if self.image.is_none() && self.spec_digest.is_none() {
            return Err(FunctionPoolError::InvalidInput(
                "at least one of `image` or `spec_digest` is required".to_owned(),
            ));
        }
        if self.queue_object_id == 0 {
            return Err(FunctionPoolError::InvalidInput(
                "`queue_object_id` must be > 0".to_owned(),
            ));
        }
        if self.cpu_millis == 0 {
            return Err(FunctionPoolError::InvalidInput(
                "`cpu_millis` must be > 0".to_owned(),
            ));
        }
        if self.memory_mib == 0 {
            return Err(FunctionPoolError::InvalidInput(
                "`memory_mib` must be > 0".to_owned(),
            ));
        }
        if self.target_concurrency == 0 {
            return Err(FunctionPoolError::InvalidInput(
                "`target_concurrency` must be >= 1".to_owned(),
            ));
        }
        if self.max_concurrency < self.target_concurrency {
            return Err(FunctionPoolError::InvalidInput(
                "`max_concurrency` must be >= `target_concurrency`".to_owned(),
            ));
        }
        if let Some(ref img) = self.image
            && img.len() > MAX_ENCODED_STRING_LEN
        {
            return Err(FunctionPoolError::InvalidInput(format!(
                "`image` must be <= {MAX_ENCODED_STRING_LEN} bytes"
            )));
        }
        if let Some(ref digest) = self.spec_digest
            && digest.len() > MAX_ENCODED_STRING_LEN
        {
            return Err(FunctionPoolError::InvalidInput(format!(
                "`spec_digest` must be <= {MAX_ENCODED_STRING_LEN} bytes"
            )));
        }
        if self.min_replicas > self.max_replicas {
            return Err(FunctionPoolError::InvalidInput(
                "`min_replicas` must be <= `max_replicas`".to_owned(),
            ));
        }
        if self.max_replicas as usize > MAX_ENCODED_REPLICAS_PER_REVISION {
            return Err(FunctionPoolError::InvalidInput(format!(
                "`max_replicas` must be <= {MAX_ENCODED_REPLICAS_PER_REVISION}"
            )));
        }
        if self.scaleup_window_ms > MAX_SCALE_WINDOW_MS {
            return Err(FunctionPoolError::InvalidInput(format!(
                "`scaleup_window_ms` must be <= {MAX_SCALE_WINDOW_MS}"
            )));
        }
        if self.scaledown_window_ms > MAX_SCALE_WINDOW_MS {
            return Err(FunctionPoolError::InvalidInput(format!(
                "`scaledown_window_ms` must be <= {MAX_SCALE_WINDOW_MS}"
            )));
        }
        if self.stale_after_ms == 0 {
            return Err(FunctionPoolError::InvalidInput(
                "`stale_after_ms` must be > 0".to_owned(),
            ));
        }
        if matches!(self.queue_age_target_ms, Some(0)) {
            return Err(FunctionPoolError::InvalidInput(
                "`queue_age_target_ms` must be > 0 when set".to_owned(),
            ));
        }
        if let Some(max_queued) = self.max_queued
            && (max_queued == 0 || max_queued > MAX_FUNCTION_MAX_QUEUED)
        {
            return Err(FunctionPoolError::InvalidInput(format!(
                "`max_queued` must be in 1..={MAX_FUNCTION_MAX_QUEUED} when set"
            )));
        }
        Ok(())
    }
}

/// Partial atomic update applied by `PATCH /v1/functions/<name>`.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct FunctionPoolUpdate {
    pub image: Option<Option<String>>,
    pub spec_digest: Option<Option<String>>,
    pub queue_object_id: Option<u64>,
    pub expected_revision: Option<u64>,
    pub shape_class: Option<u32>,
    pub cpu_millis: Option<u32>,
    pub memory_mib: Option<u32>,
    pub tier: Option<JobTier>,
    pub target_concurrency: Option<u32>,
    pub max_concurrency: Option<u32>,
    pub min_replicas: Option<u32>,
    pub max_replicas: Option<u32>,
    pub buffer_replicas: Option<u32>,
    pub scaleup_window_ms: Option<u64>,
    pub scaledown_window_ms: Option<u64>,
    pub stale_after_ms: Option<u64>,
    pub queue_age_target_ms: Option<Option<u64>>,
    pub max_queued: Option<Option<u64>>,
}

/// Errors returned by [`FunctionPoolStore`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum FunctionPoolError {
    InvalidInput(String),
    AlreadyExists {
        tenant_id: TenantId,
        name: String,
    },
    RevisionConflict {
        expected: u64,
        actual: Option<u64>,
    },
    NotFound,
    /// The backing store could not be reached.
    Unavailable(String),
    /// Compare-and-set retries were exhausted under concurrent writes.
    Conflict(String),
    /// Internal encoding, decoding, or invariant failure (non-retryable `500`).
    Internal(String),
}

impl fmt::Display for FunctionPoolError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidInput(msg) => f.write_str(msg),
            Self::AlreadyExists { tenant_id, name } => {
                write!(
                    f,
                    "function pool `{name}` already exists for tenant {tenant_id}"
                )
            }
            Self::RevisionConflict { expected, actual } => match actual {
                Some(next) => write!(
                    f,
                    "expected new revision {expected}, but next revision is {next}"
                ),
                None => write!(
                    f,
                    "expected new revision {expected}, but patch does not create a new revision"
                ),
            },
            Self::NotFound => f.write_str("function pool not found"),
            Self::Unavailable(msg) => write!(f, "function store unavailable: {msg}"),
            Self::Conflict(msg) => write!(f, "function store write conflict: {msg}"),
            Self::Internal(msg) => write!(f, "function store internal error: {msg}"),
        }
    }
}

impl std::error::Error for FunctionPoolError {}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub(crate) struct TrackedReplica {
    pub(crate) job_id: JobId,
    pub(crate) stopping: bool,
    pub(crate) terminate_delivered: bool,
}

const REPLICA_REQ_ID_DOMAIN: &[u8] = b"rvisor-fn-replica-slot-v1\0";
/// Extra iterations per spawn call for skipping exited-dedup or expired slots.
const MAX_REPLICA_SLOT_SKIPS: u32 = 8;

/// Stored per-revision state persisted in the function store entry.
///
/// `admission_hold_until_unix_ms` is stored as a wall-clock Unix millisecond timestamp inside
/// the entry so multiple API fronts agree when backed by `rvisor-infra-data` (and survive API
/// restarts); under the default in-memory backing it lives for the API process lifetime. Where
/// it is read, the effective hold is bounded to `min(stored, now + ADMISSION_HOLD)` so a clock
/// stepped backwards cannot extend it.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct StoredRevision {
    pub(crate) meta: FunctionRevision,
    pub(crate) replicas: Vec<TrackedReplica>,
    pub(crate) pending_slots: Vec<u64>,
    pub(crate) desired_replicas: u32,
    pub(crate) next_replica_slot: u64,
    pub(crate) admission_hold_until_unix_ms: u64,
}

impl StoredRevision {
    pub(crate) fn new(meta: FunctionRevision) -> Self {
        Self {
            meta,
            replicas: Vec::new(),
            pending_slots: Vec::new(),
            desired_replicas: 0,
            next_replica_slot: 0,
            admission_hold_until_unix_ms: 0,
        }
    }

    pub(crate) fn has_unresolved_intents(&self) -> bool {
        !self.pending_slots.is_empty()
            || self
                .replicas
                .iter()
                .any(|r| r.stopping && !r.terminate_delivered)
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct FunctionPoolEntry {
    pub(crate) generation: u64,
    pub(crate) slot_seed: RequestId,
    pub(crate) current: FunctionPoolRecord,
    pub(crate) highest_revision: u64,
    pub(crate) revisions: BTreeMap<u64, StoredRevision>,
}

impl FunctionPoolEntry {
    pub(crate) fn has_unresolved_intents(&self) -> bool {
        self.revisions
            .values()
            .any(StoredRevision::has_unresolved_intents)
    }
}

type FunctionOpLockMap = BTreeMap<(TenantId, String), Weak<Mutex<()>>>;
type RevisionKey = (TenantId, String, u64);
type RevisionSampleMap = BTreeMap<RevisionKey, RevisionQueueState>;
type RevisionCounterMap = BTreeMap<RevisionKey, RevisionAdmissionCounters>;

struct FunctionCache {
    entries: BTreeMap<(TenantId, String), FunctionPoolEntry>,
    undecodable: BTreeMap<(TenantId, String), String>,
    logged_undecodable: BTreeSet<(TenantId, String)>,
    #[cfg(test)]
    undecodable_log_lines: usize,
    write_epoch: u64,
    key_epochs: BTreeMap<(TenantId, String), u64>,
    last_full_sync_epoch: u64,
    last_sync_ok: Instant,
    degraded: bool,
}

impl FunctionCache {
    fn new() -> Self {
        Self {
            entries: BTreeMap::new(),
            undecodable: BTreeMap::new(),
            logged_undecodable: BTreeSet::new(),
            #[cfg(test)]
            undecodable_log_lines: 0,
            write_epoch: 0,
            key_epochs: BTreeMap::new(),
            last_full_sync_epoch: 0,
            last_sync_ok: Instant::now(),
            degraded: false,
        }
    }

    fn effective_key_epoch(&self, key: &(TenantId, String)) -> u64 {
        self.key_epochs
            .get(key)
            .copied()
            .unwrap_or(self.last_full_sync_epoch)
    }

    fn apply_locked(&mut self, key: (TenantId, String), entry: Option<&FunctionPoolEntry>) {
        self.write_epoch = self.write_epoch.saturating_add(1);
        let epoch = self.write_epoch;
        self.key_epochs.insert(key.clone(), epoch);
        self.undecodable.remove(&key);
        self.logged_undecodable.remove(&key);
        match entry {
            Some(e) => {
                self.entries.insert(key, e.clone());
            }
            None => {
                self.entries.remove(&key);
            }
        }
    }

    fn record_undecodable_locked(&mut self, key: (TenantId, String), raw_key: &str, cause: String) {
        self.entries.remove(&key);
        self.undecodable.insert(key.clone(), cause.clone());
        if self.logged_undecodable.insert(key) {
            eprintln!(
                "rvisor-infra-api: skipping undecodable function store key `{raw_key}`: {cause}"
            );
            #[cfg(test)]
            {
                self.undecodable_log_lines += 1;
            }
        }
    }
}

enum CachedEntryLookup {
    Found(Box<FunctionPoolEntry>),
    Missing,
    Undecodable(String),
}

enum WarmAdmissionOutcome {
    Admitted,
    QueueFull(u64),
    Stale,
}

/// Per-revision in-process queue depth state: the last autoscaler sample, the API's own
/// receipt timestamp (`received_at_unix_ms`) used for staleness checks, and admitted counts
/// accepted by this API process since that sample was stored.
///
/// Both the sample and `admitted_since_sample` are per API process (not shared through the
/// backing store), so with several API processes `max_queued` can be exceeded by what the
/// other processes admitted between samples, and an admission racing a newly posted sample
/// may not be counted against it.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
struct RevisionQueueState {
    sample: QueueSample,
    received_at_unix_ms: u64,
    admitted_since_sample: u64,
}

impl RevisionQueueState {
    fn fresh_queued(&self, now_ms: u64, stale_ms: u64) -> Option<u64> {
        let age_ms = now_ms.saturating_sub(self.received_at_unix_ms);
        (age_ms < stale_ms).then(|| {
            self.sample
                .queued
                .saturating_add(self.admitted_since_sample)
        })
    }
}

/// Per-revision admission counters reported by `GET /v1/functions/<name>/status`.
///
/// Counts of this API process since it started; with several API processes each reports its own.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
struct RevisionAdmissionCounters {
    accepted: u64,
    rejected: u64,
}

/// Thread-safe, strictly tenant-scoped store of function pool definitions keyed by
/// `(TenantId, name)`.
///
/// Lock order when multiple locks on this store are held together:
/// `cache` -> `last_samples` -> `admission_counters`.
pub struct FunctionPoolStore {
    backing: Arc<dyn FunctionStoreBacking>,
    cache: Arc<RwLock<FunctionCache>>,
    /// Per-`(tenant, name, revision)` in-process queue depth state.
    ///
    /// Bounded by the live functions and retained revisions (`MAX_FUNCTION_REVISIONS` per
    /// function) in `cache`: entries are removed on local delete, revision retirement,
    /// `create_entry`, and whenever a single-key read or write installs another incarnation
    /// (`cache_apply_if_unmodified`), and pruned to live cache keys after every full
    /// non-degraded sync from the backing (`sync_cache_from_backing`).
    last_samples: Arc<RwLock<RevisionSampleMap>>,
    /// Per-`(tenant, name, revision)` admission counters of this API process since it started;
    /// with several API processes each reports its own.
    ///
    /// Bounded by the live functions and retained revisions (`MAX_FUNCTION_REVISIONS` per
    /// function) in `cache`: entries are removed on local delete, revision retirement,
    /// `create_entry`, and whenever a single-key read or write installs another incarnation
    /// (`cache_apply_if_unmodified`), and pruned to live cache keys after every full
    /// non-degraded sync from the backing (`sync_cache_from_backing`).
    admission_counters: Arc<RwLock<RevisionCounterMap>>,
    op_locks: Mutex<FunctionOpLockMap>,
    #[cfg(test)]
    slot_seed: RequestId,
    next_pool_gen: AtomicU64,
    poll_stop: Arc<(Mutex<bool>, Condvar)>,
    poll_thread: Mutex<Option<JoinHandle<()>>>,
}

impl Default for FunctionPoolStore {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for FunctionPoolStore {
    fn drop(&mut self) {
        self.shutdown();
    }
}

impl fmt::Debug for FunctionPoolStore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let count = self.cache.read().map(|g| g.entries.len()).unwrap_or(0);
        f.debug_struct("FunctionPoolStore")
            .field("pools", &count)
            .finish()
    }
}

struct LoadedEntry {
    entry: FunctionPoolEntry,
    raw: Vec<u8>,
}

enum CasEntryError {
    Unavailable(String),
    Encode(String),
    CasMismatch { current: Option<Box<LoadedEntry>> },
}

enum CasModifyAction<T, E> {
    /// Persist `next` (or delete when `None`) with compare-and-set, then return `value`.
    Write {
        next: Option<Box<FunctionPoolEntry>>,
        value: T,
    },
    /// Return `value` without writing to the backing.
    NoWrite(T),
    /// Stop and return an error without writing to the backing.
    Abort(E),
}

fn format_undecodable_entry_error(raw_key: &str, err: &EntryCodecError) -> String {
    format!(
        "function store key `{raw_key}` cannot be decoded ({err}); the function store must be recreated"
    )
}

fn decode_loaded_entry(raw_key: &str, raw: Vec<u8>) -> Result<LoadedEntry, String> {
    let entry = decode_entry(&raw).map_err(|err| format_undecodable_entry_error(raw_key, &err))?;
    Ok(LoadedEntry { entry, raw })
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
enum SyncMode {
    /// Initial load at startup: fail on any reachable undecodable entry.
    Initial,
    /// Periodic or manual sync after startup: skip undecodable entries (logging once per key)
    /// while loading every other entry.
    Refresh,
}

fn sync_cache_from_backing(
    backing: &dyn FunctionStoreBacking,
    cache: &RwLock<FunctionCache>,
    last_samples: &RwLock<RevisionSampleMap>,
    admission_counters: &RwLock<RevisionCounterMap>,
    mode: SyncMode,
) -> Result<Option<Vec<(TenantId, String)>>, String> {
    let start_epoch = cache.read().unwrap_or_else(|e| e.into_inner()).write_epoch;
    match backing.load_all() {
        Ok(items) => {
            let mut loaded = BTreeMap::new();
            let mut bad_entries: BTreeMap<(TenantId, String), (String, String)> = BTreeMap::new();
            for (raw_key, raw_bytes) in items {
                let Some((tid, name)) = parse_function_store_key(&raw_key) else {
                    continue;
                };
                match decode_entry(&raw_bytes) {
                    Ok(entry) => {
                        loaded.insert((tid, name), entry);
                    }
                    Err(err) => {
                        let cause = format_undecodable_entry_error(&raw_key, &err);
                        if mode == SyncMode::Initial {
                            return Err(cause);
                        }
                        bad_entries.insert((tid, name), (raw_key, cause));
                    }
                }
            }
            let mut guard = cache.write().unwrap_or_else(|e| e.into_inner());
            let newer_keys: Vec<(TenantId, String)> = guard
                .key_epochs
                .iter()
                .filter(|&(_, &epoch)| epoch > start_epoch)
                .map(|(k, _)| k.clone())
                .collect();
            for k in newer_keys {
                bad_entries.remove(&k);
                match guard.entries.get(&k).cloned() {
                    Some(local_entry) => {
                        loaded.insert(k, local_entry);
                    }
                    None => {
                        loaded.remove(&k);
                    }
                }
            }
            let pending_keys: Vec<(TenantId, String)> = loaded
                .iter()
                .filter(|(_, entry)| entry.has_unresolved_intents())
                .map(|(k, _)| k.clone())
                .collect();
            for (key, (raw_key, cause)) in &bad_entries {
                if guard.logged_undecodable.insert(key.clone()) {
                    eprintln!(
                        "rvisor-infra-api: skipping undecodable function store key `{raw_key}`: {cause}"
                    );
                    #[cfg(test)]
                    {
                        guard.undecodable_log_lines += 1;
                    }
                }
            }
            guard
                .logged_undecodable
                .retain(|k| bad_entries.contains_key(k));
            guard.undecodable = bad_entries
                .into_iter()
                .map(|(k, (_, cause))| (k, cause))
                .collect();
            guard.write_epoch = guard.write_epoch.saturating_add(1);
            let sync_epoch = guard.write_epoch;
            let prev_entries = std::mem::replace(&mut guard.entries, loaded);
            guard.last_full_sync_epoch = sync_epoch;
            guard.key_epochs.retain(|_, epoch| *epoch > start_epoch);
            guard.last_sync_ok = Instant::now();
            guard.degraded = false;

            // Prune process-local maps to live (tenant, name, revision) keys in strict lock
            // order: `cache` (already write-locked) -> `last_samples` -> `admission_counters`.
            let is_live_rev = |tid: TenantId, name: &str, rev: u64| -> bool {
                let key = (tid, name.to_owned());
                let Some(entry) = guard.entries.get(&key) else {
                    return false;
                };
                if !entry.revisions.contains_key(&rev) {
                    return false;
                }
                prev_entries.get(&key).is_none_or(|prev| {
                    prev.generation == entry.generation && prev.slot_seed == entry.slot_seed
                })
            };
            let mut samples_guard = last_samples.write().unwrap_or_else(|e| e.into_inner());
            samples_guard.retain(|(tid, name, rev), _| is_live_rev(*tid, name, *rev));
            let mut counters_guard = admission_counters
                .write()
                .unwrap_or_else(|e| e.into_inner());
            counters_guard.retain(|(tid, name, rev), _| is_live_rev(*tid, name, *rev));
            Ok(Some(pending_keys))
        }
        Err(_) => {
            let mut guard = cache.write().unwrap_or_else(|e| e.into_inner());
            guard.degraded = true;
            Ok(None)
        }
    }
}

fn compute_replica_request_id(
    slot_seed: RequestId,
    pool_gen: u64,
    tenant_id: TenantId,
    name: &str,
    revision: u64,
    slot: u64,
) -> RequestId {
    let mut ctx = ring::digest::Context::new(&ring::digest::SHA256);
    ctx.update(REPLICA_REQ_ID_DOMAIN);
    ctx.update(&slot_seed);
    ctx.update(&pool_gen.to_le_bytes());
    ctx.update(&tenant_id.to_le_bytes());
    ctx.update(&(name.len() as u64).to_le_bytes());
    ctx.update(name.as_bytes());
    ctx.update(&revision.to_le_bytes());
    ctx.update(&slot.to_le_bytes());
    let digest = ctx.finish();
    let mut out = [0u8; 16];
    out.copy_from_slice(&digest.as_ref()[..16]);
    out
}

fn apply_update_to_entry(
    entry: &FunctionPoolEntry,
    patch: &FunctionPoolUpdate,
) -> Result<FunctionPoolEntry, FunctionPoolError> {
    let existing = &entry.current;
    let mut candidate = existing.clone();
    if let Some(ref image) = patch.image {
        candidate.image = image.clone();
        normalize_optional_string(&mut candidate.image);
    }
    if let Some(ref spec_digest) = patch.spec_digest {
        candidate.spec_digest = spec_digest.clone();
        normalize_optional_string(&mut candidate.spec_digest);
    }
    if let Some(v) = patch.queue_object_id {
        candidate.queue_object_id = v;
    }
    if let Some(v) = patch.shape_class {
        candidate.shape_class = v;
    }
    if let Some(v) = patch.cpu_millis {
        candidate.cpu_millis = v;
    }
    if let Some(v) = patch.memory_mib {
        candidate.memory_mib = v;
    }
    if let Some(v) = patch.tier {
        candidate.tier = v;
    }
    if let Some(v) = patch.target_concurrency {
        candidate.target_concurrency = v;
        if patch.max_concurrency.is_none() {
            candidate.max_concurrency = candidate.max_concurrency.max(v);
        }
    }
    if let Some(v) = patch.max_concurrency {
        candidate.max_concurrency = v;
    }
    if let Some(v) = patch.min_replicas {
        candidate.min_replicas = v;
    }
    if let Some(v) = patch.max_replicas {
        candidate.max_replicas = v;
    }
    if let Some(v) = patch.buffer_replicas {
        candidate.buffer_replicas = v;
    }
    if let Some(v) = patch.scaleup_window_ms {
        candidate.scaleup_window_ms = v;
    }
    if let Some(v) = patch.scaledown_window_ms {
        candidate.scaledown_window_ms = v;
    }
    if let Some(v) = patch.stale_after_ms {
        candidate.stale_after_ms = v;
    }
    if let Some(v) = patch.queue_age_target_ms {
        candidate.queue_age_target_ms = v;
    }
    if let Some(v) = patch.max_queued {
        candidate.max_queued = v;
    }

    candidate.validate()?;

    let creates_revision = candidate.image != existing.image
        || candidate.spec_digest != existing.spec_digest
        || candidate.queue_object_id != existing.queue_object_id;

    let next_revision = entry
        .highest_revision
        .checked_add(1)
        .ok_or_else(|| FunctionPoolError::InvalidInput("revision counter overflow".to_owned()))?;

    if let Some(expected) = patch.expected_revision
        && (!creates_revision || next_revision != expected)
    {
        return Err(FunctionPoolError::RevisionConflict {
            expected,
            actual: creates_revision.then_some(next_revision),
        });
    }

    let mut updated = entry.clone();
    if creates_revision {
        if let Some(conflict) = updated
            .revisions
            .values()
            .find(|rev| rev.meta.queue_object_id == candidate.queue_object_id)
        {
            return Err(FunctionPoolError::InvalidInput(format!(
                "a new revision needs its own queue: `queue_object_id` {} is already used by revision {}",
                candidate.queue_object_id, conflict.meta.revision
            )));
        }
        if updated.revisions.len() >= MAX_FUNCTION_REVISIONS {
            return Err(FunctionPoolError::InvalidInput(format!(
                "function pool already has {MAX_FUNCTION_REVISIONS} retained revisions; retire a revision first"
            )));
        }
        let now = now_unix_ms().max(existing.updated_at_unix_ms);
        candidate.revision = next_revision;
        candidate.updated_at_unix_ms = now;
        updated.highest_revision = next_revision;
        updated.revisions.insert(
            next_revision,
            StoredRevision::new(FunctionRevision {
                revision: next_revision,
                image: candidate.image.clone(),
                spec_digest: candidate.spec_digest.clone(),
                queue_object_id: candidate.queue_object_id,
                created_at_unix_ms: now,
            }),
        );
        updated.current = candidate;
    } else {
        candidate.updated_at_unix_ms = now_unix_ms().max(existing.updated_at_unix_ms);
        updated.current = candidate;
    }

    Ok(updated)
}

fn apply_rollback_to_entry(
    entry: &FunctionPoolEntry,
    revision: u64,
) -> Result<FunctionPoolEntry, FunctionPoolError> {
    if revision == 0 {
        return Err(FunctionPoolError::InvalidInput(
            "`revision` must be >= 1".to_owned(),
        ));
    }
    if entry.current.revision == revision {
        return Ok(entry.clone());
    }
    let mut updated = entry.clone();
    let Some(target_rev) = updated.revisions.get_mut(&revision) else {
        return Err(FunctionPoolError::NotFound);
    };
    let target = target_rev.meta.clone();
    if target_rev.desired_replicas < updated.current.min_replicas {
        target_rev.desired_replicas = updated.current.min_replicas;
    }
    updated.current.revision = target.revision;
    updated.current.image = target.image;
    updated.current.spec_digest = target.spec_digest;
    updated.current.queue_object_id = target.queue_object_id;
    updated.current.updated_at_unix_ms = now_unix_ms().max(updated.current.updated_at_unix_ms);
    Ok(updated)
}

fn apply_retire_to_entry(
    entry: &FunctionPoolEntry,
    revision: u64,
) -> Result<FunctionPoolEntry, FunctionPoolError> {
    if revision == 0 {
        return Err(FunctionPoolError::InvalidInput(
            "`revision` must be >= 1".to_owned(),
        ));
    }
    if entry.current.revision == revision {
        return Err(FunctionPoolError::InvalidInput(format!(
            "cannot retire current revision {revision}"
        )));
    }
    let mut updated = entry.clone();
    if updated.revisions.remove(&revision).is_none() {
        return Err(FunctionPoolError::NotFound);
    }
    Ok(updated)
}

impl FunctionPoolStore {
    /// Create an empty in-memory function pool store.
    pub fn new() -> Self {
        Self::with_backing(Arc::new(MemoryFunctionBacking::new()), None)
    }

    /// Construct a store backed by `backing`, optionally polling `load_all` on `poll_interval`.
    ///
    /// Returns `Err` if `backing` is reachable at startup and holds an entry that cannot be
    /// decoded (for example an incompatible older version). When `backing` is unreachable,
    /// startup succeeds with a degraded cache as before.
    pub(crate) fn try_with_backing(
        backing: Arc<dyn FunctionStoreBacking>,
        poll_interval: Option<Duration>,
    ) -> Result<Self, String> {
        let cache = Arc::new(RwLock::new(FunctionCache::new()));
        let last_samples = Arc::new(RwLock::new(BTreeMap::new()));
        let admission_counters = Arc::new(RwLock::new(BTreeMap::new()));
        let _ = sync_cache_from_backing(
            backing.as_ref(),
            &cache,
            &last_samples,
            &admission_counters,
            SyncMode::Initial,
        )?;

        let store = Self {
            backing,
            cache,
            last_samples,
            admission_counters,
            op_locks: Mutex::new(BTreeMap::new()),
            #[cfg(test)]
            slot_seed: generate_request_id(),
            next_pool_gen: AtomicU64::new(1),
            poll_stop: Arc::new((Mutex::new(false), Condvar::new())),
            poll_thread: Mutex::new(None),
        };
        if let Some(interval) = poll_interval {
            store.start_poll_loop(None, interval);
        }
        Ok(store)
    }

    /// Construct a store backed by `backing`, optionally polling `load_all` on `poll_interval`.
    pub(crate) fn with_backing(
        backing: Arc<dyn FunctionStoreBacking>,
        poll_interval: Option<Duration>,
    ) -> Self {
        Self::try_with_backing(backing, poll_interval).expect("initial function store load failed")
    }

    /// Start the background cache refresh and intent-resolution loop on `interval`.
    /// When `state` is `Some`, each poll tick also resolves pending slots and undelivered
    /// stop intents on entries that still carry them.
    pub(crate) fn start_poll_loop(&self, state: Option<Weak<ApiState>>, interval: Duration) {
        let mut slot = self.poll_thread.lock().unwrap_or_else(|e| e.into_inner());
        if slot.is_some() {
            return;
        }
        let backing = Arc::clone(&self.backing);
        let cache = Arc::clone(&self.cache);
        let last_samples = Arc::clone(&self.last_samples);
        let admission_counters = Arc::clone(&self.admission_counters);
        let stop = Arc::clone(&self.poll_stop);
        *slot = thread::Builder::new()
            .name("rvisor-fn-store-poll".to_owned())
            .spawn(move || {
                let (lock, cvar) = &*stop;
                let mut stopped = lock.lock().unwrap_or_else(|e| e.into_inner());
                while !*stopped {
                    let (next, _) = cvar
                        .wait_timeout(stopped, interval)
                        .unwrap_or_else(|e| e.into_inner());
                    stopped = next;
                    if *stopped {
                        break;
                    }
                    drop(stopped);
                    if let Ok(Some(pending_keys)) = sync_cache_from_backing(
                        backing.as_ref(),
                        &cache,
                        &last_samples,
                        &admission_counters,
                        SyncMode::Refresh,
                    ) && let Some(api_state) = state.as_ref().and_then(Weak::upgrade)
                    {
                        for (tenant_id, name) in pending_keys {
                            if *lock.lock().unwrap_or_else(|e| e.into_inner()) {
                                break;
                            }
                            let fn_lock = api_state.functions.lock_function(tenant_id, &name);
                            let Ok(_op_guard) = fn_lock.try_lock() else {
                                continue;
                            };
                            let _ = resolve_intents(&api_state, tenant_id, &name);
                        }
                    }
                    stopped = lock.lock().unwrap_or_else(|e| e.into_inner());
                }
            })
            .ok();
    }

    /// Stop the background cache poll thread, if one was started.
    pub(crate) fn shutdown(&self) {
        let (lock, cvar) = &*self.poll_stop;
        {
            let mut stopped = lock.lock().unwrap_or_else(|e| e.into_inner());
            if *stopped {
                return;
            }
            *stopped = true;
            cvar.notify_all();
        }
        if let Some(handle) = self
            .poll_thread
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            let _ = handle.join();
        }
    }

    /// Refresh the in-process cache from the backing immediately.
    #[cfg(test)]
    pub(crate) fn poll_now(&self) -> bool {
        matches!(
            sync_cache_from_backing(
                self.backing.as_ref(),
                &self.cache,
                &self.last_samples,
                &self.admission_counters,
                SyncMode::Refresh,
            ),
            Ok(Some(_))
        )
    }

    /// Number of undecodable-key log lines emitted by this store (test helper).
    #[cfg(test)]
    pub(crate) fn undecodable_log_count(&self) -> usize {
        self.cache
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .undecodable_log_lines
    }

    #[cfg(test)]
    fn has_admission_counter(&self, tenant_id: TenantId, name: &str, revision: u64) -> bool {
        self.admission_counters
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .contains_key(&(tenant_id, name.to_owned(), revision))
    }

    #[cfg(test)]
    fn has_any_admission_counter(&self, tenant_id: TenantId, name: &str) -> bool {
        self.admission_counters
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .keys()
            .any(|(tid, n, _)| *tid == tenant_id && n == name)
    }

    #[cfg(test)]
    fn has_last_sample(&self, tenant_id: TenantId, name: &str, revision: u64) -> bool {
        self.last_samples
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .contains_key(&(tenant_id, name.to_owned(), revision))
    }

    #[cfg(test)]
    fn has_any_last_sample(&self, tenant_id: TenantId, name: &str) -> bool {
        self.last_samples
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .keys()
            .any(|(tid, n, _)| *tid == tenant_id && n == name)
    }

    /// Cache age in milliseconds when the backing store is unreachable/degraded, else `None`.
    #[cfg(test)]
    pub(crate) fn stale_cache_age_ms(&self) -> Option<u64> {
        let guard = self.cache.read().unwrap_or_else(|e| e.into_inner());
        guard
            .degraded
            .then(|| guard.last_sync_ok.elapsed().as_millis() as u64)
    }

    fn cache_key_epoch(&self, tenant_id: TenantId, name: &str) -> u64 {
        let key = (tenant_id, name.to_owned());
        let guard = self.cache.read().unwrap_or_else(|e| e.into_inner());
        guard.effective_key_epoch(&key)
    }

    /// Apply a backing read or write result to the cache only if no write or full sync has
    /// updated `(tenant_id, name)` since `read_epoch` was captured before the backing call.
    ///
    /// When the applied entry is a different incarnation of the function (another generation or
    /// slot seed, or the function appearing or disappearing), its samples and counters are
    /// dropped under the same cache write lock.
    fn cache_apply_if_unmodified(
        &self,
        tenant_id: TenantId,
        name: &str,
        read_epoch: u64,
        entry: Option<&FunctionPoolEntry>,
    ) {
        let key = (tenant_id, name.to_owned());
        {
            let guard = self.cache.read().unwrap_or_else(|e| e.into_inner());
            if guard.effective_key_epoch(&key) != read_epoch {
                return;
            }
            if !guard.undecodable.contains_key(&key)
                && !guard.logged_undecodable.contains(&key)
                && guard.entries.get(&key) == entry
            {
                return;
            }
        }
        let mut guard = self.cache.write().unwrap_or_else(|e| e.into_inner());
        if guard.effective_key_epoch(&key) != read_epoch {
            return;
        }
        if !guard.undecodable.contains_key(&key)
            && !guard.logged_undecodable.contains(&key)
            && guard.entries.get(&key) == entry
        {
            return;
        }
        let same_incarnation = match (guard.entries.get(&key), entry) {
            (Some(prev), Some(next)) => {
                prev.generation == next.generation && prev.slot_seed == next.slot_seed
            }
            (None, None) => true,
            _ => false,
        };
        guard.apply_locked(key, entry);
        if same_incarnation {
            return;
        }
        // Samples and counters belong to the incarnation that just left the cache. Same lock
        // order as the full sync: `cache` (write-locked) -> `last_samples` -> `admission_counters`.
        let other_function = |(tid, n, _): &RevisionKey| !(*tid == tenant_id && n == name);
        self.last_samples
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|k, _| other_function(k));
        self.admission_counters
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|k, _| other_function(k));
    }

    fn mark_degraded(&self) {
        let mut guard = self.cache.write().unwrap_or_else(|e| e.into_inner());
        guard.degraded = true;
    }

    fn record_undecodable(&self, tenant_id: TenantId, name: &str, raw_key: &str, cause: String) {
        let mut guard = self.cache.write().unwrap_or_else(|e| e.into_inner());
        guard.record_undecodable_locked((tenant_id, name.to_owned()), raw_key, cause);
    }

    fn load_entry_fresh(
        &self,
        tenant_id: TenantId,
        name: &str,
    ) -> Result<Option<LoadedEntry>, FunctionPoolError> {
        let read_epoch = self.cache_key_epoch(tenant_id, name);
        let raw_key = function_store_key(tenant_id, name);
        match self.backing.get(&raw_key) {
            Ok(Some(raw)) => match decode_loaded_entry(&raw_key, raw) {
                Ok(loaded) => {
                    self.cache_apply_if_unmodified(
                        tenant_id,
                        name,
                        read_epoch,
                        Some(&loaded.entry),
                    );
                    Ok(Some(loaded))
                }
                Err(msg) => {
                    self.record_undecodable(tenant_id, name, &raw_key, msg.clone());
                    Err(FunctionPoolError::Internal(msg))
                }
            },
            Ok(None) => {
                self.cache_apply_if_unmodified(tenant_id, name, read_epoch, None);
                Ok(None)
            }
            Err(FunctionBackingError::Unavailable(msg)) => {
                self.mark_degraded();
                Err(FunctionPoolError::Unavailable(msg))
            }
            Err(FunctionBackingError::CasMismatch { .. }) => Err(FunctionPoolError::Unavailable(
                "unexpected compare-and-set mismatch on read".to_owned(),
            )),
        }
    }

    fn cas_entry(
        &self,
        tenant_id: TenantId,
        name: &str,
        expected_raw: Option<&[u8]>,
        new_value: Option<&FunctionPoolEntry>,
    ) -> Result<Option<Vec<u8>>, CasEntryError> {
        let op_epoch = self.cache_key_epoch(tenant_id, name);
        let raw_key = function_store_key(tenant_id, name);
        let encoded = match new_value {
            Some(entry) => Some(
                encode_entry(entry)
                    .map_err(|err| CasEntryError::Encode(format!("encode failed: {err}")))?,
            ),
            None => None,
        };
        match self.backing.cas(&raw_key, expected_raw, encoded.as_deref()) {
            Ok(()) => {
                self.cache_apply_if_unmodified(tenant_id, name, op_epoch, new_value);
                Ok(encoded)
            }
            Err(FunctionBackingError::CasMismatch { current }) => {
                let decoded = match current {
                    Some(raw) => match decode_loaded_entry(&raw_key, raw) {
                        Ok(loaded) => Some(loaded),
                        Err(msg) => {
                            self.record_undecodable(tenant_id, name, &raw_key, msg.clone());
                            return Err(CasEntryError::Encode(msg));
                        }
                    },
                    None => None,
                };
                self.cache_apply_if_unmodified(
                    tenant_id,
                    name,
                    op_epoch,
                    decoded.as_ref().map(|loaded| &loaded.entry),
                );
                Err(CasEntryError::CasMismatch {
                    current: decoded.map(Box::new),
                })
            }
            Err(FunctionBackingError::Unavailable(msg)) => {
                self.mark_degraded();
                Err(CasEntryError::Unavailable(msg))
            }
        }
    }

    /// Read the fresh entry for `(tenant_id, name)`, run `build` to compute the next value
    /// (or skip/abort), and commit via compare-and-set with up to `max_retries` attempts.
    fn cas_modify<T, E, F>(
        &self,
        tenant_id: TenantId,
        name: &str,
        max_retries: usize,
        conflict_msg: &str,
        map_err: impl Fn(FunctionPoolError) -> E,
        mut build: F,
    ) -> Result<T, E>
    where
        F: FnMut(Option<&FunctionPoolEntry>) -> CasModifyAction<T, E>,
    {
        let mut current = self.load_entry_fresh(tenant_id, name).map_err(&map_err)?;
        for _ in 0..max_retries {
            let expected_raw = current.as_ref().map(|loaded| loaded.raw.as_slice());
            match build(current.as_ref().map(|loaded| &loaded.entry)) {
                CasModifyAction::Write { next, value } => {
                    match self.cas_entry(tenant_id, name, expected_raw, next.as_deref()) {
                        Ok(_) => return Ok(value),
                        Err(CasEntryError::CasMismatch { current: fresh }) => {
                            current = fresh.map(|b| *b);
                        }
                        Err(CasEntryError::Unavailable(msg)) => {
                            return Err(map_err(FunctionPoolError::Unavailable(msg)));
                        }
                        Err(CasEntryError::Encode(msg)) => {
                            return Err(map_err(FunctionPoolError::Internal(msg)));
                        }
                    }
                }
                CasModifyAction::NoWrite(value) => return Ok(value),
                CasModifyAction::Abort(err) => return Err(err),
            }
        }
        Err(map_err(FunctionPoolError::Conflict(
            conflict_msg.to_owned(),
        )))
    }

    fn get_last_sample(
        &self,
        tenant_id: TenantId,
        name: &str,
        revision: u64,
    ) -> Option<QueueSample> {
        let guard = self.last_samples.read().unwrap_or_else(|e| e.into_inner());
        guard
            .get(&(tenant_id, name.to_owned(), revision))
            .map(|state| state.sample)
    }

    fn set_last_sample(
        &self,
        tenant_id: TenantId,
        name: &str,
        revision: u64,
        sample: QueueSample,
        received_at_unix_ms: u64,
    ) {
        let mut guard = self.last_samples.write().unwrap_or_else(|e| e.into_inner());
        guard.insert(
            (tenant_id, name.to_owned(), revision),
            RevisionQueueState {
                sample,
                received_at_unix_ms,
                admitted_since_sample: 0,
            },
        );
    }

    /// Estimate queued depth (`last_sample.queued + admitted_since_sample`) when the revision has
    /// a sample received within `stale_ms` on the API's clock. Returns `None` when no fresh
    /// sample is available because the API has no data client and will not guess.
    ///
    /// Both the sample and `admitted_since_sample` live in memory per API process: with several
    /// API processes, `max_queued` can be exceeded by what the others admitted between samples,
    /// and an admission racing a new sample (`set_last_sample`) may not be counted against it.
    fn fresh_estimated_queued(
        &self,
        tenant_id: TenantId,
        name: &str,
        revision: u64,
        now_ms: u64,
        stale_ms: u64,
    ) -> Option<u64> {
        let guard = self.last_samples.read().unwrap_or_else(|e| e.into_inner());
        let state = guard.get(&(tenant_id, name.to_owned(), revision))?;
        state.fresh_queued(now_ms, stale_ms)
    }

    fn record_admitted_since_sample(
        &self,
        tenant_id: TenantId,
        name: &str,
        revision: u64,
        count: u64,
    ) {
        let mut guard = self.last_samples.write().unwrap_or_else(|e| e.into_inner());
        if let Some(state) = guard.get_mut(&(tenant_id, name.to_owned(), revision)) {
            state.admitted_since_sample = state.admitted_since_sample.saturating_add(count);
        }
    }

    /// Re-validate the warm fast-path snapshot against this process's cache, verify `max_queued`
    /// against any fresh sample, and record `count` as admitted (or `rejected` on `429`).
    ///
    /// Lock order: `cache` (read) -> `last_samples` (write) -> `admission_counters` (write).
    /// Returns `Stale` without recording anything when the cached function is absent, changed
    /// generation/slot seed or current revision, or any counted active replica is no longer
    /// tracked or has been marked `stopping`.
    #[allow(clippy::too_many_arguments)]
    fn try_record_warm_admission(
        &self,
        tenant_id: TenantId,
        name: &str,
        generation: u64,
        slot_seed: RequestId,
        revision: u64,
        counted_replicas: &[JobId],
        max_queued: Option<u64>,
        count: u64,
        now_ms: u64,
        stale_ms: u64,
    ) -> WarmAdmissionOutcome {
        let cache_key = (tenant_id, name.to_owned());
        let cache_guard = self.cache.read().unwrap_or_else(|e| e.into_inner());
        let valid = cache_guard.entries.get(&cache_key).is_some_and(|cached| {
            cached.generation == generation
                && cached.slot_seed == slot_seed
                && cached.current.revision == revision
                && cached.revisions.get(&revision).is_some_and(|cached_rev| {
                    !counted_replicas.is_empty()
                        && counted_replicas.iter().all(|&job_id| {
                            cached_rev
                                .replicas
                                .iter()
                                .any(|r| r.job_id == job_id && !r.stopping)
                        })
                })
        });
        if !valid {
            return WarmAdmissionOutcome::Stale;
        }

        let rev_key = (tenant_id, name.to_owned(), revision);
        let mut samples_guard = self.last_samples.write().unwrap_or_else(|e| e.into_inner());
        let mut rejected_queued = None;
        if let Some(state) = samples_guard.get_mut(&rev_key) {
            if let Some(limit) = max_queued
                && let Some(queued) = state.fresh_queued(now_ms, stale_ms)
                && queued.saturating_add(count) > limit
            {
                rejected_queued = Some(queued);
            } else {
                state.admitted_since_sample = state.admitted_since_sample.saturating_add(count);
            }
        }
        let mut counters_guard = self
            .admission_counters
            .write()
            .unwrap_or_else(|e| e.into_inner());
        let entry = counters_guard.entry(rev_key).or_default();
        if let Some(queued) = rejected_queued {
            entry.rejected = entry.rejected.saturating_add(count);
            return WarmAdmissionOutcome::QueueFull(queued);
        }
        entry.accepted = entry.accepted.saturating_add(count);
        WarmAdmissionOutcome::Admitted
    }

    /// Re-validate against this process's cache and record `count` in `rejected` on the
    /// lock-free `429 queue_full` fast path.
    ///
    /// Lock order: `cache` (read) -> `admission_counters` (write). Returns `false` without
    /// recording anything when the function is no longer present in the cache with the same
    /// generation/slot seed and current revision.
    fn try_record_fast_rejected(
        &self,
        tenant_id: TenantId,
        name: &str,
        generation: u64,
        slot_seed: RequestId,
        revision: u64,
        count: u64,
    ) -> bool {
        let cache_key = (tenant_id, name.to_owned());
        let cache_guard = self.cache.read().unwrap_or_else(|e| e.into_inner());
        let valid = cache_guard.entries.get(&cache_key).is_some_and(|cached| {
            cached.generation == generation
                && cached.slot_seed == slot_seed
                && cached.current.revision == revision
                && cached.revisions.contains_key(&revision)
        });
        if !valid {
            return false;
        }
        let mut counters_guard = self
            .admission_counters
            .write()
            .unwrap_or_else(|e| e.into_inner());
        let entry = counters_guard
            .entry((tenant_id, name.to_owned(), revision))
            .or_default();
        entry.rejected = entry.rejected.saturating_add(count);
        true
    }

    fn get_admission_counters(&self, tenant_id: TenantId, name: &str, revision: u64) -> (u64, u64) {
        let guard = self
            .admission_counters
            .read()
            .unwrap_or_else(|e| e.into_inner());
        guard
            .get(&(tenant_id, name.to_owned(), revision))
            .map_or((0, 0), |c| (c.accepted, c.rejected))
    }

    fn record_accepted(&self, tenant_id: TenantId, name: &str, revision: u64, count: u64) {
        let mut guard = self
            .admission_counters
            .write()
            .unwrap_or_else(|e| e.into_inner());
        let entry = guard
            .entry((tenant_id, name.to_owned(), revision))
            .or_default();
        entry.accepted = entry.accepted.saturating_add(count);
    }

    fn record_rejected(&self, tenant_id: TenantId, name: &str, revision: u64, count: u64) {
        let mut guard = self
            .admission_counters
            .write()
            .unwrap_or_else(|e| e.into_inner());
        let entry = guard
            .entry((tenant_id, name.to_owned(), revision))
            .or_default();
        entry.rejected = entry.rejected.saturating_add(count);
    }

    fn remove_last_sample(&self, tenant_id: TenantId, name: &str, revision: u64) {
        let mut guard = self.last_samples.write().unwrap_or_else(|e| e.into_inner());
        guard.remove(&(tenant_id, name.to_owned(), revision));
        drop(guard);
        let mut cguard = self
            .admission_counters
            .write()
            .unwrap_or_else(|e| e.into_inner());
        cguard.remove(&(tenant_id, name.to_owned(), revision));
    }

    fn remove_all_last_samples(&self, tenant_id: TenantId, name: &str) {
        let mut guard = self.last_samples.write().unwrap_or_else(|e| e.into_inner());
        guard.retain(|(tid, n, _), _| !(*tid == tenant_id && n == name));
        drop(guard);
        let mut cguard = self
            .admission_counters
            .write()
            .unwrap_or_else(|e| e.into_inner());
        cguard.retain(|(tid, n, _), _| !(*tid == tenant_id && n == name));
    }

    /// Validate and insert a new function pool record for `(record.tenant_id, record.name)`.
    pub fn create(
        &self,
        record: FunctionPoolRecord,
    ) -> Result<FunctionPoolRecord, FunctionPoolError> {
        self.create_entry(record).map(|e| e.current)
    }

    fn create_entry(
        &self,
        mut record: FunctionPoolRecord,
    ) -> Result<FunctionPoolEntry, FunctionPoolError> {
        normalize_optional_string(&mut record.image);
        normalize_optional_string(&mut record.spec_digest);
        record.revision = 1;
        record.validate()?;

        let now = now_unix_ms();
        if record.created_at_unix_ms == 0 {
            record.created_at_unix_ms = now;
        }
        if record.updated_at_unix_ms == 0 {
            record.updated_at_unix_ms = record.created_at_unix_ms;
        }

        let initial_rev = FunctionRevision {
            revision: 1,
            image: record.image.clone(),
            spec_digest: record.spec_digest.clone(),
            queue_object_id: record.queue_object_id,
            created_at_unix_ms: record.created_at_unix_ms,
        };
        let tenant_id = record.tenant_id;
        let name = record.name.clone();
        let entry = FunctionPoolEntry {
            generation: self.next_pool_gen.fetch_add(1, Ordering::Relaxed),
            slot_seed: generate_request_id(),
            current: record,
            highest_revision: 1,
            revisions: BTreeMap::from([(1, StoredRevision::new(initial_rev))]),
        };

        for _ in 0..MAX_FUNCTION_CAS_RETRIES {
            match self.cas_entry(tenant_id, &name, None, Some(&entry)) {
                Ok(_) => {
                    self.remove_all_last_samples(tenant_id, &name);
                    return Ok(entry);
                }
                Err(CasEntryError::CasMismatch { current: Some(_) }) => {
                    return Err(FunctionPoolError::AlreadyExists { tenant_id, name });
                }
                Err(CasEntryError::CasMismatch { current: None }) => continue,
                Err(CasEntryError::Unavailable(msg)) => {
                    return Err(FunctionPoolError::Unavailable(msg));
                }
                Err(CasEntryError::Encode(msg)) => {
                    return Err(FunctionPoolError::Internal(msg));
                }
            }
        }
        Err(FunctionPoolError::Conflict(
            "exhausted compare-and-set retries creating function pool".to_owned(),
        ))
    }

    /// Look up one function pool owned by `tenant_id`.
    pub fn get(&self, tenant_id: TenantId, name: &str) -> Option<FunctionPoolRecord> {
        match self.get_entry_cached(tenant_id, name).0 {
            CachedEntryLookup::Found(e) => Some(e.current),
            CachedEntryLookup::Missing | CachedEntryLookup::Undecodable(_) => None,
        }
    }

    fn get_entry_cached(
        &self,
        tenant_id: TenantId,
        name: &str,
    ) -> (CachedEntryLookup, Option<u64>) {
        let guard = self.cache.read().unwrap_or_else(|e| e.into_inner());
        let age = guard
            .degraded
            .then(|| guard.last_sync_ok.elapsed().as_millis() as u64);
        let key = (tenant_id, name.to_owned());
        let lookup = if let Some(entry) = guard.entries.get(&key) {
            CachedEntryLookup::Found(Box::new(entry.clone()))
        } else if let Some(cause) = guard.undecodable.get(&key) {
            CachedEntryLookup::Undecodable(cause.clone())
        } else {
            CachedEntryLookup::Missing
        };
        (lookup, age)
    }

    /// Return all retained revisions for `(tenant_id, name)` sorted ascending by revision number.
    pub fn revisions(&self, tenant_id: TenantId, name: &str) -> Option<Vec<FunctionRevision>> {
        let guard = self.cache.read().unwrap_or_else(|e| e.into_inner());
        guard
            .entries
            .get(&(tenant_id, name.to_owned()))
            .map(|e| e.revisions.values().map(|r| r.meta.clone()).collect())
    }

    /// List all function pools owned by `tenant_id`, sorted deterministically by name.
    pub fn list_for_tenant(&self, tenant_id: TenantId) -> Vec<FunctionPoolRecord> {
        self.list_entries_for_tenant_cached(tenant_id)
            .0
            .into_iter()
            .map(|e| e.current)
            .collect()
    }

    fn list_entries_for_tenant_cached(
        &self,
        tenant_id: TenantId,
    ) -> (Vec<FunctionPoolEntry>, Option<u64>) {
        let guard = self.cache.read().unwrap_or_else(|e| e.into_inner());
        let age = guard
            .degraded
            .then(|| guard.last_sync_ok.elapsed().as_millis() as u64);
        let entries = guard
            .entries
            .iter()
            .filter(|((tid, _), _)| *tid == tenant_id)
            .map(|(_, entry)| entry.clone())
            .collect();
        (entries, age)
    }

    /// List all function pools across every tenant, sorted deterministically by
    /// `(tenant_id, name)`.
    pub fn list_all(&self) -> Vec<FunctionPoolRecord> {
        self.list_all_entries_cached()
            .0
            .into_iter()
            .map(|e| e.current)
            .collect()
    }

    fn list_all_entries_cached(&self) -> (Vec<FunctionPoolEntry>, Option<u64>) {
        let guard = self.cache.read().unwrap_or_else(|e| e.into_inner());
        let age = guard
            .degraded
            .then(|| guard.last_sync_ok.elapsed().as_millis() as u64);
        let entries = guard.entries.values().cloned().collect();
        (entries, age)
    }

    /// Atomically apply `patch` to `(tenant_id, name)`, re-validate all invariants, and bump
    /// `updated_at_unix_ms`. Leaves the existing record untouched if validation fails.
    pub fn update(
        &self,
        tenant_id: TenantId,
        name: &str,
        patch: FunctionPoolUpdate,
    ) -> Result<FunctionPoolRecord, FunctionPoolError> {
        self.update_entry(tenant_id, name, patch).map(|e| e.current)
    }

    fn update_entry(
        &self,
        tenant_id: TenantId,
        name: &str,
        patch: FunctionPoolUpdate,
    ) -> Result<FunctionPoolEntry, FunctionPoolError> {
        self.cas_modify(
            tenant_id,
            name,
            MAX_FUNCTION_CAS_RETRIES,
            "exhausted compare-and-set retries updating function pool",
            |e| e,
            |existing| match existing {
                None => CasModifyAction::Abort(FunctionPoolError::NotFound),
                Some(entry) => match apply_update_to_entry(entry, &patch) {
                    Ok(candidate) => CasModifyAction::Write {
                        next: Some(Box::new(candidate.clone())),
                        value: candidate,
                    },
                    Err(err) => CasModifyAction::Abort(err),
                },
            },
        )
    }

    /// Roll `(tenant_id, name)` back to a remembered revision without creating a new revision.
    ///
    /// Replaces `revision`, `image`, `spec_digest`, and `queue_object_id` while leaving scaling
    /// settings intact and remembering the outgoing revision. Rolling back to the current
    /// revision is a no-op success.
    pub fn rollback(
        &self,
        tenant_id: TenantId,
        name: &str,
        revision: u64,
    ) -> Result<FunctionPoolRecord, FunctionPoolError> {
        self.rollback_entry(tenant_id, name, revision)
            .map(|e| e.current)
    }

    fn rollback_entry(
        &self,
        tenant_id: TenantId,
        name: &str,
        revision: u64,
    ) -> Result<FunctionPoolEntry, FunctionPoolError> {
        if revision == 0 {
            return Err(FunctionPoolError::InvalidInput(
                "`revision` must be >= 1".to_owned(),
            ));
        }
        self.cas_modify(
            tenant_id,
            name,
            MAX_FUNCTION_CAS_RETRIES,
            "exhausted compare-and-set retries rolling back function pool",
            |e| e,
            |existing| match existing {
                None => CasModifyAction::Abort(FunctionPoolError::NotFound),
                Some(entry) if entry.current.revision == revision => {
                    CasModifyAction::NoWrite(entry.clone())
                }
                Some(entry) => match apply_rollback_to_entry(entry, revision) {
                    Ok(candidate) => CasModifyAction::Write {
                        next: Some(Box::new(candidate.clone())),
                        value: candidate,
                    },
                    Err(err) => CasModifyAction::Abort(err),
                },
            },
        )
    }

    /// Forget a remembered non-current revision of `(tenant_id, name)`.
    pub fn retire_revision(
        &self,
        tenant_id: TenantId,
        name: &str,
        revision: u64,
    ) -> Result<(), FunctionPoolError> {
        if revision == 0 {
            return Err(FunctionPoolError::InvalidInput(
                "`revision` must be >= 1".to_owned(),
            ));
        }
        self.cas_modify(
            tenant_id,
            name,
            MAX_FUNCTION_CAS_RETRIES,
            "exhausted compare-and-set retries retiring function revision",
            |e| e,
            |existing| match existing {
                None => CasModifyAction::Abort(FunctionPoolError::NotFound),
                Some(entry) => match apply_retire_to_entry(entry, revision) {
                    Ok(candidate) => CasModifyAction::Write {
                        next: Some(Box::new(candidate)),
                        value: (),
                    },
                    Err(err) => CasModifyAction::Abort(err),
                },
            },
        )?;
        self.remove_last_sample(tenant_id, name, revision);
        Ok(())
    }

    /// Delete `(tenant_id, name)` and all its retained revisions. Returns `true` if removed.
    pub fn delete(&self, tenant_id: TenantId, name: &str) -> bool {
        self.delete_entry(tenant_id, name).unwrap_or(false)
    }

    fn delete_entry(&self, tenant_id: TenantId, name: &str) -> Result<bool, FunctionPoolError> {
        let removed = self.cas_modify(
            tenant_id,
            name,
            MAX_FUNCTION_CAS_RETRIES,
            "exhausted compare-and-set retries deleting function pool",
            |e| e,
            |existing| match existing {
                None => CasModifyAction::NoWrite(false),
                Some(_) => CasModifyAction::Write {
                    next: None,
                    value: true,
                },
            },
        )?;
        if removed {
            self.remove_all_last_samples(tenant_id, name);
        }
        Ok(removed)
    }

    fn lock_function(&self, tenant_id: TenantId, name: &str) -> Arc<Mutex<()>> {
        let mut map = self.op_locks.lock().unwrap_or_else(|e| e.into_inner());
        map.retain(|_, w| w.strong_count() > 0);
        let key = (tenant_id, name.to_owned());
        if let Some(existing) = map.get(&key).and_then(Weak::upgrade) {
            return existing;
        }
        let arc = Arc::new(Mutex::new(()));
        map.insert(key, Arc::downgrade(&arc));
        arc
    }

    #[cfg(test)]
    fn replica_request_id(
        &self,
        pool_gen: u64,
        tenant_id: TenantId,
        name: &str,
        revision: u64,
        slot: u64,
    ) -> RequestId {
        compute_replica_request_id(self.slot_seed, pool_gen, tenant_id, name, revision, slot)
    }

    fn prune_exited_replicas_best_effort(
        &self,
        tenant_id: TenantId,
        name: &str,
        revision: u64,
        exited: &[JobId],
    ) {
        if exited.is_empty() {
            return;
        }
        let _ = self.cas_modify(
            tenant_id,
            name,
            4,
            "prune exited replicas",
            |e| e,
            |existing| {
                let Some(entry) = existing else {
                    return CasModifyAction::NoWrite(());
                };
                let mut candidate = entry.clone();
                let Some(rev) = candidate.revisions.get_mut(&revision) else {
                    return CasModifyAction::NoWrite(());
                };
                let before = rev.replicas.len();
                rev.replicas.retain(|r| !exited.contains(&r.job_id));
                if rev.replicas.len() == before {
                    CasModifyAction::NoWrite(())
                } else {
                    CasModifyAction::Write {
                        next: Some(Box::new(candidate)),
                        value: (),
                    }
                }
            },
        );
    }
}

/// Validate a function pool name: `1..=63` ASCII `[a-z0-9-]`, starting and ending with `[a-z0-9]`.
pub fn validate_function_name(name: &str) -> Result<(), FunctionPoolError> {
    let bytes = name.as_bytes();
    if bytes.is_empty() || bytes.len() > MAX_FUNCTION_NAME_LEN {
        return Err(FunctionPoolError::InvalidInput(format!(
            "`name` must be 1..={MAX_FUNCTION_NAME_LEN} characters"
        )));
    }
    let is_alnum = |b: u8| b.is_ascii_lowercase() || b.is_ascii_digit();
    if !is_alnum(bytes[0]) || !is_alnum(bytes[bytes.len() - 1]) {
        return Err(FunctionPoolError::InvalidInput(
            "`name` must start and end with `[a-z0-9]`".to_owned(),
        ));
    }
    if !bytes.iter().all(|&b| is_alnum(b) || b == b'-') {
        return Err(FunctionPoolError::InvalidInput(
            "`name` may only contain `[a-z0-9-]`".to_owned(),
        ));
    }
    Ok(())
}

fn normalize_optional_string(opt: &mut Option<String>) {
    if let Some(s) = opt {
        let trimmed = s.trim();
        if trimmed.len() != s.len() {
            *s = trimmed.to_owned();
        }
    }
}

fn validate_optional_non_empty(opt: &Option<String>, field: &str) -> Result<(), FunctionPoolError> {
    if let Some(s) = opt {
        let trimmed = s.trim();
        if trimmed.is_empty() || trimmed.bytes().any(|b| b.is_ascii_control()) {
            return Err(FunctionPoolError::InvalidInput(format!(
                "`{field}` must be a non-empty string without control characters"
            )));
        }
    }
    Ok(())
}

fn parse_job_tier(raw: &str) -> Result<JobTier, String> {
    match raw.trim() {
        "on-demand" => Ok(JobTier::OnDemand),
        "spot" => Ok(JobTier::Spot),
        "batch" => Ok(JobTier::Batch),
        other => Err(format!(
            "invalid `tier` `{other}`: expected `on-demand`, `spot`, or `batch`"
        )),
    }
}

const fn job_tier_as_str(tier: JobTier) -> &'static str {
    match tier {
        JobTier::OnDemand => "on-demand",
        JobTier::Spot => "spot",
        JobTier::Batch => "batch",
    }
}

fn parse_job_runtime(raw: &str) -> Result<JobRuntime, String> {
    match raw.trim() {
        "rvisor" => Ok(JobRuntime::Rvisor),
        "bare" => Ok(JobRuntime::Bare),
        "vivid" => Err(crate::routes::VIVID_SANDBOX_ONLY.to_owned()),
        other => Err(format!(
            "invalid `runtime` `{other}`: expected `rvisor` or `bare`"
        )),
    }
}

const fn job_runtime_as_str(runtime: JobRuntime) -> &'static str {
    match runtime {
        JobRuntime::Rvisor => "rvisor",
        JobRuntime::Bare => "bare",
        JobRuntime::Vivid => "vivid",
    }
}

// ============================================================================
// HTTP Handlers: `/v1/functions`, `/v1/functions/<name>`, `/v1/internal/functions`
// ============================================================================

/// Dispatch `/v1/functions` and `/v1/functions/<name>`.
pub(crate) fn dispatch_functions(
    req: &HttpRequest,
    auth: AuthIdentity,
    state: &ApiState,
) -> HttpResponse {
    if let Err(resp) = require_authenticated(auth, true) {
        return resp;
    }

    if req.path == "/v1/functions" {
        return match req.method.as_str() {
            "POST" => handle_create_function(req, auth, state),
            "GET" | "HEAD" => handle_list_functions(req, auth, state),
            _ => HttpResponse::error(
                true,
                405,
                "Method Not Allowed",
                "method_not_allowed",
                "supported methods: GET, HEAD, POST",
            )
            .with_header("Allow", "GET, HEAD, POST"),
        };
    }

    let Some(rest) = req.path.strip_prefix("/v1/functions/") else {
        return not_found("unknown route");
    };
    if rest.is_empty() {
        return not_found("unknown function path");
    }
    let segments: Vec<&str> = rest.split('/').collect();
    if segments.iter().any(|s| s.is_empty()) {
        return not_found("unknown function path");
    }

    match segments.as_slice() {
        [name] => match req.method.as_str() {
            "GET" | "HEAD" => handle_get_function(req, auth, state, name),
            "PATCH" => handle_patch_function(req, auth, state, name),
            "DELETE" => handle_delete_function(req, auth, state, name),
            _ => HttpResponse::error(
                true,
                405,
                "Method Not Allowed",
                "method_not_allowed",
                "supported methods: GET, HEAD, PATCH, DELETE",
            )
            .with_header("Allow", "GET, HEAD, PATCH, DELETE"),
        },
        [name, "status"] => match req.method.as_str() {
            "GET" | "HEAD" => handle_get_function_status(req, auth, state, name),
            _ => HttpResponse::error(
                true,
                405,
                "Method Not Allowed",
                "method_not_allowed",
                "supported methods: GET, HEAD",
            )
            .with_header("Allow", "GET, HEAD"),
        },
        [name, "rollback"] => match req.method.as_str() {
            "POST" => handle_rollback_function(req, auth, state, name),
            _ => HttpResponse::error(
                true,
                405,
                "Method Not Allowed",
                "method_not_allowed",
                "supported method: POST",
            )
            .with_header("Allow", "POST"),
        },
        [name, "admissions"] => match req.method.as_str() {
            "POST" => handle_admit_function(req, auth, state, name),
            _ => HttpResponse::error(
                true,
                405,
                "Method Not Allowed",
                "method_not_allowed",
                "supported method: POST",
            )
            .with_header("Allow", "POST"),
        },
        [name, "revisions", rev_str] => match req.method.as_str() {
            "DELETE" => handle_retire_revision(req, auth, state, name, rev_str),
            _ => HttpResponse::error(
                true,
                405,
                "Method Not Allowed",
                "method_not_allowed",
                "supported method: DELETE",
            )
            .with_header("Allow", "DELETE"),
        },
        _ => not_found("unknown function path"),
    }
}

fn attach_cache_age(resp: HttpResponse, cache_age_ms: Option<u64>) -> HttpResponse {
    match cache_age_ms {
        Some(age_ms) => resp.with_header(FUNCTION_CACHE_AGE_HEADER, age_ms.to_string()),
        None => resp,
    }
}

fn store_unavailable_response(msg: &str) -> HttpResponse {
    HttpResponse::error(
        true,
        503,
        "Service Unavailable",
        "function_store_unavailable",
        msg,
    )
    .with_header("Retry-After", "1")
}

fn store_conflict_response(msg: &str) -> HttpResponse {
    HttpResponse::error(
        true,
        503,
        "Service Unavailable",
        "function_store_conflict",
        msg,
    )
    .with_header("Retry-After", "1")
}

fn internal_error_response(msg: &str) -> HttpResponse {
    HttpResponse::error(false, 500, "Internal Server Error", "internal_error", msg)
}

/// Admin-only `GET /v1/internal/functions` discovery handler for `rvisor-infra-autoscaler`.
///
/// Caller has already been verified as `AuthIdentity::Admin` by
/// `internal_ingress::dispatch_internal_admin`.
pub(crate) fn handle_internal_list_functions(req: &HttpRequest, state: &ApiState) -> HttpResponse {
    if req.method != "GET" && req.method != "HEAD" {
        return HttpResponse::error(
            true,
            405,
            "Method Not Allowed",
            "method_not_allowed",
            "use GET",
        )
        .with_header("Allow", "GET, HEAD");
    }
    let (entries, cache_age_ms) = state.functions.list_all_entries_cached();
    let mut items = Vec::new();
    for entry in entries {
        push_internal_entry_json(&entry, &mut items);
    }
    let mut obj = JsonObject::new();
    obj.insert("functions".into(), JsonValue::Array(items));
    attach_cache_age(
        HttpResponse::json(200, "OK", &JsonValue::Object(obj)),
        cache_age_ms,
    )
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
enum PendingSlotOutcome {
    Created { job_id: JobId, is_ready: bool },
    SkipSlot,
}

fn spawn_one_replica_slot(
    state: &ApiState,
    pool: &FunctionPoolRecord,
    slot_seed: RequestId,
    pool_gen: u64,
    revision: u64,
    slot: u64,
    spec_digest: Digest,
) -> Result<PendingSlotOutcome, HttpResponse> {
    let auth = if pool.tenant_id == OPERATOR_TENANT_ID {
        AuthIdentity::Admin
    } else {
        AuthIdentity::Tenant(pool.tenant_id)
    };
    let now_ms = now_unix_ms();
    let request_id = compute_replica_request_id(
        slot_seed,
        pool_gen,
        pool.tenant_id,
        &pool.name,
        revision,
        slot,
    );
    let job_req = build_function_replica_create(pool, spec_digest, request_id, now_ms);
    let res = match submit_routed_create(
        state,
        auth,
        job_req,
        now_ms,
        true,
        None,
        spec_digest,
        |_, _, _, _, _| Ok(()),
    ) {
        Ok(res) => res,
        Err(RoutedCreateError::RequestExpired(_)) => return Ok(PendingSlotOutcome::SkipSlot),
        Err(RoutedCreateError::ResumeMissingManifest(resp) | RoutedCreateError::Response(resp)) => {
            return Err(resp);
        }
    };
    if res
        .verified_dedup_status
        .as_ref()
        .is_some_and(|st| !st.found || st.state == JobState::Exited)
    {
        return Ok(PendingSlotOutcome::SkipSlot);
    }
    let is_ready = res
        .verified_dedup_status
        .is_some_and(|st| st.ready || st.state == JobState::Running);
    Ok(PendingSlotOutcome::Created {
        job_id: res.outcome.job_id,
        is_ready,
    })
}

/// Terminate one replica job idempotently. Returns `Ok(true)` if the job is already exited
/// (or absent from the log) and can be pruned, `Ok(false)` if termination was delivered and
/// the job is still draining, or `Err(HttpResponse)` on a transient/placement failure.
fn terminate_one_replica(
    state: &ApiState,
    job_id: JobId,
    auth: AuthIdentity,
) -> Result<bool, HttpResponse> {
    let status = state
        .backend
        .query_job(job_id)
        .map_err(|err| backend_unavailable_response(&err, true))?;
    if !status.found || status.state == JobState::Exited {
        return Ok(true);
    }
    match execute_terminate(job_id, DEFAULT_TERMINATE_GRACE_MS, auth, state, None) {
        Ok(success) => {
            let exited_now = matches!(success.status, TerminateStatus::AlreadyExited)
                || state
                    .backend
                    .query_job(job_id)
                    .is_ok_and(|q| !q.found || q.state == JobState::Exited);
            Ok(exited_now)
        }
        Err(TerminateOpError::NotFound) => Ok(true),
        Err(err) => Err(terminate_error_response(err, job_id, true)),
    }
}

type LiveReplica = (TrackedReplica, Option<bool>);

fn query_live_replicas(
    state: &ApiState,
    replicas: &[TrackedReplica],
) -> Result<(Vec<LiveReplica>, Vec<JobId>), HttpResponse> {
    let mut live = Vec::with_capacity(replicas.len());
    let mut exited = Vec::new();
    for &rep in replicas {
        let status = state
            .backend
            .query_job(rep.job_id)
            .map_err(|err| backend_unavailable_response(&err, true))?;
        if !status.found || status.state == JobState::Exited {
            exited.push(rep.job_id);
            continue;
        }
        let is_ready = status.ready || status.state == JobState::Running;
        live.push((rep, Some(is_ready)));
    }
    Ok((live, exited))
}

fn terminate_stopping_replicas_in_rev(
    state: &ApiState,
    rev_mut: &mut StoredRevision,
    auth: AuthIdentity,
) -> Option<HttpResponse> {
    let mut idx = rev_mut.replicas.len();
    while idx > 0 {
        idx -= 1;
        let rep = rev_mut.replicas[idx];
        if !rep.stopping || rep.terminate_delivered {
            continue;
        }
        match terminate_one_replica(state, rep.job_id, auth) {
            Ok(true) => {
                rev_mut.replicas.remove(idx);
            }
            Ok(false) => {
                rev_mut.replicas[idx].terminate_delivered = true;
            }
            Err(resp) => return Some(resp),
        }
    }
    None
}

enum StepCas {
    Ok(Option<Vec<u8>>),
    Mismatch(Option<Box<LoadedEntry>>),
}

fn try_cas_step(
    state: &ApiState,
    tenant_id: TenantId,
    name: &str,
    expected_raw: &[u8],
    new_value: Option<&FunctionPoolEntry>,
) -> Result<StepCas, HttpResponse> {
    match state
        .functions
        .cas_entry(tenant_id, name, Some(expected_raw), new_value)
    {
        Ok(new_raw) => Ok(StepCas::Ok(new_raw)),
        Err(CasEntryError::CasMismatch { current }) => Ok(StepCas::Mismatch(current)),
        Err(CasEntryError::Unavailable(msg)) => Err(store_unavailable_response(&msg)),
        Err(CasEntryError::Encode(msg)) => Err(internal_error_response(&msg)),
    }
}

enum HandlerStep {
    Done(HttpResponse),
    RetryCas,
    Continue,
}

fn run_handler_cas_loop<F>(
    state: &ApiState,
    tenant_id: TenantId,
    name: &str,
    conflict_msg: &str,
    mut step: F,
) -> HttpResponse
where
    F: FnMut(LoadedEntry) -> Result<HandlerStep, HttpResponse>,
{
    let mut cas_conflicts = 0usize;
    loop {
        let loaded = match resolve_intents(state, tenant_id, name) {
            Ok(Some(l)) => l,
            Ok(None) => return not_found("function pool not found"),
            Err(resp) => return resp,
        };
        match step(loaded) {
            Ok(HandlerStep::Done(resp)) => return resp,
            Ok(HandlerStep::Continue) => {}
            Ok(HandlerStep::RetryCas) => {
                cas_conflicts += 1;
                if cas_conflicts > MAX_FUNCTION_CAS_RETRIES {
                    return store_conflict_response(conflict_msg);
                }
            }
            Err(resp) => return resp,
        }
    }
}

fn is_created_job_wanted(
    orig_entry: &FunctionPoolEntry,
    fresh: Option<&FunctionPoolEntry>,
    rev: u64,
    slot: u64,
    job_id: JobId,
) -> bool {
    fresh.is_some_and(|fresh| {
        fresh.slot_seed == orig_entry.slot_seed
            && fresh.generation == orig_entry.generation
            && fresh.revisions.get(&rev).is_some_and(|fresh_rev| {
                fresh_rev.replicas.iter().any(|r| r.job_id == job_id)
                    || fresh_rev.pending_slots.contains(&slot)
            })
    })
}

/// Stop jobs created for pending slots by a process whose compare-and-set lost, whenever the
/// re-read entry neither tracks the job nor still lists its slot as pending (or the pool/revision
/// was replaced or removed). Used only to stop orphans, never to attach; slot numbers are never
/// reused, so an unwanted job cannot become wanted later.
///
/// When `terminate_one_replica` returns `Err`, records the job on its revision as
/// `TrackedReplica { job_id, stopping: true, terminate_delivered: false }` by compare-and-set
/// against `fresh` (retrying on CAS mismatch up to `MAX_FUNCTION_CAS_RETRIES`) so `resolve_intents`
/// and the background poll finish the stop. When there is nowhere to record it (entry gone,
/// different Function, retired revision, or replica list at `MAX_ENCODED_REPLICAS_PER_REVISION`),
/// retries the terminate once more and returns.
fn cleanup_unwanted_created_jobs(
    state: &ApiState,
    orig_entry: &FunctionPoolEntry,
    mut fresh: Option<LoadedEntry>,
    created_jobs: &[(u64, u64, JobId)],
) -> Result<Option<LoadedEntry>, HttpResponse> {
    if created_jobs.is_empty() {
        return Ok(fresh);
    }
    let tenant_id = orig_entry.current.tenant_id;
    let name = &orig_entry.current.name;
    let mut first_recorded_err: Option<HttpResponse> = None;

    for &(rev, slot, job_id) in created_jobs {
        let mut cas_conflicts = 0usize;
        loop {
            if is_created_job_wanted(
                orig_entry,
                fresh.as_ref().map(|l| &l.entry),
                rev,
                slot,
                job_id,
            ) {
                break;
            }
            let term_err = match terminate_one_replica(state, job_id, AuthIdentity::Admin) {
                Ok(_) => break,
                Err(resp) => resp,
            };

            let record_candidate = fresh.as_ref().and_then(|loaded| {
                let entry = &loaded.entry;
                if entry.slot_seed != orig_entry.slot_seed
                    || entry.generation != orig_entry.generation
                {
                    return None;
                }
                let stored_rev = entry.revisions.get(&rev)?;
                if stored_rev.replicas.iter().any(|r| r.job_id == job_id)
                    || stored_rev.pending_slots.contains(&slot)
                    || stored_rev.replicas.len() >= MAX_ENCODED_REPLICAS_PER_REVISION
                {
                    return None;
                }
                let mut next = entry.clone();
                next.revisions.get_mut(&rev)?.replicas.push(TrackedReplica {
                    job_id,
                    stopping: true,
                    terminate_delivered: false,
                });
                Some((loaded.raw.as_slice(), next))
            });

            let Some((expected_raw, candidate)) = record_candidate else {
                // Nowhere to record the stop (entry deleted/recreated, revision retired, or
                // replica list full): try the terminate once more and return.
                let _ = terminate_one_replica(state, job_id, AuthIdentity::Admin);
                break;
            };

            match state
                .functions
                .cas_entry(tenant_id, name, Some(expected_raw), Some(&candidate))
            {
                Ok(Some(new_raw)) => {
                    fresh = Some(LoadedEntry {
                        entry: candidate,
                        raw: new_raw,
                    });
                    if first_recorded_err.is_none() {
                        first_recorded_err = Some(term_err);
                    }
                    break;
                }
                Ok(None) => unreachable!(),
                Err(CasEntryError::CasMismatch { current }) => {
                    fresh = current.map(|b| *b);
                    cas_conflicts += 1;
                    if cas_conflicts > MAX_FUNCTION_CAS_RETRIES {
                        break;
                    }
                }
                Err(CasEntryError::Unavailable(_) | CasEntryError::Encode(_)) => {
                    let _ = terminate_one_replica(state, job_id, AuthIdentity::Admin);
                    break;
                }
            }
        }
    }

    match first_recorded_err {
        Some(err_resp) => Err(err_resp),
        None => Ok(fresh),
    }
}

/// Resolve any durable start (`pending_slots`) or undelivered stop
/// (`stopping && !terminate_delivered`) intents recorded in the entry for `(tenant_id, name)`.
///
/// Resolving a pending slot never stops anything: an existing or newly created job is attached
/// as a non-stopping tracked replica, `SkipSlot` drops the slot, and an error leaves that slot
/// and the rest pending. Only replicas already marked `stopping && !terminate_delivered` in the
/// stored entry are terminated. Safe to run concurrently from multiple API processes: every
/// effect is idempotent, one compare-and-set wins, and any loser stops jobs it created that the
/// re-read entry neither tracks nor keeps pending.
fn resolve_intents(
    state: &ApiState,
    tenant_id: TenantId,
    name: &str,
) -> Result<Option<LoadedEntry>, HttpResponse> {
    let mut current = state
        .functions
        .load_entry_fresh(tenant_id, name)
        .map_err(map_store_error)?;
    let mut cas_conflicts = 0usize;

    loop {
        let Some(loaded) = current else {
            return Ok(None);
        };
        if !loaded.entry.has_unresolved_intents() {
            return Ok(Some(loaded));
        }

        let entry = &loaded.entry;
        let mut candidate = entry.clone();
        let mut created_jobs: Vec<(u64, u64, JobId)> = Vec::new();
        let mut step_err: Option<HttpResponse> = None;

        // 1. Resolve pending_slots across all retained revisions (attach only, never stop).
        for (&rev_num, stored_rev) in &entry.revisions {
            if stored_rev.pending_slots.is_empty() {
                continue;
            }
            let spec_digest = match resolve_revision_spec_digest(&stored_rev.meta) {
                Ok(d) => d,
                Err(resp) => {
                    step_err = Some(resp);
                    break;
                }
            };
            let (live, _exited) = match query_live_replicas(state, &stored_rev.replicas) {
                Ok(res) => res,
                Err(resp) => {
                    step_err = Some(resp);
                    break;
                }
            };
            let mut next_replicas: Vec<TrackedReplica> = live.iter().map(|(r, _)| *r).collect();
            let mut remaining_pending = Vec::new();

            for (idx, &slot) in stored_rev.pending_slots.iter().enumerate() {
                match spawn_one_replica_slot(
                    state,
                    &entry.current,
                    entry.slot_seed,
                    entry.generation,
                    rev_num,
                    slot,
                    spec_digest,
                ) {
                    Ok(PendingSlotOutcome::SkipSlot) => {}
                    Ok(PendingSlotOutcome::Created { job_id, .. }) => {
                        created_jobs.push((rev_num, slot, job_id));
                        if !next_replicas.iter().any(|r| r.job_id == job_id) {
                            next_replicas.push(TrackedReplica {
                                job_id,
                                stopping: false,
                                terminate_delivered: false,
                            });
                        }
                    }
                    Err(resp) => {
                        remaining_pending.extend_from_slice(&stored_rev.pending_slots[idx..]);
                        step_err = Some(resp);
                        break;
                    }
                }
            }

            if let Some(rev_mut) = candidate.revisions.get_mut(&rev_num) {
                rev_mut.replicas = next_replicas;
                rev_mut.pending_slots = remaining_pending;
            }
            if step_err.is_some() {
                break;
            }
        }

        // 2. Terminate only replicas the stored entry already marks `stopping && !terminate_delivered`.
        if step_err.is_none() {
            for rev_mut in candidate.revisions.values_mut() {
                if let Some(err_resp) =
                    terminate_stopping_replicas_in_rev(state, rev_mut, AuthIdentity::Admin)
                {
                    step_err = Some(err_resp);
                    break;
                }
            }
        }

        if let Some(err_resp) = step_err {
            if candidate != *entry
                && let Err(CasEntryError::CasMismatch { current: fresh }) = state
                    .functions
                    .cas_entry(tenant_id, name, Some(&loaded.raw), Some(&candidate))
            {
                let _ =
                    cleanup_unwanted_created_jobs(state, entry, fresh.map(|b| *b), &created_jobs);
            }
            return Err(err_resp);
        }

        // 3. Commit the resolved state with one compare-and-set.
        match state
            .functions
            .cas_entry(tenant_id, name, Some(&loaded.raw), Some(&candidate))
        {
            Ok(Some(new_raw)) => {
                return Ok(Some(LoadedEntry {
                    entry: candidate,
                    raw: new_raw,
                }));
            }
            Ok(None) => unreachable!(),
            Err(CasEntryError::CasMismatch { current: next }) => {
                let next =
                    cleanup_unwanted_created_jobs(state, entry, next.map(|b| *b), &created_jobs)?;
                cas_conflicts += 1;
                if cas_conflicts > MAX_FUNCTION_CAS_RETRIES {
                    return Err(store_conflict_response(
                        "exhausted compare-and-set retries resolving function intents",
                    ));
                }
                current = next;
            }
            Err(CasEntryError::Unavailable(msg)) => {
                return Err(store_unavailable_response(&msg));
            }
            Err(CasEntryError::Encode(msg)) => {
                return Err(internal_error_response(&msg));
            }
        }
    }
}

struct SpawnBatchResult {
    drop_from_pending: Vec<u64>,
    created: Vec<(u64, JobId, bool)>,
    skipped: u32,
    error: Option<HttpResponse>,
}

fn spawn_slots_step_b(
    state: &ApiState,
    entry: &FunctionPoolEntry,
    revision: u64,
    slots: &[u64],
    spec_digest: Digest,
    prior_skipped: u32,
) -> SpawnBatchResult {
    let mut drop_from_pending = Vec::with_capacity(slots.len());
    let mut created = Vec::with_capacity(slots.len());
    let mut skipped = 0u32;
    let mut error = None;

    for (idx, &slot) in slots.iter().enumerate() {
        match spawn_one_replica_slot(
            state,
            &entry.current,
            entry.slot_seed,
            entry.generation,
            revision,
            slot,
            spec_digest,
        ) {
            Ok(PendingSlotOutcome::Created { job_id, is_ready }) => {
                drop_from_pending.push(slot);
                created.push((slot, job_id, is_ready));
            }
            Ok(PendingSlotOutcome::SkipSlot) => {
                drop_from_pending.push(slot);
                skipped = skipped.saturating_add(1);
                if prior_skipped.saturating_add(skipped) > MAX_REPLICA_SLOT_SKIPS {
                    drop_from_pending.extend_from_slice(&slots[idx + 1..]);
                    break;
                }
            }
            Err(resp) => {
                if resp.status < 500 {
                    // Definite pre-append refusal (e.g. 403 quota/rate limit): neither this slot
                    // nor any later slot reached the log, so drop them from pending_slots.
                    drop_from_pending.extend_from_slice(&slots[idx..]);
                } else {
                    // Ambiguous 5xx: keep `slot` in pending_slots so the next process recovers
                    // any committed job; drop only the unattempted tail.
                    drop_from_pending.extend_from_slice(&slots[idx + 1..]);
                }
                error = Some(resp);
                break;
            }
        }
    }

    SpawnBatchResult {
        drop_from_pending,
        created,
        skipped,
        error,
    }
}

fn apply_spawn_batch_to_revision(rev: &mut StoredRevision, batch: &SpawnBatchResult) {
    rev.pending_slots
        .retain(|s| !batch.drop_from_pending.contains(s));
    for &(_, job_id, _) in &batch.created {
        if !rev.replicas.iter().any(|r| r.job_id == job_id) {
            rev.replicas.push(TrackedReplica {
                job_id,
                stopping: false,
                terminate_delivered: false,
            });
        }
    }
}

struct SpawnCommitOutcome {
    entry: FunctionPoolEntry,
    created: Vec<(JobId, bool)>,
    finished: bool,
}

/// Shared three-step replica start sequence for `scale` and `rollback`:
/// (a) CAS `pending_slots` intent, `desired_replicas`, and `next_replica_slot`,
/// (b) idempotent log creates,
/// (c) CAS cleared `pending_slots` + tracked jobs (and optional final transition).
/// Returns `Ok(None)` when either CAS loses so the caller retries from `resolve_intents`;
/// on a lost Step (c) CAS, any created job that is neither tracked nor still pending in the
/// re-read entry is stopped before returning.
#[allow(clippy::too_many_arguments)]
fn reserve_and_spawn_slots<F>(
    state: &ApiState,
    tenant_id: TenantId,
    name: &str,
    revision: u64,
    loaded: &LoadedEntry,
    live_replicas: Vec<TrackedReplica>,
    new_desired: u32,
    restore_desired_on_error: bool,
    needed: usize,
    spec_digest: Digest,
    skipped_slots: &mut u32,
    finalize: F,
) -> Result<Option<SpawnCommitOutcome>, HttpResponse>
where
    F: FnOnce(&FunctionPoolEntry, u32) -> Result<Option<FunctionPoolEntry>, HttpResponse>,
{
    let Some(stored_rev) = loaded.entry.revisions.get(&revision) else {
        return Err(not_found("function revision not found"));
    };
    let orig_desired = stored_rev.desired_replicas;
    let start_slot = stored_rev.next_replica_slot;
    let Some(end_slot) = start_slot.checked_add(needed as u64) else {
        return Err(bad_request("replica slot counter overflow"));
    };
    if stored_rev.pending_slots.len().saturating_add(needed) > MAX_ENCODED_REPLICAS_PER_REVISION {
        return Err(bad_request("pending replica slot limit exceeded"));
    }
    let slots: Vec<u64> = (start_slot..end_slot).collect();

    // Step (a): persist start intent and target desired_replicas before calling the log.
    let mut intent_entry = loaded.entry.clone();
    if let Some(rev_mut) = intent_entry.revisions.get_mut(&revision) {
        rev_mut.replicas = live_replicas;
        rev_mut.desired_replicas = new_desired;
        rev_mut.pending_slots.extend_from_slice(&slots);
        rev_mut.next_replica_slot = end_slot;
    }
    let StepCas::Ok(Some(intent_raw)) =
        try_cas_step(state, tenant_id, name, &loaded.raw, Some(&intent_entry))?
    else {
        return Ok(None);
    };

    // Step (b): execute idempotent log creates for the reserved slots.
    let batch = spawn_slots_step_b(
        state,
        &intent_entry,
        revision,
        &slots,
        spec_digest,
        *skipped_slots,
    );
    *skipped_slots = skipped_slots.saturating_add(batch.skipped);

    // Step (c): clear resolved slots and record created jobs.
    let mut done_entry = intent_entry.clone();
    if let Some(rev_mut) = done_entry.revisions.get_mut(&revision) {
        apply_spawn_batch_to_revision(rev_mut, &batch);
    }
    if let Some(err_resp) = batch.error {
        if restore_desired_on_error
            && let Some(rev_mut) = done_entry.revisions.get_mut(&revision)
            && rev_mut.pending_slots.is_empty()
        {
            rev_mut.desired_replicas = orig_desired;
        }
        if done_entry != intent_entry
            && let Err(CasEntryError::CasMismatch { current: fresh }) =
                state
                    .functions
                    .cas_entry(tenant_id, name, Some(&intent_raw), Some(&done_entry))
        {
            let created_jobs: Vec<(u64, u64, JobId)> = batch
                .created
                .iter()
                .map(|&(slot, job_id, _)| (revision, slot, job_id))
                .collect();
            let _ = cleanup_unwanted_created_jobs(
                state,
                &intent_entry,
                fresh.map(|b| *b),
                &created_jobs,
            );
        }
        return Err(err_resp);
    }

    let active_after = done_entry.revisions.get(&revision).map_or(0, |r| {
        r.replicas.iter().filter(|x| !x.stopping).count() as u32
    });
    let (mut final_entry, finished) = if *skipped_slots <= MAX_REPLICA_SLOT_SKIPS {
        match finalize(&done_entry, active_after)? {
            Some(e) => (e, true),
            None => (done_entry, false),
        }
    } else {
        (done_entry, false)
    };
    if !finished
        && restore_desired_on_error
        && batch.created.is_empty()
        && let Some(rev_mut) = final_entry.revisions.get_mut(&revision)
        && rev_mut.pending_slots.is_empty()
    {
        rev_mut.desired_replicas = orig_desired;
    }

    if let StepCas::Mismatch(fresh) =
        try_cas_step(state, tenant_id, name, &intent_raw, Some(&final_entry))?
    {
        let created_jobs: Vec<(u64, u64, JobId)> = batch
            .created
            .iter()
            .map(|&(slot, job_id, _)| (revision, slot, job_id))
            .collect();
        cleanup_unwanted_created_jobs(state, &intent_entry, fresh.map(|b| *b), &created_jobs)?;
        return Ok(None);
    }
    if *skipped_slots > MAX_REPLICA_SLOT_SKIPS {
        return Err(HttpResponse::error(
            true,
            503,
            "Service Unavailable",
            "replica_spawn_exhausted",
            "exceeded replica creation attempt limit after skipped slots",
        )
        .with_header("Retry-After", "1"));
    }
    Ok(Some(SpawnCommitOutcome {
        entry: final_entry,
        created: batch
            .created
            .into_iter()
            .map(|(_, job_id, is_ready)| (job_id, is_ready))
            .collect(),
        finished,
    }))
}

/// Bound a stored wall-clock hold deadline to at most `now_ms + hold_ms` so a clock stepped
/// backwards cannot extend an admission hold beyond the configured duration.
fn effective_admission_hold_until(stored_until: u64, now_ms: u64, hold_ms: u64) -> u64 {
    stored_until.min(now_ms.saturating_add(hold_ms))
}

/// Admin-only `POST /v1/internal/functions/scale` handler for `rvisor-infra-autoscaler`.
///
/// Caller has already been verified as `AuthIdentity::Admin` by
/// `internal_ingress::dispatch_internal_admin`.
pub(crate) fn handle_internal_scale_function(req: &HttpRequest, state: &ApiState) -> HttpResponse {
    if req.method != "POST" {
        return HttpResponse::error(
            true,
            405,
            "Method Not Allowed",
            "method_not_allowed",
            "use POST",
        )
        .with_header("Allow", "POST");
    }

    let obj = match parse_json_body_object(req) {
        Ok(o) => o,
        Err(msg) => return bad_request(&msg),
    };

    let Some(tenant_id) = obj.get("tenant_id").and_then(JsonValue::as_u64) else {
        return bad_request("`tenant_id` is required and must be a non-negative integer");
    };
    let Some(name) = obj
        .get("name")
        .and_then(JsonValue::as_str)
        .filter(|s| !s.is_empty())
    else {
        return bad_request("`name` is required and must be a non-empty string");
    };
    let Some(revision) = obj.get("revision").and_then(JsonValue::as_u64) else {
        return bad_request("`revision` is required and must be >= 1");
    };
    if revision == 0 {
        return bad_request("`revision` must be >= 1");
    }
    let desired_replicas = match obj.get("desired_replicas") {
        Some(v) => match parse_json_u32(v, "desired_replicas") {
            Ok(n) => n,
            Err(msg) => return bad_request(&msg),
        },
        None => return bad_request("`desired_replicas` is required"),
    };
    let sample = match parse_queue_sample(&obj) {
        Ok(s) => s,
        Err(msg) => return bad_request(&msg),
    };

    let lock = state.functions.lock_function(tenant_id, name);
    let _op_guard = lock.lock().unwrap_or_else(|e| e.into_inner());

    let mut skipped_slots: u32 = 0;

    run_handler_cas_loop(
        state,
        tenant_id,
        name,
        "exhausted compare-and-set retries scaling function",
        |loaded| {
            let entry = &loaded.entry;
            let Some(stored_rev) = entry.revisions.get(&revision) else {
                return Err(not_found("function revision not found"));
            };

            let pool = &entry.current;
            let min_bound = if pool.revision == revision {
                pool.min_replicas
            } else {
                0
            };
            let base_desired = desired_replicas.clamp(min_bound, pool.max_replicas);
            let now_ms = state.now_unix_ms();
            let hold_ms = u64::try_from(state.admission_hold.as_millis()).unwrap_or(u64::MAX);
            let effective_hold_until = effective_admission_hold_until(
                stored_rev.admission_hold_until_unix_ms,
                now_ms,
                hold_ms,
            );
            let needs_hold_clamp = effective_hold_until < stored_rev.admission_hold_until_unix_ms;
            let admission_held = pool.revision == revision
                && now_ms < effective_hold_until
                && base_desired < 1
                && pool.max_replicas >= 1;
            let clamped_desired = if admission_held { 1 } else { base_desired };

            let (mut live, exited) = query_live_replicas(state, &stored_rev.replicas)?;
            let active_count = live.iter().filter(|(r, _)| !r.stopping).count() as u32;

            if active_count == clamped_desired {
                if !exited.is_empty()
                    || stored_rev.desired_replicas != clamped_desired
                    || needs_hold_clamp
                {
                    let mut candidate = entry.clone();
                    if let Some(rev_mut) = candidate.revisions.get_mut(&revision) {
                        rev_mut.replicas = live.iter().map(|(r, _)| *r).collect();
                        rev_mut.desired_replicas = clamped_desired;
                        if needs_hold_clamp {
                            rev_mut.admission_hold_until_unix_ms = effective_hold_until;
                        }
                    }
                    if matches!(
                        try_cas_step(state, tenant_id, name, &loaded.raw, Some(&candidate))?,
                        StepCas::Mismatch(_)
                    ) {
                        return Ok(HandlerStep::RetryCas);
                    }
                }
                state.functions.set_last_sample(
                    tenant_id,
                    name,
                    revision,
                    sample,
                    state.now_unix_ms(),
                );
                return Ok(HandlerStep::Done(scale_ok_response(
                    revision,
                    clamped_desired,
                    &live,
                    admission_held,
                )));
            }

            if clamped_desired > active_count {
                let spec_digest = resolve_revision_spec_digest(&stored_rev.meta)?;
                let needed = (clamped_desired - active_count) as usize;
                let Some(outcome) = reserve_and_spawn_slots(
                    state,
                    tenant_id,
                    name,
                    revision,
                    &loaded,
                    live.iter().map(|(r, _)| *r).collect(),
                    clamped_desired,
                    false,
                    needed,
                    spec_digest,
                    &mut skipped_slots,
                    |done_entry, _| {
                        if needs_hold_clamp {
                            let mut clamped = done_entry.clone();
                            if let Some(rev_mut) = clamped.revisions.get_mut(&revision) {
                                rev_mut.admission_hold_until_unix_ms = rev_mut
                                    .admission_hold_until_unix_ms
                                    .min(effective_hold_until);
                            }
                            Ok(Some(clamped))
                        } else {
                            Ok(None)
                        }
                    },
                )?
                else {
                    return Ok(HandlerStep::RetryCas);
                };
                for (job_id, is_ready) in outcome.created {
                    if !live.iter().any(|(r, _)| r.job_id == job_id) {
                        live.push((
                            TrackedReplica {
                                job_id,
                                stopping: false,
                                terminate_delivered: false,
                            },
                            Some(is_ready),
                        ));
                    }
                }
                let active_after = live.iter().filter(|(r, _)| !r.stopping).count() as u32;
                if active_after == clamped_desired {
                    state.functions.set_last_sample(
                        tenant_id,
                        name,
                        revision,
                        sample,
                        state.now_unix_ms(),
                    );
                    return Ok(HandlerStep::Done(scale_ok_response(
                        revision,
                        clamped_desired,
                        &live,
                        admission_held,
                    )));
                }
                Ok(HandlerStep::Continue)
            } else {
                // Scale down: mark the newest `drop_count` non-stopping replicas as `stopping`.
                let drop_count = (active_count - clamped_desired) as usize;
                let ready_by_id: BTreeMap<JobId, Option<bool>> =
                    live.iter().map(|(r, rdy)| (r.job_id, *rdy)).collect();
                let mut intent_entry = entry.clone();
                if let Some(rev_mut) = intent_entry.revisions.get_mut(&revision) {
                    rev_mut.replicas = live.iter().map(|(r, _)| *r).collect();
                    rev_mut.desired_replicas = clamped_desired;
                    if needs_hold_clamp {
                        rev_mut.admission_hold_until_unix_ms = effective_hold_until;
                    }
                    let mut remaining = drop_count;
                    for rep in rev_mut.replicas.iter_mut().rev() {
                        if !rep.stopping && remaining > 0 {
                            rep.stopping = true;
                            rep.terminate_delivered = false;
                            remaining -= 1;
                        }
                    }
                }
                let StepCas::Ok(Some(intent_raw)) =
                    try_cas_step(state, tenant_id, name, &loaded.raw, Some(&intent_entry))?
                else {
                    return Ok(HandlerStep::RetryCas);
                };

                // Step (b) & (c): execute idempotent terminates newest-first and commit progress.
                let mut done_entry = intent_entry.clone();
                if let Some(rev_mut) = done_entry.revisions.get_mut(&revision)
                    && let Some(err_resp) =
                        terminate_stopping_replicas_in_rev(state, rev_mut, AuthIdentity::Admin)
                {
                    if done_entry != intent_entry {
                        let _ = state.functions.cas_entry(
                            tenant_id,
                            name,
                            Some(&intent_raw),
                            Some(&done_entry),
                        );
                    }
                    return Err(err_resp);
                }
                if matches!(
                    try_cas_step(state, tenant_id, name, &intent_raw, Some(&done_entry))?,
                    StepCas::Mismatch(_)
                ) {
                    return Ok(HandlerStep::RetryCas);
                }
                let final_live: Vec<LiveReplica> = done_entry
                    .revisions
                    .get(&revision)
                    .map(|rev| {
                        rev.replicas
                            .iter()
                            .map(|&r| (r, ready_by_id.get(&r.job_id).copied().flatten()))
                            .collect()
                    })
                    .unwrap_or_default();
                state.functions.set_last_sample(
                    tenant_id,
                    name,
                    revision,
                    sample,
                    state.now_unix_ms(),
                );
                Ok(HandlerStep::Done(scale_ok_response(
                    revision,
                    clamped_desired,
                    &final_live,
                    admission_held,
                )))
            }
        },
    )
}

fn scale_ok_response(
    revision: u64,
    clamped_desired: u32,
    live: &[LiveReplica],
    admission_held: bool,
) -> HttpResponse {
    let (starting, ready, stopping) = count_replica_states(live);
    let mut resp = JsonObject::new();
    resp.insert("revision".into(), JsonValue::from(revision));
    resp.insert("desired".into(), JsonValue::from(clamped_desired));
    resp.insert("starting".into(), JsonValue::from(starting));
    resp.insert("ready".into(), JsonValue::from(ready));
    resp.insert("stopping".into(), JsonValue::from(stopping));
    resp.insert("admission_held".into(), JsonValue::from(admission_held));
    HttpResponse::json(200, "OK", &JsonValue::Object(resp))
}

/// `POST /v1/functions/<name>/admissions`: admit `count` inputs against the current revision,
/// enforcing `max_queued` backpressure when a fresh autoscaler queue sample is present (when no
/// sample newer than `admission_sample_stale` exists, nothing is refused on depth because the API
/// has no data client and will not guess), starting a first replica directly when cold, and
/// refreshing the per-revision admission hold.
#[cfg(test)]
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
enum FastAdmissionHookPoint {
    BeforeFastReject,
    BeforeWarmRevalidate,
}

#[cfg(test)]
type FastAdmissionHook = Box<dyn FnMut(FastAdmissionHookPoint)>;

#[cfg(test)]
thread_local! {
    static FAST_ADMISSION_HOOK: std::cell::RefCell<Option<FastAdmissionHook>> =
        std::cell::RefCell::new(None);
}

#[cfg(test)]
fn run_fast_admission_hook(point: FastAdmissionHookPoint) {
    let hook = FAST_ADMISSION_HOOK.with(|slot| slot.borrow_mut().take());
    if let Some(mut hook) = hook {
        hook(point);
        FAST_ADMISSION_HOOK.with(|slot| {
            if slot.borrow().is_none() {
                *slot.borrow_mut() = Some(hook);
            }
        });
    }
}

fn handle_admit_function(
    req: &HttpRequest,
    auth: AuthIdentity,
    state: &ApiState,
    name: &str,
) -> HttpResponse {
    let tenant_id = match resolve_target_tenant(req, auth) {
        Ok(tid) => tid,
        Err(resp) => return resp,
    };

    let obj = match parse_json_body_object(req) {
        Ok(o) => o,
        Err(msg) => return bad_request(&msg),
    };
    for key in obj.keys() {
        if key != "count" {
            return bad_request(&format!("unknown field `{key}`"));
        }
    }
    let Some(count) = obj.get("count").and_then(JsonValue::as_u64) else {
        return bad_request("`count` is required and must be a positive integer");
    };
    if count == 0 || count > MAX_ADMISSION_COUNT {
        return bad_request(&format!("`count` must be in 1..={MAX_ADMISSION_COUNT}"));
    }

    let hold_ms = u64::try_from(state.admission_hold.as_millis()).unwrap_or(u64::MAX);
    let refresh_step_ms = hold_ms / ADMISSION_HOLD_REFRESH_DIVISOR;
    let stale_ms = u64::try_from(state.admission_sample_stale.as_millis()).unwrap_or(u64::MAX);

    // Lock-free fast path for `429 queue_full` and warm no-write admissions:
    // load the entry, check `max_queued`, and if warm with no exited replicas and no hold
    // refresh needed (> hold / 4), re-validate against this process's cache and answer
    // without taking `_op_guard` or writing the store.
    'fast_path: {
        let loaded = match state.functions.load_entry_fresh(tenant_id, name) {
            Ok(Some(l)) => l,
            Ok(None) => return not_found("function pool not found"),
            Err(err) => return map_store_error(err),
        };
        let entry = &loaded.entry;
        let revision = entry.current.revision;
        let Some(stored_rev) = entry.revisions.get(&revision) else {
            return not_found("function revision not found");
        };
        let pool = &entry.current;
        let now_ms = state.now_unix_ms();

        if let Some(max_queued) = pool.max_queued
            && let Some(queued) = state
                .functions
                .fresh_estimated_queued(tenant_id, name, revision, now_ms, stale_ms)
            && queued.saturating_add(count) > max_queued
        {
            #[cfg(test)]
            run_fast_admission_hook(FastAdmissionHookPoint::BeforeFastReject);
            if state.functions.try_record_fast_rejected(
                tenant_id,
                name,
                entry.generation,
                entry.slot_seed,
                revision,
                count,
            ) {
                return queue_full_response(queued, max_queued, count);
            }
            break 'fast_path;
        }

        let desired_hold = now_ms.saturating_add(hold_ms);
        let effective_stored_hold = effective_admission_hold_until(
            stored_rev.admission_hold_until_unix_ms,
            now_ms,
            hold_ms,
        );
        let hold_needs_clamp = effective_stored_hold < stored_rev.admission_hold_until_unix_ms;
        let hold_needs_refresh =
            hold_ms > 0 && desired_hold.saturating_sub(effective_stored_hold) > refresh_step_ms;
        let hold_needs_write = hold_needs_clamp || hold_needs_refresh;

        if !entry.has_unresolved_intents() && !hold_needs_write && !stored_rev.replicas.is_empty() {
            let (live, exited) = match query_live_replicas(state, &stored_rev.replicas) {
                Ok(res) => res,
                Err(resp) => return resp,
            };
            let (starting, ready, _stopping) = count_replica_states(&live);
            if starting.saturating_add(ready) > 0 && exited.is_empty() {
                let counted_replicas: Vec<JobId> = live
                    .iter()
                    .filter(|(rep, _)| !rep.stopping)
                    .map(|(rep, _)| rep.job_id)
                    .collect();
                #[cfg(test)]
                run_fast_admission_hook(FastAdmissionHookPoint::BeforeWarmRevalidate);
                match state.functions.try_record_warm_admission(
                    tenant_id,
                    name,
                    entry.generation,
                    entry.slot_seed,
                    revision,
                    &counted_replicas,
                    pool.max_queued,
                    count,
                    now_ms,
                    stale_ms,
                ) {
                    WarmAdmissionOutcome::Admitted => {
                        return admit_ok_response(
                            revision,
                            stored_rev.meta.queue_object_id,
                            ready,
                            starting,
                            state.admission_valid_ms,
                        );
                    }
                    WarmAdmissionOutcome::QueueFull(queued) => {
                        return queue_full_response(queued, pool.max_queued.unwrap_or(0), count);
                    }
                    WarmAdmissionOutcome::Stale => {}
                }
            }
        }
    }

    let lock = state.functions.lock_function(tenant_id, name);
    let _op_guard = lock.lock().unwrap_or_else(|e| e.into_inner());

    let mut skipped_slots: u32 = 0;

    run_handler_cas_loop(
        state,
        tenant_id,
        name,
        "exhausted compare-and-set retries admitting function work",
        |loaded| {
            let entry = &loaded.entry;
            let revision = entry.current.revision;
            let Some(stored_rev) = entry.revisions.get(&revision) else {
                return Err(not_found("function revision not found"));
            };
            let pool = &entry.current;
            let now_ms = state.now_unix_ms();

            if let Some(max_queued) = pool.max_queued
                && let Some(queued) = state
                    .functions
                    .fresh_estimated_queued(tenant_id, name, revision, now_ms, stale_ms)
                && queued.saturating_add(count) > max_queued
            {
                state
                    .functions
                    .record_rejected(tenant_id, name, revision, count);
                return Ok(HandlerStep::Done(queue_full_response(
                    queued, max_queued, count,
                )));
            }

            let desired_hold = now_ms.saturating_add(hold_ms);
            let effective_stored_hold = effective_admission_hold_until(
                stored_rev.admission_hold_until_unix_ms,
                now_ms,
                hold_ms,
            );
            let hold_needs_clamp = effective_stored_hold < stored_rev.admission_hold_until_unix_ms;
            let hold_needs_refresh =
                hold_ms > 0 && desired_hold.saturating_sub(effective_stored_hold) > refresh_step_ms;
            let hold_needs_write = hold_needs_clamp || hold_needs_refresh;

            let (mut live, exited) = query_live_replicas(state, &stored_rev.replicas)?;
            let (starting, ready, _stopping) = count_replica_states(&live);
            let active_count = starting.saturating_add(ready);

            if active_count > 0 {
                if hold_needs_write || !exited.is_empty() {
                    let mut candidate = entry.clone();
                    if let Some(rev_mut) = candidate.revisions.get_mut(&revision) {
                        rev_mut.replicas = live.iter().map(|(r, _)| *r).collect();
                        rev_mut.admission_hold_until_unix_ms = desired_hold;
                    }
                    if matches!(
                        try_cas_step(state, tenant_id, name, &loaded.raw, Some(&candidate))?,
                        StepCas::Mismatch(_)
                    ) {
                        return Ok(HandlerStep::RetryCas);
                    }
                }
                state
                    .functions
                    .record_accepted(tenant_id, name, revision, count);
                state
                    .functions
                    .record_admitted_since_sample(tenant_id, name, revision, count);
                return Ok(HandlerStep::Done(admit_ok_response(
                    revision,
                    stored_rev.meta.queue_object_id,
                    ready,
                    starting,
                    state.admission_valid_ms,
                )));
            }

            if pool.max_replicas == 0 {
                return Err(HttpResponse::error(
                    true,
                    409,
                    "Conflict",
                    "max_replicas_zero",
                    "function pool has `max_replicas` 0; cannot start replicas",
                ));
            }

            let spec_digest = resolve_revision_spec_digest(&stored_rev.meta)?;
            let target_desired = stored_rev.desired_replicas.max(1).min(pool.max_replicas);
            let Some(outcome) = reserve_and_spawn_slots(
                state,
                tenant_id,
                name,
                revision,
                &loaded,
                live.iter().map(|(r, _)| *r).collect(),
                target_desired,
                true,
                1,
                spec_digest,
                &mut skipped_slots,
                |done_entry, active_after| {
                    if active_after >= 1 {
                        let mut final_entry = done_entry.clone();
                        if let Some(rev_mut) = final_entry.revisions.get_mut(&revision) {
                            rev_mut.admission_hold_until_unix_ms = desired_hold;
                        }
                        Ok(Some(final_entry))
                    } else {
                        Ok(None)
                    }
                },
            )?
            else {
                return Ok(HandlerStep::RetryCas);
            };

            if !outcome.finished {
                return Ok(HandlerStep::Continue);
            }
            state
                .functions
                .record_accepted(tenant_id, name, revision, count);
            state
                .functions
                .record_admitted_since_sample(tenant_id, name, revision, count);
            for (job_id, is_ready) in outcome.created {
                if !live.iter().any(|(r, _)| r.job_id == job_id) {
                    live.push((
                        TrackedReplica {
                            job_id,
                            stopping: false,
                            terminate_delivered: false,
                        },
                        Some(is_ready),
                    ));
                }
            }
            let (starting_after, ready_after, _stopping_after) = count_replica_states(&live);
            Ok(HandlerStep::Done(admit_ok_response(
                revision,
                stored_rev.meta.queue_object_id,
                ready_after,
                starting_after,
                state.admission_valid_ms,
            )))
        },
    )
}

fn queue_full_response(queued: u64, max_queued: u64, count: u64) -> HttpResponse {
    let msg =
        format!("function queue depth {queued} plus {count} exceeds `max_queued` {max_queued}");
    let mut obj = JsonObject::new();
    obj.insert("error".into(), JsonValue::from("queue_full"));
    obj.insert("message".into(), JsonValue::from(msg));
    obj.insert("queued".into(), JsonValue::from(queued));
    obj.insert("max_queued".into(), JsonValue::from(max_queued));
    HttpResponse::json(429, "Too Many Requests", &JsonValue::Object(obj))
        .with_header("Retry-After", "1")
}

fn admit_ok_response(
    revision: u64,
    queue_object_id: u64,
    ready_replicas: u32,
    starting_replicas: u32,
    admission_valid_ms: u64,
) -> HttpResponse {
    let valid_for_ms = if ready_replicas > 0 {
        admission_valid_ms
    } else {
        0
    };
    let mut resp = JsonObject::new();
    resp.insert("revision".into(), JsonValue::from(revision));
    resp.insert("queue_object_id".into(), JsonValue::from(queue_object_id));
    resp.insert("ready_replicas".into(), JsonValue::from(ready_replicas));
    resp.insert(
        "starting_replicas".into(),
        JsonValue::from(starting_replicas),
    );
    resp.insert("valid_for_ms".into(), JsonValue::from(valid_for_ms));
    HttpResponse::json(200, "OK", &JsonValue::Object(resp))
}

fn parse_queue_sample(obj: &JsonObject) -> Result<QueueSample, String> {
    let sample_obj = obj
        .get("sample")
        .and_then(JsonValue::as_object)
        .ok_or_else(|| "`sample` is required and must be a JSON object".to_owned())?;
    let req_u64 = |field: &str| -> Result<u64, String> {
        sample_obj
            .get(field)
            .and_then(JsonValue::as_u64)
            .ok_or_else(|| {
                format!("`sample.{field}` is required and must be a non-negative integer")
            })
    };
    Ok(QueueSample {
        queued: req_u64("queued")?,
        in_flight: req_u64("in_flight")?,
        oldest_queued_age_ms: req_u64("oldest_queued_age_ms")?,
        sampled_at_unix_ms: req_u64("sampled_at_unix_ms")?,
    })
}

fn resolve_revision_spec_digest(rev: &FunctionRevision) -> Result<Digest, HttpResponse> {
    let Some(raw) = rev.spec_digest.as_deref() else {
        return Err(HttpResponse::error(
            true,
            409,
            "Conflict",
            "missing_spec_digest",
            "function revision has no `spec_digest`; cannot start replicas",
        ));
    };
    let hex = raw.strip_prefix("sha256:").unwrap_or(raw);
    let digest = parse_digest(hex, "spec_digest")
        .map_err(|msg| HttpResponse::error(true, 409, "Conflict", "invalid_spec_digest", &msg))?;
    if digest == [0u8; 32] {
        return Err(HttpResponse::error(
            true,
            409,
            "Conflict",
            "invalid_spec_digest",
            "`spec_digest` must be non-zero",
        ));
    }
    Ok(digest)
}

/// `argv` and `env` beside `image` say what a replica runs. Composes and validates the cold-boot
/// spec as a sandbox create does it without writing to the blob store yet; the caller writes the
/// returned [`ComposedSpec`] only after all request and store validation passes.
fn compose_inline_spec(
    obj: &JsonObject,
    auth: AuthIdentity,
    tenant_id: u64,
    state: &ApiState,
) -> Result<Option<(ComposedSpec, String)>, HttpResponse> {
    let (argv, env) = (get_non_null(obj, "argv"), get_non_null(obj, "env"));
    if argv.is_none() && env.is_none() {
        return Ok(None);
    }
    if obj.contains_key("spec_digest") {
        return Err(bad_request(
            "`argv` and `env` compose the spec; give them or `spec_digest`, not both",
        ));
    }
    let Some(specs) = &state.spec_store else {
        return Err(HttpResponse::error(
            true,
            501,
            "Not Implemented",
            "inline_spec_unavailable",
            "this API has no blob store (`--blob-dir`): give `spec_digest`",
        ));
    };
    let argv = argv
        .map(parse_argv)
        .transpose()
        .map_err(|m| bad_request(&m))?;
    let Some(argv) = argv.filter(|argv| !argv.is_empty()) else {
        return Err(bad_request("`argv` must name the command a replica runs"));
    };
    let inline = InlineSpec {
        image: get_non_null(obj, "image")
            .and_then(JsonValue::as_str)
            .map(str::to_owned),
        argv,
        env: env
            .map(parse_env)
            .transpose()
            .map_err(|m| bad_request(&m))?
            .unwrap_or_default(),
        tty: false,
        net_policy: None,
    };
    let spec = specs
        .compose(inline, !matches!(auth, AuthIdentity::Tenant(_)), |id| {
            state.image_builds.tenant_owns_built_image(tenant_id, id)
        })
        .map_err(|err| compose_error_response(err, true))?;
    let digest = encode_hex(&spec.id.digest);
    Ok(Some((spec, digest)))
}

fn build_function_replica_create(
    pool: &FunctionPoolRecord,
    spec_digest: Digest,
    request_id: RequestId,
    now_ms: u64,
) -> JobCreateRequest {
    let preemption_outcome = crate::routes::default_preemption(pool.runtime);
    let batch_start_deadline_unix_ms = if pool.tier == JobTier::Batch {
        now_ms
    } else {
        0
    };
    JobCreateRequest {
        gpu_count: 0,
        gpu_kind: rvisor_protocol::GpuKind::ANY,
        record_version: RECORD_VERSION,
        blob_tag: BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index),
        kind: JobKind::Function,
        runtime: pool.runtime,
        shape_class: pool.shape_class,
        tenant_id: pool.tenant_id,
        request_id,
        manifest_digest: [0u8; 32],
        spec_digest,
        cpu_millis: pool.cpu_millis,
        memory_mib: pool.memory_mib,
        deadline_unix_ms: now_ms.saturating_add(DEFAULT_DEADLINE_OFFSET_MS),
        flags: CreateFlags::new(CreateMode::Create, pool.tier, preemption_outcome, false),
        policy_id: 0,
        affinity_hint: AffinityHint::default(),
        job_id: JobId::ZERO,
        batch_start_deadline_unix_ms,
        expected_incarnation: 0,
        environment_id: 0,
        mesh_ids: [0; 4],
        attribution_id: [0; 16],
        origin_request_id: [0; 16],
    }
}

fn count_replica_states(live: &[(TrackedReplica, Option<bool>)]) -> (u32, u32, u32) {
    let mut starting = 0u32;
    let mut ready = 0u32;
    let mut stopping = 0u32;
    for (rep, ready_opt) in live {
        if rep.stopping {
            stopping += 1;
        } else if ready_opt.unwrap_or(false) {
            ready += 1;
        } else {
            starting += 1;
        }
    }
    (starting, ready, stopping)
}

fn handle_create_function(req: &HttpRequest, auth: AuthIdentity, state: &ApiState) -> HttpResponse {
    let obj = match parse_json_body_object(req) {
        Ok(o) => o,
        Err(msg) => return bad_request(&msg),
    };

    let runtime = match get_non_null(&obj, "runtime") {
        None => JobRuntime::Rvisor,
        Some(v) => match v
            .as_str()
            .ok_or_else(|| "`runtime` must be a string".to_owned())
        {
            Ok(s) => match parse_job_runtime(s) {
                Ok(rt) => rt,
                Err(msg) => return bad_request(&msg),
            },
            Err(msg) => return bad_request(&msg),
        },
    };

    if runtime == JobRuntime::Bare && !matches!(auth, AuthIdentity::Admin) {
        return HttpResponse::error(
            true,
            403,
            "Forbidden",
            "forbidden_runtime",
            "runtime `bare` runs without isolation and is restricted to the admin API key",
        );
    }

    let body_tenant_id = match get_non_null(&obj, "tenant_id") {
        None => None,
        Some(v) => match v.as_u64() {
            Some(tid) => Some(tid),
            None => return bad_request("`tenant_id` must be a non-negative integer"),
        },
    };

    let tenant_id = match auth {
        AuthIdentity::Tenant(caller_tid) => {
            if let Some(requested) = body_tenant_id
                && requested != caller_tid
            {
                return HttpResponse::error(
                    true,
                    403,
                    "Forbidden",
                    "tenant_mismatch",
                    "request tenant_id does not match authenticated API key tenant",
                );
            }
            caller_tid
        }
        AuthIdentity::Admin => body_tenant_id.unwrap_or(OPERATOR_TENANT_ID),
        AuthIdentity::Unauthenticated => {
            return HttpResponse::error(
                true,
                401,
                "Unauthorized",
                "unauthorized",
                "missing or invalid Authorization: Bearer <key>",
            )
            .with_header("WWW-Authenticate", "Bearer");
        }
    };

    let Some(name) = get_non_null(&obj, "name").and_then(JsonValue::as_str) else {
        return bad_request("`name` is required and must be a string");
    };

    let Some(queue_object_id) = get_non_null(&obj, "queue_object_id").and_then(JsonValue::as_u64)
    else {
        return bad_request("`queue_object_id` is required and must be a positive integer");
    };

    let mut rec = FunctionPoolRecord::new(tenant_id, name, queue_object_id);
    rec.runtime = runtime;

    if let Some(v) = get_non_null(&obj, "image") {
        let Some(s) = v.as_str() else {
            return bad_request("`image` must be a string");
        };
        rec.image = Some(s.to_owned());
    }
    if let Some(v) = get_non_null(&obj, "spec_digest") {
        let Some(s) = v.as_str() else {
            return bad_request("`spec_digest` must be a string");
        };
        rec.spec_digest = Some(s.to_owned());
    }
    let inline_spec = match compose_inline_spec(&obj, auth, tenant_id, state) {
        Ok(Some((spec, digest))) => {
            rec.spec_digest = Some(digest);
            Some(spec)
        }
        Ok(None) => None,
        Err(resp) => return resp,
    };
    if let Some(v) = get_non_null(&obj, "shape_class") {
        match parse_json_u32(v, "shape_class") {
            Ok(n) => rec.shape_class = n,
            Err(msg) => return bad_request(&msg),
        }
    }
    if let Some(v) = get_non_null(&obj, "cpu_millis") {
        match parse_json_u32(v, "cpu_millis") {
            Ok(n) => rec.cpu_millis = n,
            Err(msg) => return bad_request(&msg),
        }
    }
    if let Some(v) = get_non_null(&obj, "memory_mib") {
        match parse_json_u32(v, "memory_mib") {
            Ok(n) => rec.memory_mib = n,
            Err(msg) => return bad_request(&msg),
        }
    }
    if let Some(v) = get_non_null(&obj, "tier") {
        let Some(s) = v.as_str() else {
            return bad_request("`tier` must be a string");
        };
        match parse_job_tier(s) {
            Ok(t) => rec.tier = t,
            Err(msg) => return bad_request(&msg),
        }
    }
    if let Some(v) = get_non_null(&obj, "target_concurrency") {
        match parse_json_u32(v, "target_concurrency") {
            Ok(n) => {
                rec.target_concurrency = n;
                rec.max_concurrency = n;
            }
            Err(msg) => return bad_request(&msg),
        }
    }
    if let Some(v) = get_non_null(&obj, "max_concurrency") {
        match parse_json_u32(v, "max_concurrency") {
            Ok(n) => rec.max_concurrency = n,
            Err(msg) => return bad_request(&msg),
        }
    }
    if let Some(v) = get_non_null(&obj, "min_replicas") {
        match parse_json_u32(v, "min_replicas") {
            Ok(n) => rec.min_replicas = n,
            Err(msg) => return bad_request(&msg),
        }
    }
    if let Some(v) = get_non_null(&obj, "max_replicas") {
        match parse_json_u32(v, "max_replicas") {
            Ok(n) => rec.max_replicas = n,
            Err(msg) => return bad_request(&msg),
        }
    }
    if let Some(v) = get_non_null(&obj, "buffer_replicas") {
        match parse_json_u32(v, "buffer_replicas") {
            Ok(n) => rec.buffer_replicas = n,
            Err(msg) => return bad_request(&msg),
        }
    }
    if let Some(v) = get_non_null(&obj, "scaleup_window_ms") {
        let Some(n) = v.as_u64() else {
            return bad_request("`scaleup_window_ms` must be a non-negative integer");
        };
        rec.scaleup_window_ms = n;
    }
    if let Some(v) = get_non_null(&obj, "scaledown_window_ms") {
        let Some(n) = v.as_u64() else {
            return bad_request("`scaledown_window_ms` must be a non-negative integer");
        };
        rec.scaledown_window_ms = n;
    }
    if let Some(v) = get_non_null(&obj, "stale_after_ms") {
        let Some(n) = v.as_u64() else {
            return bad_request("`stale_after_ms` must be a positive integer");
        };
        rec.stale_after_ms = n;
    }
    if let Some(v) = get_non_null(&obj, "queue_age_target_ms") {
        let Some(n) = v.as_u64() else {
            return bad_request("`queue_age_target_ms` must be a positive integer");
        };
        rec.queue_age_target_ms = Some(n);
    }
    if let Some(v) = get_non_null(&obj, "max_queued") {
        let Some(n) = v.as_u64() else {
            return bad_request("`max_queued` must be a positive integer");
        };
        rec.max_queued = Some(n);
    }

    let lock = state.functions.lock_function(tenant_id, name);
    let _op_guard = lock.lock().unwrap_or_else(|e| e.into_inner());

    if let Some(spec) = &inline_spec {
        normalize_optional_string(&mut rec.image);
        normalize_optional_string(&mut rec.spec_digest);
        rec.revision = 1;
        if let Err(err) = rec.validate() {
            return map_store_error(err);
        }
        if state.functions.get(tenant_id, name).is_some() {
            return map_store_error(FunctionPoolError::AlreadyExists {
                tenant_id,
                name: rec.name,
            });
        }
        if let Some(specs) = &state.spec_store
            && let Err(err) = specs.put(spec)
        {
            return spec_store_unavailable(&err, true);
        }
    }

    match state.functions.create_entry(rec) {
        Ok(created) => HttpResponse::json(201, "Created", &entry_to_json(&created)),
        Err(err) => map_store_error(err),
    }
}

fn handle_list_functions(req: &HttpRequest, auth: AuthIdentity, state: &ApiState) -> HttpResponse {
    let (entries, cache_age_ms) = match auth {
        AuthIdentity::Tenant(tid) => state.functions.list_entries_for_tenant_cached(tid),
        AuthIdentity::Admin => match parse_optional_query_tenant_id(req) {
            Ok(Some(tid)) => state.functions.list_entries_for_tenant_cached(tid),
            Ok(None) => state.functions.list_all_entries_cached(),
            Err(resp) => return resp,
        },
        AuthIdentity::Unauthenticated => {
            return HttpResponse::error(
                true,
                401,
                "Unauthorized",
                "unauthorized",
                "missing or invalid Authorization: Bearer <key>",
            )
            .with_header("WWW-Authenticate", "Bearer");
        }
    };

    let items: Vec<JsonValue> = entries.iter().map(entry_to_json).collect();
    let mut obj = JsonObject::new();
    obj.insert("functions".into(), JsonValue::Array(items));
    attach_cache_age(
        HttpResponse::json(200, "OK", &JsonValue::Object(obj)),
        cache_age_ms,
    )
}

fn handle_get_function(
    req: &HttpRequest,
    auth: AuthIdentity,
    state: &ApiState,
    name: &str,
) -> HttpResponse {
    let tenant_id = match resolve_target_tenant(req, auth) {
        Ok(tid) => tid,
        Err(resp) => return resp,
    };
    let (lookup, cache_age_ms) = state.functions.get_entry_cached(tenant_id, name);
    let resp = match lookup {
        CachedEntryLookup::Found(entry) => HttpResponse::json(200, "OK", &entry_to_json(&entry)),
        CachedEntryLookup::Missing => not_found("function pool not found"),
        CachedEntryLookup::Undecodable(cause) => return internal_error_response(&cause),
    };
    attach_cache_age(resp, cache_age_ms)
}

fn handle_get_function_status(
    req: &HttpRequest,
    auth: AuthIdentity,
    state: &ApiState,
    name: &str,
) -> HttpResponse {
    let tenant_id = match resolve_target_tenant(req, auth) {
        Ok(tid) => tid,
        Err(resp) => return resp,
    };
    let (lookup, cache_age_ms) = state.functions.get_entry_cached(tenant_id, name);
    let mut entry = match lookup {
        CachedEntryLookup::Found(entry) => *entry,
        CachedEntryLookup::Missing => {
            return attach_cache_age(not_found("function pool not found"), cache_age_ms);
        }
        CachedEntryLookup::Undecodable(cause) => return internal_error_response(&cause),
    };

    if cache_age_ms.is_none() && entry.has_unresolved_intents() {
        let lock = state.functions.lock_function(tenant_id, name);
        let _op_guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        match resolve_intents(state, tenant_id, name) {
            Ok(Some(resolved)) => entry = resolved.entry,
            Ok(None) => return not_found("function pool not found"),
            Err(_) => {}
        }
    }

    let mut rev_items = Vec::with_capacity(entry.revisions.len());
    for rev in entry.revisions.values() {
        let mut live = Vec::with_capacity(rev.replicas.len());
        let mut exited = Vec::new();
        for &rep in &rev.replicas {
            let status = match state.backend.query_job(rep.job_id) {
                Ok(st) => st,
                Err(err) => return backend_unavailable_response(&err, true),
            };
            if !status.found || status.state == JobState::Exited {
                exited.push(rep.job_id);
                continue;
            }
            let is_ready = status.ready || status.state == JobState::Running;
            live.push((rep, Some(is_ready)));
        }
        state.functions.prune_exited_replicas_best_effort(
            tenant_id,
            name,
            rev.meta.revision,
            &exited,
        );

        let (starting, ready, stopping) = count_replica_states(&live);
        let mut item = JsonObject::new();
        item.insert("revision".into(), JsonValue::from(rev.meta.revision));
        item.insert(
            "current".into(),
            JsonValue::from(rev.meta.revision == entry.current.revision),
        );
        item.insert("desired".into(), JsonValue::from(rev.desired_replicas));
        item.insert("starting".into(), JsonValue::from(starting));
        item.insert("ready".into(), JsonValue::from(ready));
        item.insert("stopping".into(), JsonValue::from(stopping));
        let (accepted, rejected) =
            state
                .functions
                .get_admission_counters(tenant_id, name, rev.meta.revision);
        item.insert("accepted".into(), JsonValue::from(accepted));
        item.insert("rejected".into(), JsonValue::from(rejected));
        match state
            .functions
            .get_last_sample(tenant_id, name, rev.meta.revision)
        {
            Some(s) => {
                item.insert("queued".into(), JsonValue::from(s.queued));
                item.insert("in_flight".into(), JsonValue::from(s.in_flight));
                item.insert(
                    "oldest_queued_age_ms".into(),
                    JsonValue::from(s.oldest_queued_age_ms),
                );
                item.insert(
                    "sampled_at_unix_ms".into(),
                    JsonValue::from(s.sampled_at_unix_ms),
                );
            }
            None => {
                item.insert("queued".into(), JsonValue::Null);
                item.insert("in_flight".into(), JsonValue::Null);
                item.insert("oldest_queued_age_ms".into(), JsonValue::Null);
                item.insert("sampled_at_unix_ms".into(), JsonValue::Null);
            }
        }
        rev_items.push(JsonValue::Object(item));
    }

    let mut obj = JsonObject::new();
    obj.insert("name".into(), JsonValue::from(entry.current.name.as_str()));
    obj.insert("revisions".into(), JsonValue::Array(rev_items));
    attach_cache_age(
        HttpResponse::json(200, "OK", &JsonValue::Object(obj)),
        cache_age_ms,
    )
}

fn handle_patch_function(
    req: &HttpRequest,
    auth: AuthIdentity,
    state: &ApiState,
    name: &str,
) -> HttpResponse {
    let tenant_id = match resolve_target_tenant(req, auth) {
        Ok(tid) => tid,
        Err(resp) => return resp,
    };

    let obj = match parse_json_body_object(req) {
        Ok(o) => o,
        Err(msg) => return bad_request(&msg),
    };

    if obj.contains_key("name") {
        return bad_request("`name` is immutable and cannot be patched");
    }
    if obj.contains_key("runtime") {
        return bad_request("`runtime` is immutable and cannot be patched");
    }
    if obj.contains_key("tenant_id") {
        return bad_request("`tenant_id` is immutable and cannot be patched");
    }

    let mut patch = FunctionPoolUpdate::default();

    if let Some(v) = obj.get("image") {
        if v.is_null() {
            patch.image = Some(None);
        } else if let Some(s) = v.as_str() {
            patch.image = Some(Some(s.to_owned()));
        } else {
            return bad_request("`image` must be a string or null");
        }
    }
    if let Some(v) = obj.get("spec_digest") {
        if v.is_null() {
            patch.spec_digest = Some(None);
        } else if let Some(s) = v.as_str() {
            patch.spec_digest = Some(Some(s.to_owned()));
        } else {
            return bad_request("`spec_digest` must be a string or null");
        }
    }
    let inline_spec = match compose_inline_spec(&obj, auth, tenant_id, state) {
        Ok(Some((spec, digest))) => {
            patch.spec_digest = Some(Some(digest));
            Some(spec)
        }
        Ok(None) => None,
        Err(resp) => return resp,
    };
    if let Some(v) = get_non_null(&obj, "queue_object_id") {
        let Some(n) = v.as_u64() else {
            return bad_request("`queue_object_id` must be a positive integer");
        };
        patch.queue_object_id = Some(n);
    }
    if let Some(v) = get_non_null(&obj, "expected_revision") {
        let Some(n) = v.as_u64() else {
            return bad_request("`expected_revision` must be a non-negative integer");
        };
        patch.expected_revision = Some(n);
    }
    if let Some(v) = get_non_null(&obj, "shape_class") {
        match parse_json_u32(v, "shape_class") {
            Ok(n) => patch.shape_class = Some(n),
            Err(msg) => return bad_request(&msg),
        }
    }
    if let Some(v) = get_non_null(&obj, "cpu_millis") {
        match parse_json_u32(v, "cpu_millis") {
            Ok(n) => patch.cpu_millis = Some(n),
            Err(msg) => return bad_request(&msg),
        }
    }
    if let Some(v) = get_non_null(&obj, "memory_mib") {
        match parse_json_u32(v, "memory_mib") {
            Ok(n) => patch.memory_mib = Some(n),
            Err(msg) => return bad_request(&msg),
        }
    }
    if let Some(v) = get_non_null(&obj, "tier") {
        let Some(s) = v.as_str() else {
            return bad_request("`tier` must be a string");
        };
        match parse_job_tier(s) {
            Ok(t) => patch.tier = Some(t),
            Err(msg) => return bad_request(&msg),
        }
    }
    if let Some(v) = get_non_null(&obj, "target_concurrency") {
        match parse_json_u32(v, "target_concurrency") {
            Ok(n) => patch.target_concurrency = Some(n),
            Err(msg) => return bad_request(&msg),
        }
    }
    if let Some(v) = get_non_null(&obj, "max_concurrency") {
        match parse_json_u32(v, "max_concurrency") {
            Ok(n) => patch.max_concurrency = Some(n),
            Err(msg) => return bad_request(&msg),
        }
    }
    if let Some(v) = get_non_null(&obj, "min_replicas") {
        match parse_json_u32(v, "min_replicas") {
            Ok(n) => patch.min_replicas = Some(n),
            Err(msg) => return bad_request(&msg),
        }
    }
    if let Some(v) = get_non_null(&obj, "max_replicas") {
        match parse_json_u32(v, "max_replicas") {
            Ok(n) => patch.max_replicas = Some(n),
            Err(msg) => return bad_request(&msg),
        }
    }
    if let Some(v) = get_non_null(&obj, "buffer_replicas") {
        match parse_json_u32(v, "buffer_replicas") {
            Ok(n) => patch.buffer_replicas = Some(n),
            Err(msg) => return bad_request(&msg),
        }
    }
    if let Some(v) = get_non_null(&obj, "scaleup_window_ms") {
        let Some(n) = v.as_u64() else {
            return bad_request("`scaleup_window_ms` must be a non-negative integer");
        };
        patch.scaleup_window_ms = Some(n);
    }
    if let Some(v) = get_non_null(&obj, "scaledown_window_ms") {
        let Some(n) = v.as_u64() else {
            return bad_request("`scaledown_window_ms` must be a non-negative integer");
        };
        patch.scaledown_window_ms = Some(n);
    }
    if let Some(v) = get_non_null(&obj, "stale_after_ms") {
        let Some(n) = v.as_u64() else {
            return bad_request("`stale_after_ms` must be a positive integer");
        };
        patch.stale_after_ms = Some(n);
    }
    if let Some(v) = obj.get("queue_age_target_ms") {
        if v.is_null() {
            patch.queue_age_target_ms = Some(None);
        } else if let Some(n) = v.as_u64() {
            patch.queue_age_target_ms = Some(Some(n));
        } else {
            return bad_request("`queue_age_target_ms` must be a positive integer or null");
        }
    }
    if let Some(v) = obj.get("max_queued") {
        if v.is_null() {
            patch.max_queued = Some(None);
        } else if let Some(n) = v.as_u64() {
            patch.max_queued = Some(Some(n));
        } else {
            return bad_request("`max_queued` must be a positive integer or null");
        }
    }

    let lock = state.functions.lock_function(tenant_id, name);
    let _op_guard = lock.lock().unwrap_or_else(|e| e.into_inner());

    let existing = match resolve_intents(state, tenant_id, name) {
        Ok(Some(entry)) => entry,
        Ok(None) => return not_found("function pool not found"),
        Err(resp) => return resp,
    };

    if let Some(spec) = &inline_spec {
        if let Err(err) = apply_update_to_entry(&existing.entry, &patch) {
            return map_store_error(err);
        }
        if let Some(specs) = &state.spec_store
            && let Err(err) = specs.put(spec)
        {
            return spec_store_unavailable(&err, true);
        }
    }

    match state.functions.update_entry(tenant_id, name, patch) {
        Ok(updated) => HttpResponse::json(200, "OK", &entry_to_json(&updated)),
        Err(err) => map_store_error(err),
    }
}

fn handle_rollback_function(
    req: &HttpRequest,
    auth: AuthIdentity,
    state: &ApiState,
    name: &str,
) -> HttpResponse {
    let tenant_id = match resolve_target_tenant(req, auth) {
        Ok(tid) => tid,
        Err(resp) => return resp,
    };

    let obj = match parse_json_body_object(req) {
        Ok(o) => o,
        Err(msg) => return bad_request(&msg),
    };

    let Some(revision) = get_non_null(&obj, "revision").and_then(JsonValue::as_u64) else {
        return bad_request("`revision` is required and must be >= 1");
    };
    if revision == 0 {
        return bad_request("`revision` must be >= 1");
    }

    let lock = state.functions.lock_function(tenant_id, name);
    let _op_guard = lock.lock().unwrap_or_else(|e| e.into_inner());

    let mut skipped_slots: u32 = 0;

    run_handler_cas_loop(
        state,
        tenant_id,
        name,
        "exhausted compare-and-set retries rolling back function",
        |loaded| {
            let entry = &loaded.entry;
            let Some(stored_rev) = entry.revisions.get(&revision) else {
                return Err(not_found("function revision not found"));
            };
            if entry.current.revision == revision {
                return Ok(HandlerStep::Done(HttpResponse::json(
                    200,
                    "OK",
                    &entry_to_json(entry),
                )));
            }

            let mut pruned_replicas: Option<Vec<TrackedReplica>> = None;
            if entry.current.min_replicas > 0 {
                let spec_digest = resolve_revision_spec_digest(&stored_rev.meta)?;
                let (live, exited) = query_live_replicas(state, &stored_rev.replicas)?;
                let active_count = live.iter().filter(|(r, _)| !r.stopping).count() as u32;
                if entry.current.min_replicas > active_count {
                    let min_replicas = entry.current.min_replicas;
                    let target_desired = stored_rev.desired_replicas.max(min_replicas);
                    let needed = (min_replicas - active_count) as usize;
                    let Some(outcome) = reserve_and_spawn_slots(
                        state,
                        tenant_id,
                        name,
                        revision,
                        &loaded,
                        live.iter().map(|(r, _)| *r).collect(),
                        target_desired,
                        true,
                        needed,
                        spec_digest,
                        &mut skipped_slots,
                        |done_entry, active_after| {
                            if active_after >= min_replicas {
                                apply_rollback_to_entry(done_entry, revision)
                                    .map(Some)
                                    .map_err(map_store_error)
                            } else {
                                Ok(None)
                            }
                        },
                    )?
                    else {
                        return Ok(HandlerStep::RetryCas);
                    };
                    if outcome.finished {
                        return Ok(HandlerStep::Done(HttpResponse::json(
                            200,
                            "OK",
                            &entry_to_json(&outcome.entry),
                        )));
                    }
                    return Ok(HandlerStep::Continue);
                }
                if !exited.is_empty() {
                    pruned_replicas = Some(live.iter().map(|(r, _)| *r).collect());
                }
            }

            let mut base = entry.clone();
            if let Some(kept) = pruned_replicas
                && let Some(rev_mut) = base.revisions.get_mut(&revision)
            {
                rev_mut.replicas = kept;
            }
            let candidate = apply_rollback_to_entry(&base, revision).map_err(map_store_error)?;
            if matches!(
                try_cas_step(state, tenant_id, name, &loaded.raw, Some(&candidate))?,
                StepCas::Mismatch(_)
            ) {
                return Ok(HandlerStep::RetryCas);
            }
            Ok(HandlerStep::Done(HttpResponse::json(
                200,
                "OK",
                &entry_to_json(&candidate),
            )))
        },
    )
}

fn handle_retire_revision(
    req: &HttpRequest,
    auth: AuthIdentity,
    state: &ApiState,
    name: &str,
    rev_str: &str,
) -> HttpResponse {
    let tenant_id = match resolve_target_tenant(req, auth) {
        Ok(tid) => tid,
        Err(resp) => return resp,
    };
    if !rev_str.bytes().all(|b| b.is_ascii_digit()) {
        return bad_request(&format!("invalid revision `{rev_str}`"));
    }
    let Ok(revision) = rev_str.parse::<u64>() else {
        return bad_request(&format!("invalid revision `{rev_str}`"));
    };
    if revision == 0 {
        return bad_request("`revision` must be >= 1");
    }

    let lock = state.functions.lock_function(tenant_id, name);
    let _op_guard = lock.lock().unwrap_or_else(|e| e.into_inner());

    let mut cas_conflicts = 0usize;
    loop {
        let fresh = match state.functions.load_entry_fresh(tenant_id, name) {
            Ok(Some(l)) => l,
            Ok(None) => return not_found("function pool not found"),
            Err(err) => return map_store_error(err),
        };
        // Check on the freshly loaded entry before any effect (resolve, terminate, or CAS).
        if fresh.entry.current.revision == revision {
            return bad_request(&format!("cannot retire current revision {revision}"));
        }
        if !fresh.entry.revisions.contains_key(&revision) {
            return not_found("function revision not found");
        }

        let loaded = if fresh.entry.has_unresolved_intents() {
            match resolve_intents(state, tenant_id, name) {
                Ok(Some(l)) => l,
                Ok(None) => return not_found("function pool not found"),
                Err(resp) => return resp,
            }
        } else {
            fresh
        };

        let entry = &loaded.entry;
        if entry.current.revision == revision {
            return bad_request(&format!("cannot retire current revision {revision}"));
        }
        let Some(stored_rev) = entry.revisions.get(&revision) else {
            return not_found("function revision not found");
        };

        let (expected_raw, base_entry) = if stored_rev.replicas.iter().any(|r| !r.stopping) {
            // Step (a): mark every replica on this revision `stopping` with desired 0 before terminating.
            let mut intent_entry = entry.clone();
            if let Some(rev_mut) = intent_entry.revisions.get_mut(&revision) {
                rev_mut.desired_replicas = 0;
                for rep in &mut rev_mut.replicas {
                    if !rep.stopping {
                        rep.stopping = true;
                        rep.terminate_delivered = false;
                    }
                }
            }
            let intent_raw =
                match try_cas_step(state, tenant_id, name, &loaded.raw, Some(&intent_entry)) {
                    Ok(StepCas::Ok(Some(raw))) => raw,
                    Ok(StepCas::Ok(None)) => unreachable!(),
                    Ok(StepCas::Mismatch(_)) => {
                        cas_conflicts += 1;
                        if cas_conflicts > MAX_FUNCTION_CAS_RETRIES {
                            return store_conflict_response(
                                "exhausted compare-and-set retries retiring revision",
                            );
                        }
                        continue;
                    }
                    Err(resp) => return resp,
                };

            // Step (b): terminate all undelivered stopping replicas newest-first.
            let mut progress_entry = intent_entry.clone();
            if let Some(rev_mut) = progress_entry.revisions.get_mut(&revision)
                && let Some(err_resp) = terminate_stopping_replicas_in_rev(state, rev_mut, auth)
            {
                if progress_entry != intent_entry {
                    let _ = state.functions.cas_entry(
                        tenant_id,
                        name,
                        Some(&intent_raw),
                        Some(&progress_entry),
                    );
                }
                return err_resp;
            }
            (intent_raw, intent_entry)
        } else {
            (loaded.raw, loaded.entry)
        };

        // Step (c): remove the revision against an entry with no pending slots or unhandled replicas.
        let candidate = match apply_retire_to_entry(&base_entry, revision) {
            Ok(c) => c,
            Err(err) => return map_store_error(err),
        };
        match try_cas_step(state, tenant_id, name, &expected_raw, Some(&candidate)) {
            Ok(StepCas::Ok(_)) => {}
            Ok(StepCas::Mismatch(_)) => {
                cas_conflicts += 1;
                if cas_conflicts > MAX_FUNCTION_CAS_RETRIES {
                    return store_conflict_response(
                        "exhausted compare-and-set retries retiring revision",
                    );
                }
                continue;
            }
            Err(resp) => return resp,
        }
        state
            .functions
            .remove_last_sample(tenant_id, name, revision);
        let mut obj = JsonObject::new();
        obj.insert("deleted".into(), JsonValue::from(true));
        obj.insert("name".into(), JsonValue::from(name));
        obj.insert("revision".into(), JsonValue::from(revision));
        return HttpResponse::json(200, "OK", &JsonValue::Object(obj));
    }
}

fn map_store_error(err: FunctionPoolError) -> HttpResponse {
    match err {
        FunctionPoolError::NotFound => not_found("function pool not found"),
        FunctionPoolError::InvalidInput(msg) => bad_request(&msg),
        err @ FunctionPoolError::AlreadyExists { .. } => {
            HttpResponse::error(true, 409, "Conflict", "already_exists", &err.to_string())
        }
        err @ FunctionPoolError::RevisionConflict { .. } => {
            HttpResponse::error(true, 409, "Conflict", "revision_conflict", &err.to_string())
        }
        FunctionPoolError::Unavailable(msg) => store_unavailable_response(&msg),
        FunctionPoolError::Conflict(msg) => store_conflict_response(&msg),
        FunctionPoolError::Internal(msg) => internal_error_response(&msg),
    }
}

fn handle_delete_function(
    req: &HttpRequest,
    auth: AuthIdentity,
    state: &ApiState,
    name: &str,
) -> HttpResponse {
    let tenant_id = match resolve_target_tenant(req, auth) {
        Ok(tid) => tid,
        Err(resp) => return resp,
    };

    let lock = state.functions.lock_function(tenant_id, name);
    let _op_guard = lock.lock().unwrap_or_else(|e| e.into_inner());

    run_handler_cas_loop(
        state,
        tenant_id,
        name,
        "exhausted compare-and-set retries deleting function",
        |loaded| {
            let entry = &loaded.entry;
            let needs_stop = entry
                .revisions
                .values()
                .any(|rev| rev.replicas.iter().any(|r| !r.stopping));
            let expected_raw = if needs_stop {
                // Step (a): set every revision's desired to 0 and mark every replica `stopping`.
                let mut intent_entry = entry.clone();
                for rev_mut in intent_entry.revisions.values_mut() {
                    rev_mut.desired_replicas = 0;
                    for rep in &mut rev_mut.replicas {
                        if !rep.stopping {
                            rep.stopping = true;
                            rep.terminate_delivered = false;
                        }
                    }
                }
                let StepCas::Ok(Some(intent_raw)) =
                    try_cas_step(state, tenant_id, name, &loaded.raw, Some(&intent_entry))?
                else {
                    return Ok(HandlerStep::RetryCas);
                };

                // Step (b): terminate all undelivered stopping replicas newest-first.
                let mut progress_entry = intent_entry.clone();
                for rev_mut in progress_entry.revisions.values_mut() {
                    if let Some(err_resp) = terminate_stopping_replicas_in_rev(state, rev_mut, auth)
                    {
                        if progress_entry != intent_entry {
                            let _ = state.functions.cas_entry(
                                tenant_id,
                                name,
                                Some(&intent_raw),
                                Some(&progress_entry),
                            );
                        }
                        return Err(err_resp);
                    }
                }
                intent_raw
            } else {
                loaded.raw
            };

            // Step (c): delete the entry against an entry with no pending slots or unhandled replicas.
            if matches!(
                try_cas_step(state, tenant_id, name, &expected_raw, None)?,
                StepCas::Mismatch(_)
            ) {
                return Ok(HandlerStep::RetryCas);
            }
            state.functions.remove_all_last_samples(tenant_id, name);
            let mut obj = JsonObject::new();
            obj.insert("deleted".into(), JsonValue::from(true));
            obj.insert("name".into(), JsonValue::from(name));
            Ok(HandlerStep::Done(HttpResponse::json(
                200,
                "OK",
                &JsonValue::Object(obj),
            )))
        },
    )
}

fn resolve_target_tenant(req: &HttpRequest, auth: AuthIdentity) -> Result<TenantId, HttpResponse> {
    match auth {
        AuthIdentity::Tenant(tid) => Ok(tid),
        AuthIdentity::Admin => {
            Ok(parse_optional_query_tenant_id(req)?.unwrap_or(OPERATOR_TENANT_ID))
        }
        AuthIdentity::Unauthenticated => Err(HttpResponse::error(
            true,
            401,
            "Unauthorized",
            "unauthorized",
            "missing or invalid Authorization: Bearer <key>",
        )
        .with_header("WWW-Authenticate", "Bearer")),
    }
}

fn parse_optional_query_tenant_id(req: &HttpRequest) -> Result<Option<TenantId>, HttpResponse> {
    let Some(raw) = req.query_param("tenant_id") else {
        return Ok(None);
    };
    raw.trim()
        .parse::<TenantId>()
        .map(Some)
        .map_err(|_| bad_request(&format!("invalid `tenant_id` query parameter `{raw}`")))
}

fn record_fields_to_json(rec: &FunctionPoolRecord) -> JsonObject {
    let mut obj = JsonObject::new();
    obj.insert("name".into(), JsonValue::from(rec.name.as_str()));
    obj.insert("tenant_id".into(), JsonValue::from(rec.tenant_id));
    obj.insert("revision".into(), JsonValue::from(rec.revision));
    if let Some(ref image) = rec.image {
        obj.insert("image".into(), JsonValue::from(image.as_str()));
    }
    if let Some(ref spec_digest) = rec.spec_digest {
        obj.insert("spec_digest".into(), JsonValue::from(spec_digest.as_str()));
    }
    obj.insert(
        "queue_object_id".into(),
        JsonValue::from(rec.queue_object_id),
    );
    obj.insert("shape_class".into(), JsonValue::from(rec.shape_class));
    obj.insert("cpu_millis".into(), JsonValue::from(rec.cpu_millis));
    obj.insert("memory_mib".into(), JsonValue::from(rec.memory_mib));
    obj.insert("tier".into(), JsonValue::from(job_tier_as_str(rec.tier)));
    obj.insert(
        "runtime".into(),
        JsonValue::from(job_runtime_as_str(rec.runtime)),
    );
    obj.insert(
        "target_concurrency".into(),
        JsonValue::from(rec.target_concurrency),
    );
    obj.insert(
        "max_concurrency".into(),
        JsonValue::from(rec.max_concurrency),
    );
    obj.insert("min_replicas".into(), JsonValue::from(rec.min_replicas));
    obj.insert("max_replicas".into(), JsonValue::from(rec.max_replicas));
    obj.insert(
        "buffer_replicas".into(),
        JsonValue::from(rec.buffer_replicas),
    );
    obj.insert(
        "scaleup_window_ms".into(),
        JsonValue::from(rec.scaleup_window_ms),
    );
    obj.insert(
        "scaledown_window_ms".into(),
        JsonValue::from(rec.scaledown_window_ms),
    );
    obj.insert("stale_after_ms".into(), JsonValue::from(rec.stale_after_ms));
    if let Some(ms) = rec.queue_age_target_ms {
        obj.insert("queue_age_target_ms".into(), JsonValue::from(ms));
    }
    if let Some(mq) = rec.max_queued {
        obj.insert("max_queued".into(), JsonValue::from(mq));
    }
    obj.insert(
        "created_at_unix_ms".into(),
        JsonValue::from(rec.created_at_unix_ms),
    );
    obj.insert(
        "updated_at_unix_ms".into(),
        JsonValue::from(rec.updated_at_unix_ms),
    );
    obj
}

fn revision_to_json(rev: &FunctionRevision, current: bool) -> JsonValue {
    let mut obj = JsonObject::new();
    obj.insert("revision".into(), JsonValue::from(rev.revision));
    obj.insert(
        "queue_object_id".into(),
        JsonValue::from(rev.queue_object_id),
    );
    if let Some(ref image) = rev.image {
        obj.insert("image".into(), JsonValue::from(image.as_str()));
    }
    if let Some(ref spec_digest) = rev.spec_digest {
        obj.insert("spec_digest".into(), JsonValue::from(spec_digest.as_str()));
    }
    obj.insert(
        "created_at_unix_ms".into(),
        JsonValue::from(rev.created_at_unix_ms),
    );
    obj.insert("current".into(), JsonValue::from(current));
    JsonValue::Object(obj)
}

fn entry_to_json(entry: &FunctionPoolEntry) -> JsonValue {
    let mut obj = record_fields_to_json(&entry.current);
    obj.insert(
        "next_revision".into(),
        JsonValue::from(entry.highest_revision.saturating_add(1)),
    );
    let revisions: Vec<JsonValue> = entry
        .revisions
        .values()
        .map(|rev| revision_to_json(&rev.meta, rev.meta.revision == entry.current.revision))
        .collect();
    obj.insert("revisions".into(), JsonValue::Array(revisions));
    JsonValue::Object(obj)
}

fn push_internal_entry_json(entry: &FunctionPoolEntry, items: &mut Vec<JsonValue>) {
    let mut current_obj = record_fields_to_json(&entry.current);
    current_obj.insert("current".into(), JsonValue::from(true));
    items.push(JsonValue::Object(current_obj));

    for rev in entry.revisions.values() {
        if rev.meta.revision == entry.current.revision {
            continue;
        }
        let mut draining = entry.current.clone();
        draining.revision = rev.meta.revision;
        draining.queue_object_id = rev.meta.queue_object_id;
        draining.image = rev.meta.image.clone();
        draining.spec_digest = rev.meta.spec_digest.clone();
        draining.min_replicas = 0;
        draining.buffer_replicas = 0;
        let mut obj = record_fields_to_json(&draining);
        obj.insert("current".into(), JsonValue::from(false));
        items.push(JsonValue::Object(obj));
    }
}

fn bad_request(msg: &str) -> HttpResponse {
    HttpResponse::error(true, 400, "Bad Request", "invalid_request", msg)
}

fn not_found(msg: &str) -> HttpResponse {
    HttpResponse::error(true, 404, "Not Found", "not_found", msg)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vivid_function_runtime_is_refused_by_name() {
        assert_eq!(parse_job_runtime("bare"), Ok(JobRuntime::Bare));
        let refusal = parse_job_runtime("vivid").unwrap_err();
        assert!(refusal.contains("`vivid` runs sandboxes only"), "{refusal}");
        assert_eq!(job_runtime_as_str(JobRuntime::Vivid), "vivid");
    }

    #[test]
    fn a_record_with_the_vivid_function_runtime_is_not_stored() {
        let store = FunctionPoolStore::new();
        let mut rec = FunctionPoolRecord::new(1, "infer", 42);
        rec.image = Some("registry.local/infer:v1".into());
        rec.runtime = JobRuntime::Vivid;
        assert!(matches!(
            store.create(rec),
            Err(FunctionPoolError::InvalidInput(ref msg)) if msg.contains("`vivid` runs sandboxes only")
        ));
        assert!(store.list_all().is_empty());
    }

    #[test]
    fn name_validation_enforces_dns_label_rules() {
        for good in ["a", "0", "infer", "my-func-1", &"a".repeat(63)] {
            assert!(validate_function_name(good).is_ok(), "expected ok: {good}");
        }
        for bad in [
            "",
            "-abc",
            "abc-",
            "Upper",
            "under_score",
            "has space",
            "has.dot",
            &"a".repeat(64),
        ] {
            assert!(
                validate_function_name(bad).is_err(),
                "expected err: {bad:?}"
            );
        }
    }

    #[test]
    fn store_crud_and_atomic_validation() {
        let store = FunctionPoolStore::new();
        let mut rec = FunctionPoolRecord::new(1, "infer", 42);
        rec.image = Some("registry.local/infer:v1".into());
        let created = store.create(rec).unwrap();
        assert_eq!(created.tier, JobTier::Spot);
        assert_eq!(created.runtime, JobRuntime::Rvisor);
        assert_eq!(created.min_replicas, 0);
        assert_eq!(created.max_replicas, 16);
        assert!(created.created_at_unix_ms > 0);

        // Duplicate rejected.
        let mut dup = FunctionPoolRecord::new(1, "infer", 42);
        dup.image = Some("registry.local/infer:v1".into());
        assert!(matches!(
            store.create(dup),
            Err(FunctionPoolError::AlreadyExists { tenant_id: 1, .. })
        ));

        // Invalid PATCH leaves stored record untouched.
        let err = store
            .update(
                1,
                "infer",
                FunctionPoolUpdate {
                    min_replicas: Some(20),
                    ..Default::default()
                },
            )
            .unwrap_err();
        assert!(matches!(err, FunctionPoolError::InvalidInput(_)));
        assert_eq!(store.get(1, "infer").unwrap().min_replicas, 0);

        // Valid PATCH updates atomically.
        let updated = store
            .update(
                1,
                "infer",
                FunctionPoolUpdate {
                    min_replicas: Some(2),
                    max_replicas: Some(32),
                    queue_age_target_ms: Some(Some(500)),
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(updated.min_replicas, 2);
        assert_eq!(updated.max_replicas, 32);
        assert_eq!(updated.queue_age_target_ms, Some(500));
        assert!(updated.updated_at_unix_ms >= updated.created_at_unix_ms);

        // Clearing queue_age_target_ms works.
        let cleared = store
            .update(
                1,
                "infer",
                FunctionPoolUpdate {
                    queue_age_target_ms: Some(None),
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(cleared.queue_age_target_ms, None);

        // Delete.
        assert!(store.delete(1, "infer"));
        assert!(!store.delete(1, "infer"));
        assert!(store.get(1, "infer").is_none());
    }

    #[test]
    fn store_revisions_rollback_retire_expected_revision_and_cap() {
        let store = FunctionPoolStore::new();
        let mut rec = FunctionPoolRecord::new(1, "infer", 101);
        rec.image = Some("registry.local/infer:v1".into());
        store.create(rec).unwrap();

        // Revision 0 is rejected before tenant lookup (no existence oracle).
        for tid in [1u64, 2] {
            assert!(matches!(
                store.rollback(tid, "infer", 0),
                Err(FunctionPoolError::InvalidInput(ref msg)) if msg.contains(">= 1")
            ));
            assert!(matches!(
                store.retire_revision(tid, "infer", 0),
                Err(FunctionPoolError::InvalidInput(ref msg)) if msg.contains(">= 1")
            ));
        }

        // Failed updates leave current record, revisions, and highest_revision untouched.
        assert!(matches!(
            store.update(
                1,
                "infer",
                FunctionPoolUpdate {
                    image: Some(Some("registry.local/infer:v2".into())),
                    queue_object_id: Some(102),
                    expected_revision: Some(99),
                    ..Default::default()
                },
            ),
            Err(FunctionPoolError::RevisionConflict {
                expected: 99,
                actual: Some(2),
            })
        ));
        assert!(matches!(
            store.update(
                1,
                "infer",
                FunctionPoolUpdate {
                    min_replicas: Some(4),
                    expected_revision: Some(2),
                    ..Default::default()
                },
            ),
            Err(FunctionPoolError::RevisionConflict {
                expected: 2,
                actual: None,
            })
        ));
        assert_eq!(store.get(1, "infer").unwrap().min_replicas, 0);
        assert_eq!(store.revisions(1, "infer").unwrap().len(), 1);

        // Create rev 2, roll back to rev 1: rev 2's queue stays reserved across rollback,
        // and highest_revision never goes backwards (next revision is 3, not 2).
        let v2 = store
            .update(
                1,
                "infer",
                FunctionPoolUpdate {
                    image: Some(Some("registry.local/infer:v2".into())),
                    queue_object_id: Some(102),
                    expected_revision: Some(2),
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(v2.revision, 2);
        assert_eq!(store.rollback(1, "infer", 1).unwrap().revision, 1);

        let err = store
            .update(
                1,
                "infer",
                FunctionPoolUpdate {
                    image: Some(Some("registry.local/infer:v3".into())),
                    queue_object_id: Some(102),
                    ..Default::default()
                },
            )
            .unwrap_err();
        assert!(matches!(
            err,
            FunctionPoolError::InvalidInput(ref msg) if msg.contains("revision 2")
        ));
        assert_eq!(store.get(1, "infer").unwrap().revision, 1);

        let v3 = store
            .update(
                1,
                "infer",
                FunctionPoolUpdate {
                    image: Some(Some("registry.local/infer:v3".into())),
                    queue_object_id: Some(103),
                    expected_revision: Some(3),
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(v3.revision, 3);
        store.retire_revision(1, "infer", 2).unwrap();

        // Cap: fill to MAX_FUNCTION_REVISIONS, reject overflow atomically, retire frees one slot
        // while highest_revision keeps advancing monotonically.
        for q in 200u64..(200 + (MAX_FUNCTION_REVISIONS as u64 - 2)) {
            store
                .update(
                    1,
                    "infer",
                    FunctionPoolUpdate {
                        image: Some(Some(format!("registry.local/infer:q{q}"))),
                        queue_object_id: Some(q),
                        ..Default::default()
                    },
                )
                .unwrap();
        }
        assert_eq!(
            store.revisions(1, "infer").unwrap().len(),
            MAX_FUNCTION_REVISIONS
        );

        let cap_err = store
            .update(
                1,
                "infer",
                FunctionPoolUpdate {
                    image: Some(Some("registry.local/infer:overflow".into())),
                    queue_object_id: Some(999),
                    ..Default::default()
                },
            )
            .unwrap_err();
        assert!(matches!(
            cap_err,
            FunctionPoolError::InvalidInput(ref msg) if msg.contains("retire")
        ));
        assert_eq!(
            store.revisions(1, "infer").unwrap().len(),
            MAX_FUNCTION_REVISIONS
        );

        store.retire_revision(1, "infer", 1).unwrap();
        let after_retire = store
            .update(
                1,
                "infer",
                FunctionPoolUpdate {
                    image: Some(Some("registry.local/infer:after-retire".into())),
                    queue_object_id: Some(999),
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(after_retire.revision, 18);
        assert_eq!(
            store.revisions(1, "infer").unwrap().len(),
            MAX_FUNCTION_REVISIONS
        );
    }

    #[test]
    fn replica_request_id_is_stable_per_slot_and_unique_per_store() {
        let store_a = FunctionPoolStore::new();
        let store_b = FunctionPoolStore::new();

        let id0 = store_a.replica_request_id(1, 7, "infer", 1, 0);
        assert_eq!(id0, store_a.replica_request_id(1, 7, "infer", 1, 0));
        assert_ne!(id0, store_a.replica_request_id(1, 7, "infer", 1, 1));
        assert_ne!(id0, store_a.replica_request_id(1, 7, "infer", 2, 0));
        assert_ne!(id0, store_a.replica_request_id(1, 8, "infer", 1, 0));
        assert_ne!(id0, store_a.replica_request_id(1, 7, "other", 1, 0));
        assert_ne!(id0, store_a.replica_request_id(2, 7, "infer", 1, 0));
        assert_ne!(id0, store_b.replica_request_id(1, 7, "infer", 1, 0));
    }

    const TEST_SPEC_HEX: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

    fn test_http_req(method: &str, path: &str, query: Option<&str>, body: &str) -> HttpRequest {
        HttpRequest {
            method: method.to_owned(),
            path: path.to_owned(),
            query: query.map(ToOwned::to_owned),
            headers: vec![("content-type".to_owned(), "application/json".to_owned())],
            body: body.as_bytes().to_vec(),
            keep_alive: false,
        }
    }

    struct InProcessWorker {
        stop: Arc<std::sync::atomic::AtomicBool>,
        term_handle: Option<JoinHandle<()>>,
        placer_handle: Option<JoinHandle<()>>,
        terminates_received: Arc<Mutex<Vec<JobId>>>,
        fail_next_terminates: Arc<std::sync::atomic::AtomicUsize>,
    }

    impl InProcessWorker {
        fn start(log: rvisor_infra_log::SharedShardLog, auto_place: bool) -> Self {
            use rvisor_infra_log::ReadyReport;
            use rvisor_infra_log::rpc::WorkerSummary;
            use rvisor_protocol::{
                Attempt, ExitReason, ExitRecord, FrameHeader, HostArch, LeaseTerm, PlacementEpoch,
                PlacementRecord, TerminateResponse, WorkerId, WorkerMessage,
            };
            use std::io::{Read as _, Write as _};
            use std::net::TcpListener;
            use std::sync::atomic::{AtomicBool, AtomicUsize};

            const WORKER_ID: WorkerId = 77;
            let listener = TcpListener::bind("127.0.0.1:0").expect("bind test worker");
            let addr = listener.local_addr().unwrap();
            listener.set_nonblocking(true).unwrap();

            log.register_worker(WorkerSummary {
                worker_id: WORKER_ID,
                identity: "in-proc-test-worker".into(),
                listen_addr: addr.to_string(),
                tunnel_addr: String::new(),
                arch: HostArch::X86_64,
                lease_term: LeaseTerm(1),
                total_cpu_millis: 64_000,
                free_cpu_millis: 64_000,
                total_memory_mib: 65_536,
                free_memory_mib: 65_536,
                reclaimable: false,
                draining: false,
                active_jobs: 0,
            });

            let stop = Arc::new(AtomicBool::new(false));
            let terminates_received = Arc::new(Mutex::new(Vec::new()));
            let fail_next_terminates = Arc::new(AtomicUsize::new(0));

            let stop_term = Arc::clone(&stop);
            let log_term = log.clone();
            let rec_term = Arc::clone(&terminates_received);
            let fail_term = Arc::clone(&fail_next_terminates);
            let term_handle = thread::spawn(move || {
                while !stop_term.load(Ordering::Acquire) {
                    match listener.accept() {
                        Ok((mut stream, _)) => {
                            let _ = stream.set_nonblocking(false);
                            let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                            let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
                            let mut hdr_buf = [0u8; FrameHeader::WIRE_LEN];
                            if stream.read_exact(&mut hdr_buf).is_err() {
                                continue;
                            }
                            let Ok(hdr) = FrameHeader::decode(&hdr_buf) else {
                                continue;
                            };
                            let mut full = Vec::with_capacity(
                                FrameHeader::WIRE_LEN + hdr.payload_len as usize,
                            );
                            full.extend_from_slice(&hdr_buf);
                            let mut payload = vec![0u8; hdr.payload_len as usize];
                            if stream.read_exact(&mut payload).is_err() {
                                continue;
                            }
                            full.extend_from_slice(&payload);
                            let Ok((_, WorkerMessage::TerminateRequest(req))) =
                                WorkerMessage::decode_frame(&full)
                            else {
                                continue;
                            };
                            rec_term.lock().unwrap().push(req.job_id);
                            if fail_term
                                .try_update(Ordering::AcqRel, Ordering::Acquire, |n| {
                                    n.checked_sub(1)
                                })
                                .is_ok()
                            {
                                continue;
                            }
                            let _ = log_term.append_exit(
                                rvisor_protocol::LeaderTerm(1),
                                ExitRecord {
                                    record_version: RECORD_VERSION,
                                    job_id: req.job_id,
                                    reason: ExitReason::Exited,
                                    worker_id: WORKER_ID,
                                    epoch: PlacementEpoch(1),
                                    attempt: Attempt(1),
                                    exit_code: 0,
                                    exited_at_unix_ms: now_unix_ms(),
                                    cpu_usec_total: 0,
                                    mem_byte_ms_total: 0,
                                },
                            );
                            let reply = WorkerMessage::TerminateResponse(TerminateResponse {
                                job_id: req.job_id,
                                status: TerminateStatus::AlreadyExited,
                            });
                            if let Ok(wire) = reply.encode_frame(hdr.correlation_id) {
                                let _ = stream.write_all(&wire);
                            }
                        }
                        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                            thread::sleep(Duration::from_millis(2));
                        }
                        Err(_) => break,
                    }
                }
            });

            let placer_handle = if auto_place {
                let stop_p = Arc::clone(&stop);
                let log_p = log;
                Some(thread::spawn(move || {
                    while !stop_p.load(Ordering::Acquire) {
                        for job in log_p.list_jobs() {
                            if job.state == JobState::Pending
                                && log_p
                                    .append_placement(
                                        rvisor_protocol::LeaderTerm(1),
                                        PlacementRecord::assigned(
                                            job.job_id,
                                            WORKER_ID,
                                            Attempt(1),
                                            PlacementEpoch(1),
                                            0,
                                            0,
                                            1_000,
                                        ),
                                    )
                                    .is_ok()
                            {
                                log_p.report_ready(ReadyReport {
                                    job_id: job.job_id,
                                    attempt: Attempt(1),
                                    epoch: PlacementEpoch(1),
                                    ready: true,
                                    control_endpoint: format!(
                                        "unix:///tmp/fn-test-{}-{}.sock",
                                        job.job_id.shard, job.job_id.sequence
                                    ),
                                    error_code: 0,
                                    error_message: String::new(),
                                });
                            }
                        }
                        thread::sleep(Duration::from_millis(5));
                    }
                }))
            } else {
                None
            };

            Self {
                stop,
                term_handle: Some(term_handle),
                placer_handle,
                terminates_received,
                fail_next_terminates,
            }
        }

        fn place_now(log: &rvisor_infra_log::SharedShardLog, job_id: JobId) {
            use rvisor_infra_log::ReadyReport;
            use rvisor_protocol::{Attempt, PlacementEpoch, PlacementRecord};
            let _ = log.append_placement(
                rvisor_protocol::LeaderTerm(1),
                PlacementRecord::assigned(job_id, 77, Attempt(1), PlacementEpoch(1), 0, 0, 1_000),
            );
            log.report_ready(ReadyReport {
                job_id,
                attempt: Attempt(1),
                epoch: PlacementEpoch(1),
                ready: true,
                control_endpoint: format!(
                    "unix:///tmp/fn-test-{}-{}.sock",
                    job_id.shard, job_id.sequence
                ),
                error_code: 0,
                error_message: String::new(),
            });
        }
    }

    impl Drop for InProcessWorker {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Release);
            if let Some(h) = self.term_handle.take() {
                let _ = h.join();
            }
            if let Some(h) = self.placer_handle.take() {
                let _ = h.join();
            }
        }
    }

    fn make_test_api_state_with_backend(
        backend: crate::ApiBackend,
        backing: Arc<dyn FunctionStoreBacking>,
    ) -> Arc<ApiState> {
        use crate::backend::LogBackend;
        use crate::directory::{IngressDirectory, TenantAliasDirectory};
        use crate::internal_ingress::{SignRateLimiter, VersionWaiterSlots, WakeDemandTracker};
        use crate::tenancy::TenantRegistry;
        use crate::{CertificateKeySource, IngressSignRateLimit};
        use std::sync::atomic::AtomicBool;

        Arc::new(ApiState {
            backend: LogBackend::from_config(backend, Duration::from_secs(1))
                .expect("test log backend"),
            admin_key: None,
            ingress_signer_key: None,
            tenants: TenantRegistry::new(),
            aliases: TenantAliasDirectory::new(),
            ingress: IngressDirectory::default(),
            certs: CertificateKeySource::new(),
            service_tokens: crate::service_auth::ServiceTokenStore::new(),
            router_tokens: crate::router_tokens::RouterTokenStore::new(),
            functions: Arc::new(FunctionPoolStore::with_backing(backing, None)),
            workflows: crate::workflows::WorkflowStore::new(),
            image_builds: crate::image_builds::ImageBuildStore::new(),
            context_upload_limits: crate::image_build_contexts::ContextUploadLimits::default(),
            context_upload_slots: crate::image_build_contexts::ContextUploadSlots::new(1),
            ingress_wakeup_handler: None,
            wake_demand: WakeDemandTracker::new(),
            version_waiters: VersionWaiterSlots::new(1),
            ingress_remote_signer: None,
            ingress_sign_limiter: SignRateLimiter::new(IngressSignRateLimit::default()),
            cron_triggers: crate::cron::CronTriggerStore::new(),
            membership: None,
            spec_store: None,
            worker_rpc_timeout: Duration::from_secs(1),
            worker_mtls: None,
            terminate_wait_timeout: Duration::from_secs(2),
            default_wait_timeout_ms: 1000,
            enable_batch_tier: false,
            stop: Arc::new(AtomicBool::new(false)),
            attaches: crate::console::AttachSlots::new(1),
            execs: crate::exec::ExecSlots::new(1),
            peer_key: None,
            tunnel_token_key: ring::hmac::Key::new(ring::hmac::HMAC_SHA256, &[0u8; 32]),
            tunnel_watch_rounds: std::sync::atomic::AtomicU64::new(0),
            attach_ticket_issuer: None,
            attach_ticket_ttl_ms: rvisor_protocol::DEFAULT_ATTACH_TICKET_TTL_MS,
            attach_ticket_edge_addr: None,
            admission_hold: ADMISSION_HOLD,
            admission_valid_ms: ADMISSION_VALID,
            admission_sample_stale: ADMISSION_SAMPLE_STALE,
            clock: None,
        })
    }

    fn make_test_api_state(
        log: rvisor_infra_log::SharedShardLog,
        backing: Arc<dyn FunctionStoreBacking>,
    ) -> Arc<ApiState> {
        make_test_api_state_with_backend(crate::ApiBackend::EmbeddedLog(log), backing)
    }

    fn live_fn_jobs(log: &rvisor_infra_log::SharedShardLog) -> Vec<JobId> {
        log.list_jobs()
            .into_iter()
            .filter(|j| {
                j.state != JobState::Exited
                    && log
                        .query_job(j.job_id)
                        .create_request
                        .is_some_and(|r| r.kind == JobKind::Function)
            })
            .map(|j| j.job_id)
            .collect()
    }

    fn seed_pending_slot_entry(
        backing: &MemoryFunctionBacking,
        tenant_id: TenantId,
        name: &str,
        desired: u32,
        include_rev2_current: bool,
    ) -> FunctionPoolEntry {
        let mut rec = FunctionPoolRecord::new(tenant_id, name, 501);
        rec.spec_digest = Some(TEST_SPEC_HEX.to_owned());
        rec.min_replicas = 0;
        rec.max_replicas = 8;
        let rev1 = StoredRevision {
            meta: FunctionRevision {
                revision: 1,
                image: None,
                spec_digest: Some(TEST_SPEC_HEX.to_owned()),
                queue_object_id: 501,
                created_at_unix_ms: 1_700_000_000_000,
            },
            desired_replicas: desired,
            next_replica_slot: 1,
            admission_hold_until_unix_ms: 0,
            replicas: Vec::new(),
            pending_slots: vec![0],
        };
        let mut revisions = BTreeMap::from([(1, rev1)]);
        let highest_revision = if include_rev2_current {
            rec.revision = 2;
            rec.queue_object_id = 502;
            revisions.insert(
                2,
                StoredRevision::new(FunctionRevision {
                    revision: 2,
                    image: None,
                    spec_digest: Some(TEST_SPEC_HEX.to_owned()),
                    queue_object_id: 502,
                    created_at_unix_ms: 1_700_000_000_001,
                }),
            );
            2
        } else {
            1
        };
        let entry = FunctionPoolEntry {
            generation: 1,
            slot_seed: [0x5a; 16],
            current: rec,
            highest_revision,
            revisions,
        };
        let encoded = encode_entry(&entry).unwrap();
        backing
            .cas(&function_store_key(tenant_id, name), None, Some(&encoded))
            .unwrap();
        entry
    }

    fn precreate_slot_job(
        state: &ApiState,
        entry: &FunctionPoolEntry,
        revision: u64,
        slot: u64,
    ) -> JobId {
        let digest = resolve_revision_spec_digest(&entry.revisions[&revision].meta).unwrap();
        match spawn_one_replica_slot(
            state,
            &entry.current,
            entry.slot_seed,
            entry.generation,
            revision,
            slot,
            digest,
        )
        .expect("precreate slot job")
        {
            PendingSlotOutcome::Created { job_id, .. } => job_id,
            PendingSlotOutcome::SkipSlot => panic!("unexpected skip on fresh slot"),
        }
    }

    #[test]
    fn stale_read_never_overwrites_newer_cache_entry_without_lock() {
        use std::sync::mpsc;

        struct PausingGetBacking {
            inner: Arc<MemoryFunctionBacking>,
            pause_next_get: std::sync::atomic::AtomicBool,
            entered_tx: Mutex<Option<mpsc::Sender<()>>>,
            resume_rx: Mutex<Option<mpsc::Receiver<()>>>,
        }

        impl FunctionStoreBacking for PausingGetBacking {
            fn load_all(&self) -> Result<Vec<(String, Vec<u8>)>, FunctionBackingError> {
                self.inner.load_all()
            }

            fn get(&self, key: &str) -> Result<Option<Vec<u8>>, FunctionBackingError> {
                let res = self.inner.get(key);
                if self.pause_next_get.swap(false, Ordering::AcqRel) {
                    if let Some(tx) = self.entered_tx.lock().unwrap().take() {
                        let _ = tx.send(());
                    }
                    if let Some(rx) = self.resume_rx.lock().unwrap().take() {
                        let _ = rx.recv();
                    }
                }
                res
            }

            fn cas(
                &self,
                key: &str,
                expected: Option<&[u8]>,
                new_value: Option<&[u8]>,
            ) -> Result<(), FunctionBackingError> {
                self.inner.cas(key, expected, new_value)
            }
        }

        let (entered_tx, entered_rx) = mpsc::channel();
        let (resume_tx, resume_rx) = mpsc::channel();
        let backing = Arc::new(PausingGetBacking {
            inner: Arc::new(MemoryFunctionBacking::new()),
            pause_next_get: std::sync::atomic::AtomicBool::new(false),
            entered_tx: Mutex::new(Some(entered_tx)),
            resume_rx: Mutex::new(Some(resume_rx)),
        });
        let store = Arc::new(FunctionPoolStore::with_backing(backing.clone(), None));

        let mut rec = FunctionPoolRecord::new(1, "race-cache", 10);
        rec.image = Some("img:v1".to_owned());
        rec.min_replicas = 1;
        store.create(rec).unwrap();

        // Pause the reader thread right after reading V1 (min_replicas=1) from the backing,
        // before load_entry_fresh applies V1 into the cache.
        backing.pause_next_get.store(true, Ordering::Release);
        let reader_store = Arc::clone(&store);
        let reader = thread::spawn(move || {
            let loaded = reader_store
                .load_entry_fresh(1, "race-cache")
                .unwrap()
                .unwrap();
            assert_eq!(loaded.entry.current.min_replicas, 1);
        });
        entered_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("reader reached backing.get");

        // Commit V2 (min_replicas=5) without holding lock_function.
        store
            .update(
                1,
                "race-cache",
                FunctionPoolUpdate {
                    min_replicas: Some(5),
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(store.get(1, "race-cache").unwrap().min_replicas, 5);

        // Resume the stale reader; its epoch check must discard V1 so the cache keeps V2.
        resume_tx.send(()).unwrap();
        reader.join().unwrap();
        assert_eq!(
            store.get(1, "race-cache").unwrap().min_replicas,
            5,
            "stale read must never overwrite a newer cached write"
        );
    }

    #[test]
    fn oversized_strings_and_max_replicas_return_400_and_encode_failure_is_500() {
        let log = rvisor_infra_log::SharedShardLog::new(rvisor_infra_log::ShardLog::in_memory(
            0,
            rvisor_protocol::LeaderTerm(1),
        ));
        let backing = Arc::new(MemoryFunctionBacking::new());
        let state = make_test_api_state(log, backing);
        let auth = AuthIdentity::Tenant(1);

        // 1. Oversized `image` on create -> 400.
        let big_str = "a".repeat(MAX_ENCODED_STRING_LEN + 1);
        let req = test_http_req(
            "POST",
            "/v1/functions",
            None,
            &format!(r#"{{"name":"ok-fn","queue_object_id":10,"image":"{big_str}"}}"#),
        );
        let resp = dispatch_functions(&req, auth, &state);
        assert_eq!(resp.status, 400);

        // 2. Oversized `spec_digest` on create -> 400.
        let req = test_http_req(
            "POST",
            "/v1/functions",
            None,
            &format!(r#"{{"name":"ok-fn","queue_object_id":10,"spec_digest":"{big_str}"}}"#),
        );
        let resp = dispatch_functions(&req, auth, &state);
        assert_eq!(resp.status, 400);

        // 3. Oversized `max_replicas` on create -> 400.
        let too_many = MAX_ENCODED_REPLICAS_PER_REVISION + 1;
        let req = test_http_req(
            "POST",
            "/v1/functions",
            None,
            &format!(r#"{{"name":"ok-fn","queue_object_id":10,"max_replicas":{too_many}}}"#),
        );
        let resp = dispatch_functions(&req, auth, &state);
        assert_eq!(resp.status, 400);

        // Create a valid pool, then verify PATCH rejects oversized strings and max_replicas with 400.
        let req = test_http_req(
            "POST",
            "/v1/functions",
            None,
            r#"{"name":"ok-fn","queue_object_id":10,"image":"img:v1"}"#,
        );
        assert_eq!(dispatch_functions(&req, auth, &state).status, 201);

        let patch_img = test_http_req(
            "PATCH",
            "/v1/functions/ok-fn",
            None,
            &format!(r#"{{"image":"{big_str}"}}"#),
        );
        assert_eq!(dispatch_functions(&patch_img, auth, &state).status, 400);

        let patch_digest = test_http_req(
            "PATCH",
            "/v1/functions/ok-fn",
            None,
            &format!(r#"{{"spec_digest":"{big_str}"}}"#),
        );
        assert_eq!(dispatch_functions(&patch_digest, auth, &state).status, 400);

        let patch_max = test_http_req(
            "PATCH",
            "/v1/functions/ok-fn",
            None,
            &format!(r#"{{"max_replicas":{too_many}}}"#),
        );
        assert_eq!(dispatch_functions(&patch_max, auth, &state).status, 400);

        // 4. Residual encode failure (bypassing validate) returns non-retryable 500 internal_error.
        let mut unencodable = state
            .functions
            .load_entry_fresh(1, "ok-fn")
            .unwrap()
            .unwrap();
        unencodable.entry.current.image = Some("z".repeat(MAX_ENCODED_STRING_LEN + 1));
        let err = state
            .functions
            .cas_entry(1, "ok-fn", Some(&unencodable.raw), Some(&unencodable.entry))
            .expect_err("oversized entry must fail encode");
        assert!(matches!(err, CasEntryError::Encode(_)));
        let Err(step_resp) = try_cas_step(
            &state,
            1,
            "ok-fn",
            &unencodable.raw,
            Some(&unencodable.entry),
        ) else {
            panic!("try_cas_step must return HTTP 500 on encode error");
        };
        assert_eq!(step_resp.status, 500);
        assert!(
            !step_resp
                .extra_headers
                .iter()
                .any(|(k, _)| k.eq_ignore_ascii_case("retry-after")),
            "500 internal_error must not carry Retry-After"
        );
        let body = String::from_utf8(step_resp.body).unwrap();
        assert!(body.contains("error=internal_error"), "body={body}");
    }

    #[test]
    fn pending_slot_with_existing_log_job_resolved_by_scale_delete_retire_and_status() {
        // Sub-case A: scale-up tracks existing job and creates no second one.
        {
            let log = rvisor_infra_log::SharedShardLog::new(rvisor_infra_log::ShardLog::in_memory(
                0,
                rvisor_protocol::LeaderTerm(1),
            ));
            let _worker = InProcessWorker::start(log.clone(), true);
            let backing = Arc::new(MemoryFunctionBacking::new());
            let state = make_test_api_state(log.clone(), backing.clone());

            let entry = seed_pending_slot_entry(&backing, 1, "fn-scale", 1, false);
            let pre_job = precreate_slot_job(&state, &entry, 1, 0);
            InProcessWorker::place_now(&log, pre_job);

            let req = test_http_req(
                "POST",
                "/v1/internal/functions/scale",
                None,
                r#"{"tenant_id":1,"name":"fn-scale","revision":1,"desired_replicas":1,"sample":{"queued":0,"in_flight":0,"oldest_queued_age_ms":0,"sampled_at_unix_ms":100}}"#,
            );
            let resp = handle_internal_scale_function(&req, &state);
            assert_eq!(resp.status, 200);
            assert_eq!(live_fn_jobs(&log), vec![pre_job]);
            let stored = state
                .functions
                .load_entry_fresh(1, "fn-scale")
                .unwrap()
                .unwrap()
                .entry;
            assert!(stored.revisions[&1].pending_slots.is_empty());
            assert_eq!(stored.revisions[&1].replicas.len(), 1);
            assert_eq!(stored.revisions[&1].replicas[0].job_id, pre_job);
        }

        // Sub-case B: delete terminates existing pending-slot job and removes entry.
        {
            let log = rvisor_infra_log::SharedShardLog::new(rvisor_infra_log::ShardLog::in_memory(
                0,
                rvisor_protocol::LeaderTerm(1),
            ));
            let _worker = InProcessWorker::start(log.clone(), true);
            let backing = Arc::new(MemoryFunctionBacking::new());
            let state = make_test_api_state(log.clone(), backing.clone());

            let entry = seed_pending_slot_entry(&backing, 1, "fn-del", 1, false);
            let pre_job = precreate_slot_job(&state, &entry, 1, 0);
            InProcessWorker::place_now(&log, pre_job);

            let req = test_http_req("DELETE", "/v1/functions/fn-del", None, "");
            let resp = dispatch_functions(&req, AuthIdentity::Tenant(1), &state);
            assert_eq!(resp.status, 200);
            assert!(live_fn_jobs(&log).is_empty());
            assert!(
                state
                    .functions
                    .load_entry_fresh(1, "fn-del")
                    .unwrap()
                    .is_none()
            );
        }

        // Sub-case C: retire of that revision terminates it and removes the revision.
        {
            let log = rvisor_infra_log::SharedShardLog::new(rvisor_infra_log::ShardLog::in_memory(
                0,
                rvisor_protocol::LeaderTerm(1),
            ));
            let _worker = InProcessWorker::start(log.clone(), true);
            let backing = Arc::new(MemoryFunctionBacking::new());
            let state = make_test_api_state(log.clone(), backing.clone());

            let entry = seed_pending_slot_entry(&backing, 1, "fn-retire", 1, true);
            let pre_job = precreate_slot_job(&state, &entry, 1, 0);
            InProcessWorker::place_now(&log, pre_job);

            let req = test_http_req("DELETE", "/v1/functions/fn-retire/revisions/1", None, "");
            let resp = dispatch_functions(&req, AuthIdentity::Tenant(1), &state);
            assert_eq!(resp.status, 200);
            assert!(live_fn_jobs(&log).is_empty());
            let stored = state
                .functions
                .load_entry_fresh(1, "fn-retire")
                .unwrap()
                .unwrap()
                .entry;
            assert!(!stored.revisions.contains_key(&1));
        }

        // Sub-case D: status path prune resolves it.
        {
            let log = rvisor_infra_log::SharedShardLog::new(rvisor_infra_log::ShardLog::in_memory(
                0,
                rvisor_protocol::LeaderTerm(1),
            ));
            let _worker = InProcessWorker::start(log.clone(), true);
            let backing = Arc::new(MemoryFunctionBacking::new());
            let state = make_test_api_state(log.clone(), backing.clone());

            let entry = seed_pending_slot_entry(&backing, 1, "fn-status", 1, false);
            assert!(state.functions.poll_now());
            let pre_job = precreate_slot_job(&state, &entry, 1, 0);
            InProcessWorker::place_now(&log, pre_job);

            let req = test_http_req("GET", "/v1/functions/fn-status/status", None, "");
            let resp = dispatch_functions(&req, AuthIdentity::Tenant(1), &state);
            assert_eq!(resp.status, 200);
            assert_eq!(live_fn_jobs(&log), vec![pre_job]);
            let stored = state
                .functions
                .load_entry_fresh(1, "fn-status")
                .unwrap()
                .unwrap()
                .entry;
            assert!(stored.revisions[&1].pending_slots.is_empty());
            assert_eq!(stored.revisions[&1].replicas.len(), 1);
            assert_eq!(stored.revisions[&1].replicas[0].job_id, pre_job);
        }
    }

    #[test]
    fn pending_slot_without_log_job_resolved_by_scale_and_delete() {
        // Sub-case A: scale-up creates and tracks the pending slot.
        {
            let log = rvisor_infra_log::SharedShardLog::new(rvisor_infra_log::ShardLog::in_memory(
                0,
                rvisor_protocol::LeaderTerm(1),
            ));
            let _worker = InProcessWorker::start(log.clone(), true);
            let backing = Arc::new(MemoryFunctionBacking::new());
            let state = make_test_api_state(log.clone(), backing.clone());

            let _entry = seed_pending_slot_entry(&backing, 1, "fn-scale-new", 1, false);
            assert!(live_fn_jobs(&log).is_empty());

            let req = test_http_req(
                "POST",
                "/v1/internal/functions/scale",
                None,
                r#"{"tenant_id":1,"name":"fn-scale-new","revision":1,"desired_replicas":1,"sample":{"queued":0,"in_flight":0,"oldest_queued_age_ms":0,"sampled_at_unix_ms":100}}"#,
            );
            let resp = handle_internal_scale_function(&req, &state);
            assert_eq!(resp.status, 200);
            let live = live_fn_jobs(&log);
            assert_eq!(live.len(), 1);
            let stored = state
                .functions
                .load_entry_fresh(1, "fn-scale-new")
                .unwrap()
                .unwrap()
                .entry;
            assert!(stored.revisions[&1].pending_slots.is_empty());
            assert_eq!(stored.revisions[&1].replicas.len(), 1);
            assert_eq!(stored.revisions[&1].replicas[0].job_id, live[0]);
        }

        // Sub-case B: delete leaves no live job and removes the entry.
        {
            let log = rvisor_infra_log::SharedShardLog::new(rvisor_infra_log::ShardLog::in_memory(
                0,
                rvisor_protocol::LeaderTerm(1),
            ));
            let _worker = InProcessWorker::start(log.clone(), true);
            let backing = Arc::new(MemoryFunctionBacking::new());
            let state = make_test_api_state(log.clone(), backing.clone());

            let _entry = seed_pending_slot_entry(&backing, 1, "fn-del-new", 1, false);
            assert!(live_fn_jobs(&log).is_empty());

            let req = test_http_req("DELETE", "/v1/functions/fn-del-new", None, "");
            let resp = dispatch_functions(&req, AuthIdentity::Tenant(1), &state);
            assert_eq!(resp.status, 200);
            assert!(live_fn_jobs(&log).is_empty());
            assert!(
                state
                    .functions
                    .load_entry_fresh(1, "fn-del-new")
                    .unwrap()
                    .is_none()
            );
        }
    }

    #[test]
    fn stopping_live_replica_terminated_on_next_mutation() {
        let log = rvisor_infra_log::SharedShardLog::new(rvisor_infra_log::ShardLog::in_memory(
            0,
            rvisor_protocol::LeaderTerm(1),
        ));
        let worker = InProcessWorker::start(log.clone(), true);
        let backing = Arc::new(MemoryFunctionBacking::new());
        let state = make_test_api_state(log.clone(), backing.clone());

        let mut entry = seed_pending_slot_entry(&backing, 1, "fn-stopping", 0, false);
        let job_id = precreate_slot_job(&state, &entry, 1, 0);
        InProcessWorker::place_now(&log, job_id);

        // Replace entry with no pending slots and one live replica marked `stopping`
        // (simulating a crash right after Step (a) of scale-down).
        let raw_before = backing
            .get(&function_store_key(1, "fn-stopping"))
            .unwrap()
            .unwrap();
        let rev1 = entry.revisions.get_mut(&1).unwrap();
        rev1.pending_slots.clear();
        rev1.replicas.push(TrackedReplica {
            job_id,
            stopping: true,
            terminate_delivered: false,
        });
        let encoded = encode_entry(&entry).unwrap();
        backing
            .cas(
                &function_store_key(1, "fn-stopping"),
                Some(&raw_before),
                Some(&encoded),
            )
            .unwrap();

        // Next mutation (PATCH) must resolve the undelivered stopping intent first.
        let req = test_http_req(
            "PATCH",
            "/v1/functions/fn-stopping",
            None,
            r#"{"buffer_replicas":1}"#,
        );
        let resp = dispatch_functions(&req, AuthIdentity::Tenant(1), &state);
        assert_eq!(resp.status, 200);
        assert!(live_fn_jobs(&log).is_empty());
        assert_eq!(*worker.terminates_received.lock().unwrap(), vec![job_id]);
        let stored = state
            .functions
            .load_entry_fresh(1, "fn-stopping")
            .unwrap()
            .unwrap()
            .entry;
        assert!(stored.revisions[&1].replicas.is_empty());
        assert_eq!(stored.current.buffer_replicas, 1);
    }

    #[test]
    fn interrupted_start_across_delete_and_recreate_never_attaches_or_leaks_old_job() {
        use std::sync::atomic::AtomicUsize;
        use std::sync::mpsc;

        // Backing wrapper for process A that pauses right before Step (c)'s CAS (the 2nd CAS
        // on the key during scale-up: 1st is Step (a) recording pending_slots, then Step (b)
        // creates the job on the log, then 2nd CAS is Step (c)).
        struct PauseOnNthCas {
            inner: Arc<MemoryFunctionBacking>,
            target_cas: usize,
            seen: AtomicUsize,
            paused_tx: Mutex<Option<mpsc::Sender<()>>>,
            resume_rx: Mutex<Option<mpsc::Receiver<()>>>,
        }

        impl FunctionStoreBacking for PauseOnNthCas {
            fn load_all(&self) -> Result<Vec<(String, Vec<u8>)>, FunctionBackingError> {
                self.inner.load_all()
            }

            fn get(&self, key: &str) -> Result<Option<Vec<u8>>, FunctionBackingError> {
                self.inner.get(key)
            }

            fn cas(
                &self,
                key: &str,
                expected: Option<&[u8]>,
                new_value: Option<&[u8]>,
            ) -> Result<(), FunctionBackingError> {
                let n = self.seen.fetch_add(1, Ordering::AcqRel) + 1;
                if n == self.target_cas {
                    if let Some(tx) = self.paused_tx.lock().unwrap().take() {
                        let _ = tx.send(());
                    }
                    if let Some(rx) = self.resume_rx.lock().unwrap().take() {
                        let _ = rx.recv();
                    }
                }
                self.inner.cas(key, expected, new_value)
            }
        }

        let log = rvisor_infra_log::SharedShardLog::new(rvisor_infra_log::ShardLog::in_memory(
            0,
            rvisor_protocol::LeaderTerm(1),
        ));
        let _worker = InProcessWorker::start(log.clone(), true);
        let shared = Arc::new(MemoryFunctionBacking::new());

        let (paused_tx, paused_rx) = mpsc::channel();
        let (resume_tx, resume_rx) = mpsc::channel();
        // CAS #1 = create on A, CAS #2 = Step (a) pending_slots on A, CAS #3 = Step (c) on A.
        let backing_a = Arc::new(PauseOnNthCas {
            inner: Arc::clone(&shared),
            target_cas: 3,
            seen: AtomicUsize::new(0),
            paused_tx: Mutex::new(Some(paused_tx)),
            resume_rx: Mutex::new(Some(resume_rx)),
        });

        let state_a = make_test_api_state(log.clone(), backing_a);
        let state_b = make_test_api_state(log.clone(), shared.clone());

        // Process A creates "collide" (generation = 1, slot_seed = seed_a).
        let create_body = format!(
            r#"{{"name":"collide","spec_digest":"{TEST_SPEC_HEX}","queue_object_id":701,"min_replicas":0,"max_replicas":4}}"#
        );
        let resp = dispatch_functions(
            &test_http_req("POST", "/v1/functions", None, &create_body),
            AuthIdentity::Tenant(1),
            &state_a,
        );
        assert_eq!(resp.status, 201);
        let seed_a = state_a
            .functions
            .load_entry_fresh(1, "collide")
            .unwrap()
            .unwrap()
            .entry
            .slot_seed;

        // Start scale-up on A; it will finish Step (a) and Step (b) and pause right before Step (c).
        let state_a_thread = Arc::clone(&state_a);
        let scale_a = thread::spawn(move || {
            let req = test_http_req(
                "POST",
                "/v1/internal/functions/scale",
                None,
                r#"{"tenant_id":1,"name":"collide","revision":1,"desired_replicas":1,"sample":{"queued":1,"in_flight":0,"oldest_queued_age_ms":0,"sampled_at_unix_ms":100}}"#,
            );
            handle_internal_scale_function(&req, &state_a_thread)
        });
        paused_rx
            .recv_timeout(Duration::from_secs(3))
            .expect("process A reached Step (c) after Step (b)");

        // Verify A's Step (b) created exactly one job on the log for the old entry.
        let old_jobs = live_fn_jobs(&log);
        assert_eq!(old_jobs.len(), 1);
        let old_job = old_jobs[0];

        // Process B deletes "collide" (which must resolve & terminate `old_job`) and recreates
        // "collide" with the same name and the same generation (1) but a new slot_seed.
        let del_resp = dispatch_functions(
            &test_http_req("DELETE", "/v1/functions/collide", None, ""),
            AuthIdentity::Tenant(1),
            &state_b,
        );
        assert_eq!(del_resp.status, 200);
        assert_eq!(log.query_job(old_job).state, JobState::Exited);

        let recreate_resp = dispatch_functions(
            &test_http_req("POST", "/v1/functions", None, &create_body),
            AuthIdentity::Tenant(1),
            &state_b,
        );
        assert_eq!(recreate_resp.status, 201);
        let new_entry = state_b
            .functions
            .load_entry_fresh(1, "collide")
            .unwrap()
            .unwrap()
            .entry;
        assert_eq!(new_entry.generation, 1);
        assert_ne!(new_entry.slot_seed, seed_a);

        // Resume process A's continuation.
        resume_tx.send(()).unwrap();
        let a_resp = scale_a.join().unwrap();
        assert_eq!(a_resp.status, 200);

        // Old job must remain exited and NOT attached to the new entry; tracked replicas must
        // match the live jobs on the log exactly.
        assert_eq!(log.query_job(old_job).state, JobState::Exited);
        let final_entry = state_b
            .functions
            .load_entry_fresh(1, "collide")
            .unwrap()
            .unwrap()
            .entry;
        assert_eq!(final_entry.slot_seed, new_entry.slot_seed);
        assert!(final_entry.revisions[&1].pending_slots.is_empty());
        let tracked: Vec<JobId> = final_entry.revisions[&1]
            .replicas
            .iter()
            .map(|r| r.job_id)
            .collect();
        assert!(!tracked.contains(&old_job));
        assert_eq!(tracked, live_fn_jobs(&log));
        assert_eq!(tracked.len(), 1);
    }

    #[test]
    fn background_poll_finishes_pending_slot_without_requests() {
        let log = rvisor_infra_log::SharedShardLog::new(rvisor_infra_log::ShardLog::in_memory(
            0,
            rvisor_protocol::LeaderTerm(1),
        ));
        let _worker = InProcessWorker::start(log.clone(), true);
        let backing = Arc::new(MemoryFunctionBacking::new());
        let state = make_test_api_state(log.clone(), backing.clone());

        let _entry = seed_pending_slot_entry(&backing, 1, "fn-bg-poll", 1, false);
        assert!(live_fn_jobs(&log).is_empty());

        state
            .functions
            .start_poll_loop(Some(Arc::downgrade(&state)), Duration::from_millis(20));

        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            let loaded = state
                .functions
                .load_entry_fresh(1, "fn-bg-poll")
                .unwrap()
                .unwrap()
                .entry;
            let live = live_fn_jobs(&log);
            if loaded.revisions[&1].pending_slots.is_empty()
                && loaded.revisions[&1].replicas.len() == 1
                && live == vec![loaded.revisions[&1].replicas[0].job_id]
            {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "background poll did not resolve pending slot before deadline"
            );
            thread::sleep(Duration::from_millis(15));
        }
        state.functions.shutdown();
    }

    struct PauseAfterPendingCas {
        inner: Arc<MemoryFunctionBacking>,
        target_pending: Vec<u64>,
        paused_tx: Mutex<Option<std::sync::mpsc::Sender<()>>>,
        resume_rx: Mutex<Option<std::sync::mpsc::Receiver<()>>>,
    }

    impl FunctionStoreBacking for PauseAfterPendingCas {
        fn load_all(&self) -> Result<Vec<(String, Vec<u8>)>, FunctionBackingError> {
            self.inner.load_all()
        }

        fn get(&self, key: &str) -> Result<Option<Vec<u8>>, FunctionBackingError> {
            self.inner.get(key)
        }

        fn cas(
            &self,
            key: &str,
            expected: Option<&[u8]>,
            new_value: Option<&[u8]>,
        ) -> Result<(), FunctionBackingError> {
            self.inner.cas(key, expected, new_value)?;
            if let Some(bytes) = new_value
                && let Ok(entry) = decode_entry(bytes)
                && entry
                    .revisions
                    .get(&1)
                    .is_some_and(|r| r.pending_slots == self.target_pending)
            {
                if let Some(tx) = self.paused_tx.lock().unwrap().take() {
                    let _ = tx.send(());
                }
                if let Some(rx) = self.resume_rx.lock().unwrap().take() {
                    let _ = rx.recv();
                }
            }
            Ok(())
        }
    }

    struct PauseBeforeFirstCas {
        inner: Arc<MemoryFunctionBacking>,
        paused_tx: Mutex<Option<std::sync::mpsc::Sender<()>>>,
        resume_rx: Mutex<Option<std::sync::mpsc::Receiver<()>>>,
    }

    impl FunctionStoreBacking for PauseBeforeFirstCas {
        fn load_all(&self) -> Result<Vec<(String, Vec<u8>)>, FunctionBackingError> {
            self.inner.load_all()
        }

        fn get(&self, key: &str) -> Result<Option<Vec<u8>>, FunctionBackingError> {
            self.inner.get(key)
        }

        fn cas(
            &self,
            key: &str,
            expected: Option<&[u8]>,
            new_value: Option<&[u8]>,
        ) -> Result<(), FunctionBackingError> {
            if let Some(tx) = self.paused_tx.lock().unwrap().take() {
                let _ = tx.send(());
            }
            if let Some(rx) = self.resume_rx.lock().unwrap().take() {
                let _ = rx.recv();
            }
            self.inner.cas(key, expected, new_value)
        }
    }

    struct PauseBeforeNthCas {
        inner: Arc<MemoryFunctionBacking>,
        target_cas: usize,
        seen: std::sync::atomic::AtomicUsize,
        paused_tx: Mutex<Option<std::sync::mpsc::Sender<()>>>,
        resume_rx: Mutex<Option<std::sync::mpsc::Receiver<()>>>,
    }

    impl FunctionStoreBacking for PauseBeforeNthCas {
        fn load_all(&self) -> Result<Vec<(String, Vec<u8>)>, FunctionBackingError> {
            self.inner.load_all()
        }

        fn get(&self, key: &str) -> Result<Option<Vec<u8>>, FunctionBackingError> {
            self.inner.get(key)
        }

        fn cas(
            &self,
            key: &str,
            expected: Option<&[u8]>,
            new_value: Option<&[u8]>,
        ) -> Result<(), FunctionBackingError> {
            let n = self.seen.fetch_add(1, Ordering::AcqRel) + 1;
            if n == self.target_cas {
                if let Some(tx) = self.paused_tx.lock().unwrap().take() {
                    let _ = tx.send(());
                }
                if let Some(rx) = self.resume_rx.lock().unwrap().take() {
                    let _ = rx.recv();
                }
            }
            self.inner.cas(key, expected, new_value)
        }
    }

    #[test]
    fn release_race_refusal_below_500_leaves_no_untracked_jobs() {
        use crate::router::TenantQuotaMode;
        use crate::tenancy::TenantRecord;
        use std::collections::BTreeSet;
        use std::sync::mpsc;

        let create_body = format!(
            r#"{{"name":"race-4xx","spec_digest":"{TEST_SPEC_HEX}","queue_object_id":801,"min_replicas":0,"max_replicas":4}}"#
        );
        let scale_body = r#"{"tenant_id":1,"name":"race-4xx","revision":1,"desired_replicas":2,"sample":{"queued":2,"in_flight":0,"oldest_queued_age_ms":0,"sampled_at_unix_ms":100}}"#;

        let log = rvisor_infra_log::SharedShardLog::new(rvisor_infra_log::ShardLog::in_memory(
            0,
            rvisor_protocol::LeaderTerm(1),
        ));
        let _worker = InProcessWorker::start(log.clone(), true);
        let shared = Arc::new(MemoryFunctionBacking::new());

        let setup_state = make_test_api_state(log.clone(), shared.clone());
        let resp = dispatch_functions(
            &test_http_req("POST", "/v1/functions", None, &create_body),
            AuthIdentity::Tenant(1),
            &setup_state,
        );
        assert_eq!(resp.status, 201);

        let (a_res_tx, a_res_rx) = mpsc::channel();
        let (a_go_tx, a_go_rx) = mpsc::channel();
        let backing_a = Arc::new(PauseAfterPendingCas {
            inner: Arc::clone(&shared),
            target_pending: vec![0, 1],
            paused_tx: Mutex::new(Some(a_res_tx)),
            resume_rx: Mutex::new(Some(a_go_rx)),
        });
        let state_a = make_test_api_state(log.clone(), backing_a);
        // Disable tenant 1 on front A so A's create is refused with 403 (< 500) before log append.
        let mut disabled = TenantRecord::new(1, "t1", TenantQuotaMode::HomeShard);
        disabled.enabled = false;
        state_a.tenants.create_tenant(disabled).unwrap();

        let (b_cas_tx, b_cas_rx) = mpsc::channel();
        let (b_go_tx, b_go_rx) = mpsc::channel();
        let backing_b = Arc::new(PauseBeforeFirstCas {
            inner: Arc::clone(&shared),
            paused_tx: Mutex::new(Some(b_cas_tx)),
            resume_rx: Mutex::new(Some(b_go_rx)),
        });
        let state_b = make_test_api_state(log.clone(), backing_b);

        let state_a_t = Arc::clone(&state_a);
        let thread_a = thread::spawn(move || {
            handle_internal_scale_function(
                &test_http_req("POST", "/v1/internal/functions/scale", None, scale_body),
                &state_a_t,
            )
        });
        a_res_rx
            .recv_timeout(Duration::from_secs(3))
            .expect("A reserved [0, 1]");

        let state_b_t = Arc::clone(&state_b);
        let thread_b = thread::spawn(move || resolve_intents(&state_b_t, 1, "race-4xx"));
        b_cas_rx
            .recv_timeout(Duration::from_secs(3))
            .expect("B created jobs for [0, 1]");
        assert_eq!(live_fn_jobs(&log).len(), 2);

        a_go_tx.send(()).unwrap();
        let resp_a = thread_a.join().unwrap();
        assert_eq!(resp_a.status, 403);
        let after_a = setup_state
            .functions
            .load_entry_fresh(1, "race-4xx")
            .unwrap()
            .unwrap()
            .entry;
        assert!(after_a.revisions[&1].pending_slots.is_empty());
        assert!(after_a.revisions[&1].replicas.is_empty());

        b_go_tx.send(()).unwrap();
        assert!(thread_b.join().unwrap().unwrap().is_some());

        let final_entry = setup_state
            .functions
            .load_entry_fresh(1, "race-4xx")
            .unwrap()
            .unwrap()
            .entry;
        assert!(final_entry.revisions[&1].pending_slots.is_empty());
        let tracked: BTreeSet<JobId> = final_entry.revisions[&1]
            .replicas
            .iter()
            .map(|r| r.job_id)
            .collect();
        let live: BTreeSet<JobId> = live_fn_jobs(&log).into_iter().collect();
        assert_eq!(live, tracked, "4xx release race left untracked live jobs");
        assert!(live.is_empty());
    }

    #[test]
    fn release_race_5xx_leaves_no_untracked_jobs() {
        use std::collections::BTreeSet;
        use std::net::TcpListener;
        use std::sync::atomic::AtomicBool;
        use std::sync::mpsc;

        let create_body = format!(
            r#"{{"name":"race-5xx","spec_digest":"{TEST_SPEC_HEX}","queue_object_id":801,"min_replicas":0,"max_replicas":4}}"#
        );
        let scale_body = r#"{"tenant_id":1,"name":"race-5xx","revision":1,"desired_replicas":2,"sample":{"queued":2,"in_flight":0,"oldest_queued_age_ms":0,"sampled_at_unix_ms":100}}"#;

        let log = rvisor_infra_log::SharedShardLog::new(rvisor_infra_log::ShardLog::in_memory(
            0,
            rvisor_protocol::LeaderTerm(1),
        ));
        let _worker = InProcessWorker::start(log.clone(), true);
        let shared = Arc::new(MemoryFunctionBacking::new());

        let setup_state = make_test_api_state(log.clone(), shared.clone());
        let resp = dispatch_functions(
            &test_http_req("POST", "/v1/functions", None, &create_body),
            AuthIdentity::Tenant(1),
            &setup_state,
        );
        assert_eq!(resp.status, 201);

        let drop_listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let drop_addr = drop_listener.local_addr().unwrap();
        drop_listener.set_nonblocking(true).unwrap();
        let drop_stop = Arc::new(AtomicBool::new(false));
        let drop_stop_t = Arc::clone(&drop_stop);
        let drop_handle = thread::spawn(move || {
            while !drop_stop_t.load(Ordering::Acquire) {
                match drop_listener.accept() {
                    Ok((stream, _)) => drop(stream),
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(2));
                    }
                    Err(_) => break,
                }
            }
        });

        let (a_res_tx, a_res_rx) = mpsc::channel();
        let (a_go_tx, a_go_rx) = mpsc::channel();
        let backing_a = Arc::new(PauseAfterPendingCas {
            inner: Arc::clone(&shared),
            target_pending: vec![0, 1],
            paused_tx: Mutex::new(Some(a_res_tx)),
            resume_rx: Mutex::new(Some(a_go_rx)),
        });
        let state_a =
            make_test_api_state_with_backend(crate::ApiBackend::RemoteLog(drop_addr), backing_a);

        let (b_cas_tx, b_cas_rx) = mpsc::channel();
        let (b_go_tx, b_go_rx) = mpsc::channel();
        let backing_b = Arc::new(PauseBeforeFirstCas {
            inner: Arc::clone(&shared),
            paused_tx: Mutex::new(Some(b_cas_tx)),
            resume_rx: Mutex::new(Some(b_go_rx)),
        });
        let state_b = make_test_api_state(log.clone(), backing_b);

        let state_a_t = Arc::clone(&state_a);
        let thread_a = thread::spawn(move || {
            handle_internal_scale_function(
                &test_http_req("POST", "/v1/internal/functions/scale", None, scale_body),
                &state_a_t,
            )
        });
        a_res_rx
            .recv_timeout(Duration::from_secs(3))
            .expect("A reserved [0, 1]");

        let state_b_t = Arc::clone(&state_b);
        let thread_b = thread::spawn(move || resolve_intents(&state_b_t, 1, "race-5xx"));
        b_cas_rx
            .recv_timeout(Duration::from_secs(3))
            .expect("B created jobs for [0, 1]");
        assert_eq!(live_fn_jobs(&log).len(), 2);

        a_go_tx.send(()).unwrap();
        let resp_a = thread_a.join().unwrap();
        assert!(resp_a.status >= 500, "expected 5xx, got {}", resp_a.status);
        let after_a = setup_state
            .functions
            .load_entry_fresh(1, "race-5xx")
            .unwrap()
            .unwrap()
            .entry;
        assert_eq!(after_a.revisions[&1].pending_slots, vec![0]);
        assert!(after_a.revisions[&1].replicas.is_empty());

        b_go_tx.send(()).unwrap();
        assert!(thread_b.join().unwrap().unwrap().is_some());

        drop_stop.store(true, Ordering::Release);
        let _ = drop_handle.join();

        let final_entry = setup_state
            .functions
            .load_entry_fresh(1, "race-5xx")
            .unwrap()
            .unwrap()
            .entry;
        assert!(final_entry.revisions[&1].pending_slots.is_empty());
        let tracked: BTreeSet<JobId> = final_entry.revisions[&1]
            .replicas
            .iter()
            .map(|r| r.job_id)
            .collect();
        let live: BTreeSet<JobId> = live_fn_jobs(&log).into_iter().collect();
        assert_eq!(live, tracked, "5xx release race left untracked live jobs");
        assert_eq!(live.len(), 1);
    }

    #[test]
    fn release_race_skip_limit_leaves_no_untracked_jobs() {
        use rvisor_protocol::{Attempt, ExitReason, ExitRecord, PlacementEpoch};
        use std::collections::BTreeSet;
        use std::sync::mpsc;

        let create_body = format!(
            r#"{{"name":"race-skip","spec_digest":"{TEST_SPEC_HEX}","queue_object_id":801,"min_replicas":0,"max_replicas":4}}"#
        );
        let scale_body = r#"{"tenant_id":1,"name":"race-skip","revision":1,"desired_replicas":2,"sample":{"queued":2,"in_flight":0,"oldest_queued_age_ms":0,"sampled_at_unix_ms":100}}"#;

        let log = rvisor_infra_log::SharedShardLog::new(rvisor_infra_log::ShardLog::in_memory(
            0,
            rvisor_protocol::LeaderTerm(1),
        ));
        let _worker = InProcessWorker::start(log.clone(), true);
        let shared = Arc::new(MemoryFunctionBacking::new());

        let setup_state = make_test_api_state(log.clone(), shared.clone());
        let resp = dispatch_functions(
            &test_http_req("POST", "/v1/functions", None, &create_body),
            AuthIdentity::Tenant(1),
            &setup_state,
        );
        assert_eq!(resp.status, 201);
        let entry = setup_state
            .functions
            .load_entry_fresh(1, "race-skip")
            .unwrap()
            .unwrap()
            .entry;

        for slot in 0..=(MAX_REPLICA_SLOT_SKIPS as u64) {
            let jid = precreate_slot_job(&setup_state, &entry, 1, slot);
            InProcessWorker::place_now(&log, jid);
            log.append_exit(
                rvisor_protocol::LeaderTerm(1),
                ExitRecord {
                    record_version: RECORD_VERSION,
                    job_id: jid,
                    reason: ExitReason::Exited,
                    worker_id: 77,
                    epoch: PlacementEpoch(1),
                    attempt: Attempt(1),
                    exit_code: 0,
                    exited_at_unix_ms: now_unix_ms(),
                    cpu_usec_total: 0,
                    mem_byte_ms_total: 0,
                },
            )
            .unwrap();
            assert_eq!(log.query_job(jid).state, JobState::Exited);
        }
        assert!(live_fn_jobs(&log).is_empty());

        let (a_res_tx, a_res_rx) = mpsc::channel();
        let (a_go_tx, a_go_rx) = mpsc::channel();
        let backing_a = Arc::new(PauseAfterPendingCas {
            inner: Arc::clone(&shared),
            target_pending: vec![8, 9],
            paused_tx: Mutex::new(Some(a_res_tx)),
            resume_rx: Mutex::new(Some(a_go_rx)),
        });
        let state_a = make_test_api_state(log.clone(), backing_a);

        let (b_cas_tx, b_cas_rx) = mpsc::channel();
        let (b_go_tx, b_go_rx) = mpsc::channel();
        let backing_b = Arc::new(PauseBeforeFirstCas {
            inner: Arc::clone(&shared),
            paused_tx: Mutex::new(Some(b_cas_tx)),
            resume_rx: Mutex::new(Some(b_go_rx)),
        });
        let state_b = make_test_api_state(log.clone(), backing_b);

        let state_a_t = Arc::clone(&state_a);
        let thread_a = thread::spawn(move || {
            handle_internal_scale_function(
                &test_http_req("POST", "/v1/internal/functions/scale", None, scale_body),
                &state_a_t,
            )
        });
        a_res_rx
            .recv_timeout(Duration::from_secs(3))
            .expect("A reserved [8, 9]");

        let state_b_t = Arc::clone(&state_b);
        let thread_b = thread::spawn(move || resolve_intents(&state_b_t, 1, "race-skip"));
        b_cas_rx
            .recv_timeout(Duration::from_secs(3))
            .expect("B created job for slot 9");
        assert_eq!(live_fn_jobs(&log).len(), 1);

        a_go_tx.send(()).unwrap();
        let resp_a = thread_a.join().unwrap();
        assert_eq!(resp_a.status, 503);
        assert!(
            resp_a
                .extra_headers
                .iter()
                .any(|(name, value)| *name == "Retry-After" && value == "1"),
            "{:?}",
            resp_a.extra_headers
        );
        let body_a = String::from_utf8(resp_a.body).unwrap();
        assert!(
            body_a.contains("replica_spawn_exhausted"),
            "unexpected body: {body_a}"
        );
        let after_a = setup_state
            .functions
            .load_entry_fresh(1, "race-skip")
            .unwrap()
            .unwrap()
            .entry;
        assert!(after_a.revisions[&1].pending_slots.is_empty());
        assert!(after_a.revisions[&1].replicas.is_empty());

        b_go_tx.send(()).unwrap();
        assert!(thread_b.join().unwrap().unwrap().is_some());

        let final_entry = setup_state
            .functions
            .load_entry_fresh(1, "race-skip")
            .unwrap()
            .unwrap()
            .entry;
        assert!(final_entry.revisions[&1].pending_slots.is_empty());
        let tracked: BTreeSet<JobId> = final_entry.revisions[&1]
            .replicas
            .iter()
            .map(|r| r.job_id)
            .collect();
        let live: BTreeSet<JobId> = live_fn_jobs(&log).into_iter().collect();
        assert_eq!(
            live, tracked,
            "skip-limit release race left untracked live jobs"
        );
        assert!(live.is_empty());
    }

    #[test]
    fn release_race_failed_orphan_terminate_records_stopping_and_resolve_finishes() {
        use crate::router::TenantQuotaMode;
        use crate::tenancy::TenantRecord;
        use std::collections::BTreeSet;
        use std::sync::mpsc;

        let create_body = format!(
            r#"{{"name":"race-term-fail","spec_digest":"{TEST_SPEC_HEX}","queue_object_id":801,"min_replicas":0,"max_replicas":4}}"#
        );
        let scale_body = r#"{"tenant_id":1,"name":"race-term-fail","revision":1,"desired_replicas":2,"sample":{"queued":2,"in_flight":0,"oldest_queued_age_ms":0,"sampled_at_unix_ms":100}}"#;

        let log = rvisor_infra_log::SharedShardLog::new(rvisor_infra_log::ShardLog::in_memory(
            0,
            rvisor_protocol::LeaderTerm(1),
        ));
        let worker = InProcessWorker::start(log.clone(), false);
        let shared = Arc::new(MemoryFunctionBacking::new());

        let setup_state = make_test_api_state(log.clone(), shared.clone());
        let resp = dispatch_functions(
            &test_http_req("POST", "/v1/functions", None, &create_body),
            AuthIdentity::Tenant(1),
            &setup_state,
        );
        assert_eq!(resp.status, 201);

        let (a_res_tx, a_res_rx) = mpsc::channel();
        let (a_go_tx, a_go_rx) = mpsc::channel();
        let backing_a = Arc::new(PauseAfterPendingCas {
            inner: Arc::clone(&shared),
            target_pending: vec![0, 1],
            paused_tx: Mutex::new(Some(a_res_tx)),
            resume_rx: Mutex::new(Some(a_go_rx)),
        });
        let state_a = make_test_api_state(log.clone(), backing_a);
        let mut disabled = TenantRecord::new(1, "t1", TenantQuotaMode::HomeShard);
        disabled.enabled = false;
        state_a.tenants.create_tenant(disabled).unwrap();

        let (b_cas_tx, b_cas_rx) = mpsc::channel();
        let (b_go_tx, b_go_rx) = mpsc::channel();
        let backing_b = Arc::new(PauseBeforeFirstCas {
            inner: Arc::clone(&shared),
            paused_tx: Mutex::new(Some(b_cas_tx)),
            resume_rx: Mutex::new(Some(b_go_rx)),
        });
        let state_b = make_test_api_state(log.clone(), backing_b);

        let state_a_t = Arc::clone(&state_a);
        let thread_a = thread::spawn(move || {
            handle_internal_scale_function(
                &test_http_req("POST", "/v1/internal/functions/scale", None, scale_body),
                &state_a_t,
            )
        });
        a_res_rx
            .recv_timeout(Duration::from_secs(3))
            .expect("A reserved [0, 1]");

        let state_b_t = Arc::clone(&state_b);
        let thread_b = thread::spawn(move || resolve_intents(&state_b_t, 1, "race-term-fail"));
        b_cas_rx
            .recv_timeout(Duration::from_secs(3))
            .expect("B created jobs for [0, 1]");
        let created = live_fn_jobs(&log);
        assert_eq!(created.len(), 2);
        for jid in &created {
            InProcessWorker::place_now(&log, *jid);
        }

        a_go_tx.send(()).unwrap();
        let resp_a = thread_a.join().unwrap();
        assert_eq!(resp_a.status, 403);
        let after_a = setup_state
            .functions
            .load_entry_fresh(1, "race-term-fail")
            .unwrap()
            .unwrap()
            .entry;
        assert!(after_a.revisions[&1].pending_slots.is_empty());
        assert!(after_a.revisions[&1].replicas.is_empty());

        // Inject one transient worker terminate failure so the first orphan stop returns Err.
        worker.fail_next_terminates.store(1, Ordering::Release);
        b_go_tx.send(()).unwrap();
        let res_b = thread_b.join().unwrap();

        // The failed orphan stop must be recorded on rev 1 as stopping && !terminate_delivered,
        // while the second orphan (whose terminate succeeded) needs no record.
        let after_b = setup_state
            .functions
            .load_entry_fresh(1, "race-term-fail")
            .unwrap()
            .unwrap()
            .entry;
        assert!(after_b.revisions[&1].pending_slots.is_empty());
        let live_after_b: BTreeSet<JobId> = live_fn_jobs(&log).into_iter().collect();
        let tracked_after_b: BTreeSet<JobId> = after_b.revisions[&1]
            .replicas
            .iter()
            .map(|r| r.job_id)
            .collect();
        assert_eq!(
            live_after_b, tracked_after_b,
            "failed orphan terminate left untracked live job"
        );
        assert_eq!(after_b.revisions[&1].replicas.len(), 1);
        let recorded = after_b.revisions[&1].replicas[0];
        assert!(recorded.stopping);
        assert!(!recorded.terminate_delivered);
        assert!(res_b.is_err(), "expected transient terminate error from B");
        assert_eq!(worker.fail_next_terminates.load(Ordering::Acquire), 0);

        // One subsequent resolve_intents terminates and removes the recorded stopping orphan.
        let resolved = resolve_intents(&setup_state, 1, "race-term-fail")
            .expect("resolve_intents finishes recorded stopping orphan")
            .expect("entry still present");
        assert!(resolved.entry.revisions[&1].pending_slots.is_empty());
        assert!(resolved.entry.revisions[&1].replicas.is_empty());
        assert!(
            live_fn_jobs(&log).is_empty(),
            "live job remained on log after resolve_intents"
        );
    }

    #[test]
    fn release_race_deleted_entry_retries_orphan_terminate_once() {
        use crate::router::TenantQuotaMode;
        use crate::tenancy::TenantRecord;
        use std::sync::mpsc;

        // Run the release race with the entry deleted before B's cleanup runs.
        let run_deleted_case = |name: &str, fail_count: usize| {
            let create_body = format!(
                r#"{{"name":"{name}","spec_digest":"{TEST_SPEC_HEX}","queue_object_id":802,"min_replicas":0,"max_replicas":4}}"#
            );
            let scale_body = format!(
                r#"{{"tenant_id":1,"name":"{name}","revision":1,"desired_replicas":1,"sample":{{"queued":1,"in_flight":0,"oldest_queued_age_ms":0,"sampled_at_unix_ms":100}}}}"#
            );

            let log = rvisor_infra_log::SharedShardLog::new(rvisor_infra_log::ShardLog::in_memory(
                0,
                rvisor_protocol::LeaderTerm(1),
            ));
            let worker = InProcessWorker::start(log.clone(), false);
            let shared = Arc::new(MemoryFunctionBacking::new());

            let setup_state = make_test_api_state(log.clone(), shared.clone());
            let resp = dispatch_functions(
                &test_http_req("POST", "/v1/functions", None, &create_body),
                AuthIdentity::Tenant(1),
                &setup_state,
            );
            assert_eq!(resp.status, 201);

            let (a_res_tx, a_res_rx) = mpsc::channel();
            let (a_go_tx, a_go_rx) = mpsc::channel();
            let backing_a = Arc::new(PauseAfterPendingCas {
                inner: Arc::clone(&shared),
                target_pending: vec![0],
                paused_tx: Mutex::new(Some(a_res_tx)),
                resume_rx: Mutex::new(Some(a_go_rx)),
            });
            let state_a = make_test_api_state(log.clone(), backing_a);
            let mut disabled = TenantRecord::new(1, "t1", TenantQuotaMode::HomeShard);
            disabled.enabled = false;
            state_a.tenants.create_tenant(disabled).unwrap();

            let (b_cas_tx, b_cas_rx) = mpsc::channel();
            let (b_go_tx, b_go_rx) = mpsc::channel();
            let backing_b = Arc::new(PauseBeforeFirstCas {
                inner: Arc::clone(&shared),
                paused_tx: Mutex::new(Some(b_cas_tx)),
                resume_rx: Mutex::new(Some(b_go_rx)),
            });
            let state_b = make_test_api_state(log.clone(), backing_b);

            let state_a_t = Arc::clone(&state_a);
            let scale_body_t = scale_body.clone();
            let thread_a = thread::spawn(move || {
                handle_internal_scale_function(
                    &test_http_req("POST", "/v1/internal/functions/scale", None, &scale_body_t),
                    &state_a_t,
                )
            });
            a_res_rx
                .recv_timeout(Duration::from_secs(3))
                .expect("A reserved [0]");

            let state_b_t = Arc::clone(&state_b);
            let name_t = name.to_owned();
            let thread_b = thread::spawn(move || resolve_intents(&state_b_t, 1, &name_t));
            b_cas_rx
                .recv_timeout(Duration::from_secs(3))
                .expect("B created job for [0]");
            let created = live_fn_jobs(&log);
            assert_eq!(created.len(), 1);
            let orphan_job = created[0];
            InProcessWorker::place_now(&log, orphan_job);

            // A hits 403 and releases [0], then the Function is deleted before B's CAS runs.
            a_go_tx.send(()).unwrap();
            assert_eq!(thread_a.join().unwrap().status, 403);
            let del_resp = dispatch_functions(
                &test_http_req("DELETE", &format!("/v1/functions/{name}"), None, ""),
                AuthIdentity::Tenant(1),
                &setup_state,
            );
            assert_eq!(del_resp.status, 200);
            assert!(
                setup_state
                    .functions
                    .load_entry_fresh(1, name)
                    .unwrap()
                    .is_none()
            );

            worker
                .fail_next_terminates
                .store(fail_count, Ordering::Release);
            b_go_tx.send(()).unwrap();
            let res_b = thread_b.join().unwrap().expect("resolve_intents Ok(None)");
            assert!(res_b.is_none());

            let attempts = worker.terminates_received.lock().unwrap().clone();
            let remaining = live_fn_jobs(&log);
            (orphan_job, attempts, remaining)
        };

        // Entry deleted, first terminate fails, retry succeeds: 2 attempts made and nothing left.
        let (job_ok, attempts_ok, remaining_ok) = run_deleted_case("race-del-retry-ok", 1);
        assert_eq!(attempts_ok, vec![job_ok, job_ok]);
        assert!(
            remaining_ok.is_empty(),
            "second terminate attempt should have stopped orphan"
        );

        // Remaining bound: entry deleted and both terminate attempts fail — there is nowhere to
        // record the stop, so the orphan remains live untracked after the second attempt returns.
        let (job_fail, attempts_fail, remaining_fail) = run_deleted_case("race-del-retry-fail", 2);
        assert_eq!(attempts_fail, vec![job_fail, job_fail]);
        assert_eq!(remaining_fail, vec![job_fail]);
    }

    #[test]
    fn retire_current_with_pending_slots_returns_400_without_stopping() {
        use std::collections::BTreeSet;

        let log = rvisor_infra_log::SharedShardLog::new(rvisor_infra_log::ShardLog::in_memory(
            0,
            rvisor_protocol::LeaderTerm(1),
        ));
        let worker = InProcessWorker::start(log.clone(), true);
        let backing = Arc::new(MemoryFunctionBacking::new());
        let state = make_test_api_state(log.clone(), backing.clone());

        let mut entry = seed_pending_slot_entry(&backing, 1, "retire-cur", 2, false);
        let raw0 = backing
            .get(&function_store_key(1, "retire-cur"))
            .unwrap()
            .unwrap();
        let rev1 = entry.revisions.get_mut(&1).unwrap();
        rev1.pending_slots = vec![0, 1];
        rev1.next_replica_slot = 2;
        let raw1 = encode_entry(&entry).unwrap();
        backing
            .cas(
                &function_store_key(1, "retire-cur"),
                Some(&raw0),
                Some(&raw1),
            )
            .unwrap();

        let j0 = precreate_slot_job(&state, &entry, 1, 0);
        let j1 = precreate_slot_job(&state, &entry, 1, 1);
        InProcessWorker::place_now(&log, j0);
        InProcessWorker::place_now(&log, j1);

        let resp = dispatch_functions(
            &test_http_req("DELETE", "/v1/functions/retire-cur/revisions/1", None, ""),
            AuthIdentity::Tenant(1),
            &state,
        );
        assert_eq!(resp.status, 400);
        assert!(
            worker.terminates_received.lock().unwrap().is_empty(),
            "retiring current revision must not terminate any replica"
        );
        let live: BTreeSet<JobId> = live_fn_jobs(&log).into_iter().collect();
        assert_eq!(live, BTreeSet::from([j0, j1]));
        let stored = state
            .functions
            .load_entry_fresh(1, "retire-cur")
            .unwrap()
            .unwrap()
            .entry;
        assert_eq!(stored.revisions[&1].pending_slots, vec![0, 1]);
    }

    #[test]
    fn retire_racing_rollback_to_same_revision_never_kills_rollback_replicas() {
        use std::collections::BTreeSet;
        use std::sync::atomic::AtomicUsize;
        use std::sync::mpsc;

        struct PauseBeforeRev1StoppingCas {
            inner: Arc<MemoryFunctionBacking>,
            paused_tx: Mutex<Option<mpsc::Sender<()>>>,
            resume_rx: Mutex<Option<mpsc::Receiver<()>>>,
        }

        impl FunctionStoreBacking for PauseBeforeRev1StoppingCas {
            fn load_all(&self) -> Result<Vec<(String, Vec<u8>)>, FunctionBackingError> {
                self.inner.load_all()
            }
            fn get(&self, key: &str) -> Result<Option<Vec<u8>>, FunctionBackingError> {
                self.inner.get(key)
            }
            fn cas(
                &self,
                key: &str,
                expected: Option<&[u8]>,
                new_value: Option<&[u8]>,
            ) -> Result<(), FunctionBackingError> {
                if let Some(bytes) = new_value
                    && let Ok(entry) = decode_entry(bytes)
                    && entry
                        .revisions
                        .get(&1)
                        .is_some_and(|r| r.replicas.iter().any(|rep| rep.stopping))
                {
                    if let Some(tx) = self.paused_tx.lock().unwrap().take() {
                        let _ = tx.send(());
                    }
                    if let Some(rx) = self.resume_rx.lock().unwrap().take() {
                        let _ = rx.recv();
                    }
                }
                self.inner.cas(key, expected, new_value)
            }
        }

        let log = rvisor_infra_log::SharedShardLog::new(rvisor_infra_log::ShardLog::in_memory(
            0,
            rvisor_protocol::LeaderTerm(1),
        ));
        let worker = InProcessWorker::start(log.clone(), true);
        let shared = Arc::new(MemoryFunctionBacking::new());
        let setup_state = make_test_api_state(log.clone(), shared.clone());

        let create_body = format!(
            r#"{{"name":"retire-rb","spec_digest":"{TEST_SPEC_HEX}","queue_object_id":901,"min_replicas":2,"max_replicas":4}}"#
        );
        assert_eq!(
            dispatch_functions(
                &test_http_req("POST", "/v1/functions", None, &create_body),
                AuthIdentity::Tenant(1),
                &setup_state,
            )
            .status,
            201
        );
        let patch_body = format!(
            r#"{{"spec_digest":"{}","queue_object_id":902}}"#,
            "bb".repeat(32)
        );
        assert_eq!(
            dispatch_functions(
                &test_http_req("PATCH", "/v1/functions/retire-rb", None, &patch_body),
                AuthIdentity::Tenant(1),
                &setup_state,
            )
            .status,
            200
        );

        let (a_paused_tx, a_paused_rx) = mpsc::channel();
        let (a_go_tx, a_go_rx) = mpsc::channel();
        let backing_a = Arc::new(PauseBeforeNthCas {
            inner: Arc::clone(&shared),
            target_cas: 2,
            seen: AtomicUsize::new(0),
            paused_tx: Mutex::new(Some(a_paused_tx)),
            resume_rx: Mutex::new(Some(a_go_rx)),
        });
        let state_a = make_test_api_state(log.clone(), backing_a);
        let state_a_t = Arc::clone(&state_a);
        let rb_thread = thread::spawn(move || {
            dispatch_functions(
                &test_http_req(
                    "POST",
                    "/v1/functions/retire-rb/rollback",
                    None,
                    r#"{"revision":1}"#,
                ),
                AuthIdentity::Tenant(1),
                &state_a_t,
            )
        });
        a_paused_rx
            .recv_timeout(Duration::from_secs(3))
            .expect("rollback reached Step (c)");
        assert_eq!(live_fn_jobs(&log).len(), 2);

        let (b_paused_tx, b_paused_rx) = mpsc::channel();
        let (b_go_tx, b_go_rx) = mpsc::channel();
        let backing_b = Arc::new(PauseBeforeRev1StoppingCas {
            inner: Arc::clone(&shared),
            paused_tx: Mutex::new(Some(b_paused_tx)),
            resume_rx: Mutex::new(Some(b_go_rx)),
        });
        let state_b = make_test_api_state(log.clone(), backing_b);
        let retire_thread = thread::spawn(move || {
            let resp = dispatch_functions(
                &test_http_req("DELETE", "/v1/functions/retire-rb/revisions/1", None, ""),
                AuthIdentity::Tenant(1),
                &state_b,
            );
            drop(state_b);
            resp
        });
        let b_hit_stopping_cas = b_paused_rx.recv_timeout(Duration::from_secs(3)).is_ok();

        a_go_tx.send(()).unwrap();
        let rb_resp = rb_thread.join().unwrap();

        let _ = b_go_tx.send(());
        let retire_resp = retire_thread.join().unwrap();

        assert!(
            b_hit_stopping_cas,
            "retire must reach stopping CAS after attach"
        );
        assert_eq!(rb_resp.status, 200);
        assert_eq!(retire_resp.status, 400);
        assert!(
            worker.terminates_received.lock().unwrap().is_empty(),
            "retire racing rollback must not terminate rollback's replicas"
        );
        let final_entry = setup_state
            .functions
            .load_entry_fresh(1, "retire-rb")
            .unwrap()
            .unwrap()
            .entry;
        assert_eq!(final_entry.current.revision, 1);
        let rev1 = &final_entry.revisions[&1];
        assert!(rev1.pending_slots.is_empty());
        assert_eq!(rev1.replicas.len(), 2);
        assert!(rev1.replicas.iter().all(|r| !r.stopping));
        let tracked: BTreeSet<JobId> = rev1.replicas.iter().map(|r| r.job_id).collect();
        let live: BTreeSet<JobId> = live_fn_jobs(&log).into_iter().collect();
        assert_eq!(live, tracked);
    }

    #[test]
    fn rollback_to_draining_revision_with_concurrent_resolve_intents_keeps_both_replicas() {
        use std::collections::BTreeSet;
        use std::sync::atomic::AtomicUsize;
        use std::sync::mpsc;

        let log = rvisor_infra_log::SharedShardLog::new(rvisor_infra_log::ShardLog::in_memory(
            0,
            rvisor_protocol::LeaderTerm(1),
        ));
        let worker = InProcessWorker::start(log.clone(), true);
        let shared = Arc::new(MemoryFunctionBacking::new());
        let state_b = make_test_api_state(log.clone(), shared.clone());

        // Create rev 1 (desired=0, replicas=[]) and PATCH to rev 2 with min_replicas=2.
        let create_body = format!(
            r#"{{"name":"rb-min2","spec_digest":"{TEST_SPEC_HEX}","queue_object_id":911,"min_replicas":2,"max_replicas":4}}"#
        );
        assert_eq!(
            dispatch_functions(
                &test_http_req("POST", "/v1/functions", None, &create_body),
                AuthIdentity::Tenant(1),
                &state_b,
            )
            .status,
            201
        );
        let patch_body = format!(
            r#"{{"spec_digest":"{}","queue_object_id":912}}"#,
            "cc".repeat(32)
        );
        assert_eq!(
            dispatch_functions(
                &test_http_req("PATCH", "/v1/functions/rb-min2", None, &patch_body),
                AuthIdentity::Tenant(1),
                &state_b,
            )
            .status,
            200
        );

        let (paused_tx, paused_rx) = mpsc::channel();
        let (go_tx, go_rx) = mpsc::channel();
        // CAS #1 = Step (a) reservation on A; CAS #2 = Step (c) finalize on A.
        let backing_a = Arc::new(PauseBeforeNthCas {
            inner: Arc::clone(&shared),
            target_cas: 2,
            seen: AtomicUsize::new(0),
            paused_tx: Mutex::new(Some(paused_tx)),
            resume_rx: Mutex::new(Some(go_rx)),
        });
        let state_a = make_test_api_state(log.clone(), backing_a);
        let state_a_t = Arc::clone(&state_a);
        let rb_thread = thread::spawn(move || {
            dispatch_functions(
                &test_http_req(
                    "POST",
                    "/v1/functions/rb-min2/rollback",
                    None,
                    r#"{"revision":1}"#,
                ),
                AuthIdentity::Tenant(1),
                &state_a_t,
            )
        });
        paused_rx
            .recv_timeout(Duration::from_secs(3))
            .expect("rollback paused between reservation and final CAS");

        // Reservation must already carry desired_replicas = 2 alongside pending_slots = [0, 1].
        let mid_entry = state_b
            .functions
            .load_entry_fresh(1, "rb-min2")
            .unwrap()
            .unwrap()
            .entry;
        assert_eq!(mid_entry.revisions[&1].desired_replicas, 2);
        assert_eq!(mid_entry.revisions[&1].pending_slots, vec![0, 1]);
        assert_eq!(live_fn_jobs(&log).len(), 2);

        // Concurrent resolve_intents from process B attaches both replicas and stops nothing.
        let resolved = resolve_intents(&state_b, 1, "rb-min2")
            .expect("resolve_intents succeeds")
            .expect("entry present");
        assert!(resolved.entry.revisions[&1].pending_slots.is_empty());
        assert_eq!(resolved.entry.revisions[&1].replicas.len(), 2);
        assert!(worker.terminates_received.lock().unwrap().is_empty());

        // Resume rollback to completion.
        go_tx.send(()).unwrap();
        let resp = rb_thread.join().unwrap();
        assert_eq!(resp.status, 200);
        assert!(worker.terminates_received.lock().unwrap().is_empty());

        let final_entry = state_b
            .functions
            .load_entry_fresh(1, "rb-min2")
            .unwrap()
            .unwrap()
            .entry;
        assert_eq!(final_entry.current.revision, 1);
        let rev1 = &final_entry.revisions[&1];
        assert_eq!(rev1.desired_replicas, 2);
        assert!(rev1.pending_slots.is_empty());
        assert_eq!(rev1.replicas.len(), 2);
        assert!(rev1.replicas.iter().all(|r| !r.stopping));
        let tracked: BTreeSet<JobId> = rev1.replicas.iter().map(|r| r.job_id).collect();
        let live: BTreeSet<JobId> = live_fn_jobs(&log).into_iter().collect();
        assert_eq!(live, tracked);
    }

    #[test]
    fn delete_interrupted_after_first_cas_finishes_via_poll_shows_desired_zero_and_retries_cleanly()
    {
        use std::sync::atomic::AtomicBool;

        // Commits the first CAS to `inner` and then simulates an immediate crash/interruption
        // before the handler can send any terminate RPC or Step (c) delete CAS.
        struct CommitFirstCasThenFail {
            inner: Arc<MemoryFunctionBacking>,
            failed_once: AtomicBool,
        }

        impl FunctionStoreBacking for CommitFirstCasThenFail {
            fn load_all(&self) -> Result<Vec<(String, Vec<u8>)>, FunctionBackingError> {
                self.inner.load_all()
            }
            fn get(&self, key: &str) -> Result<Option<Vec<u8>>, FunctionBackingError> {
                self.inner.get(key)
            }
            fn cas(
                &self,
                key: &str,
                expected: Option<&[u8]>,
                new_value: Option<&[u8]>,
            ) -> Result<(), FunctionBackingError> {
                self.inner.cas(key, expected, new_value)?;
                if !self.failed_once.swap(true, Ordering::AcqRel) {
                    return Err(FunctionBackingError::Unavailable(
                        "interrupted right after first CAS".to_owned(),
                    ));
                }
                Ok(())
            }
        }

        let log = rvisor_infra_log::SharedShardLog::new(rvisor_infra_log::ShardLog::in_memory(
            0,
            rvisor_protocol::LeaderTerm(1),
        ));
        let worker = InProcessWorker::start(log.clone(), true);
        let shared = Arc::new(MemoryFunctionBacking::new());
        let state_b = make_test_api_state(log.clone(), shared.clone());

        let create_body = format!(
            r#"{{"name":"del-int","spec_digest":"{TEST_SPEC_HEX}","queue_object_id":921,"min_replicas":0,"max_replicas":4}}"#
        );
        assert_eq!(
            dispatch_functions(
                &test_http_req("POST", "/v1/functions", None, &create_body),
                AuthIdentity::Tenant(1),
                &state_b,
            )
            .status,
            201
        );
        let scale_resp = handle_internal_scale_function(
            &test_http_req(
                "POST",
                "/v1/internal/functions/scale",
                None,
                r#"{"tenant_id":1,"name":"del-int","revision":1,"desired_replicas":2,"sample":{"queued":2,"in_flight":0,"oldest_queued_age_ms":0,"sampled_at_unix_ms":100}}"#,
            ),
            &state_b,
        );
        assert_eq!(scale_resp.status, 200);
        assert_eq!(live_fn_jobs(&log).len(), 2);

        // Process A starts DELETE and is interrupted right after its first CAS commits.
        let backing_a = Arc::new(CommitFirstCasThenFail {
            inner: Arc::clone(&shared),
            failed_once: AtomicBool::new(false),
        });
        let state_a = make_test_api_state(log.clone(), backing_a);
        let del_a = dispatch_functions(
            &test_http_req("DELETE", "/v1/functions/del-int", None, ""),
            AuthIdentity::Tenant(1),
            &state_a,
        );
        assert_eq!(del_a.status, 503);
        assert!(
            worker.terminates_received.lock().unwrap().is_empty(),
            "interrupted delete must not have sent terminates yet"
        );
        assert_eq!(live_fn_jobs(&log).len(), 2);

        // Process B's background poll finishes the stored stopping marks.
        state_b
            .functions
            .start_poll_loop(Some(Arc::downgrade(&state_b)), Duration::from_millis(20));
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            let entry = state_b
                .functions
                .load_entry_fresh(1, "del-int")
                .unwrap()
                .expect("entry remains scaled to zero until repeated DELETE")
                .entry;
            if live_fn_jobs(&log).is_empty() && !entry.has_unresolved_intents() {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "second process poll did not finish stops from interrupted delete"
            );
            thread::sleep(Duration::from_millis(15));
        }
        assert_eq!(worker.terminates_received.lock().unwrap().len(), 2);

        // A GET in between shows the function still exists with desired = 0.
        let get_resp = dispatch_functions(
            &test_http_req("GET", "/v1/functions/del-int", None, ""),
            AuthIdentity::Tenant(1),
            &state_b,
        );
        assert_eq!(get_resp.status, 200);
        let status_resp = dispatch_functions(
            &test_http_req("GET", "/v1/functions/del-int/status", None, ""),
            AuthIdentity::Tenant(1),
            &state_b,
        );
        assert_eq!(status_resp.status, 200);
        let status_json = crate::json::parse_json(std::str::from_utf8(&status_resp.body).unwrap())
            .expect("valid status JSON");
        let revs = status_json
            .as_object()
            .unwrap()
            .get("revisions")
            .unwrap()
            .as_array()
            .unwrap();
        assert_eq!(revs.len(), 1);
        let rev_obj = revs[0].as_object().unwrap();
        assert_eq!(rev_obj.get("desired").and_then(JsonValue::as_u64), Some(0));
        assert_eq!(rev_obj.get("starting").and_then(JsonValue::as_u64), Some(0));
        assert_eq!(rev_obj.get("ready").and_then(JsonValue::as_u64), Some(0));
        assert_eq!(rev_obj.get("stopping").and_then(JsonValue::as_u64), Some(0));

        // Repeated DELETE removes the entry cleanly.
        let del_b = dispatch_functions(
            &test_http_req("DELETE", "/v1/functions/del-int", None, ""),
            AuthIdentity::Tenant(1),
            &state_b,
        );
        assert_eq!(del_b.status, 200);
        assert!(
            state_b
                .functions
                .load_entry_fresh(1, "del-int")
                .unwrap()
                .is_none()
        );
        assert!(live_fn_jobs(&log).is_empty());

        state_b.functions.shutdown();
    }

    #[test]
    fn scale_up_and_rollback_persist_pending_slots_before_creating_log_jobs() {
        use rvisor_infra_log::rpc::{ControlMessage, read_control_frame, write_control_frame};
        use std::net::TcpListener;
        use std::sync::atomic::AtomicBool;

        #[derive(Clone, Debug, Eq, PartialEq)]
        enum OrderEvent {
            CasPendingSlots { rev: u64, slots: Vec<u64> },
            LogCreate { pending_durable_in_backing: bool },
        }

        struct RecordingBacking {
            inner: Arc<MemoryFunctionBacking>,
            events: Arc<Mutex<Vec<OrderEvent>>>,
        }

        impl FunctionStoreBacking for RecordingBacking {
            fn load_all(&self) -> Result<Vec<(String, Vec<u8>)>, FunctionBackingError> {
                self.inner.load_all()
            }
            fn get(&self, key: &str) -> Result<Option<Vec<u8>>, FunctionBackingError> {
                self.inner.get(key)
            }
            fn cas(
                &self,
                key: &str,
                expected: Option<&[u8]>,
                new_value: Option<&[u8]>,
            ) -> Result<(), FunctionBackingError> {
                self.inner.cas(key, expected, new_value)?;
                if let Some(bytes) = new_value
                    && let Ok(next_entry) = decode_entry(bytes)
                {
                    let prev_entry = expected.and_then(|b| decode_entry(b).ok());
                    for (&rev_num, rev) in &next_entry.revisions {
                        if !rev.pending_slots.is_empty() {
                            let prev_pending = prev_entry
                                .as_ref()
                                .and_then(|e| e.revisions.get(&rev_num))
                                .map(|r| r.pending_slots.as_slice())
                                .unwrap_or(&[]);
                            if prev_pending != rev.pending_slots.as_slice() {
                                self.events
                                    .lock()
                                    .unwrap()
                                    .push(OrderEvent::CasPendingSlots {
                                        rev: rev_num,
                                        slots: rev.pending_slots.clone(),
                                    });
                            }
                        }
                    }
                }
                Ok(())
            }
        }

        struct RecordingLogProxy {
            addr: std::net::SocketAddr,
            stop: Arc<AtomicBool>,
            handle: Option<JoinHandle<()>>,
        }

        impl RecordingLogProxy {
            fn start(
                log: rvisor_infra_log::SharedShardLog,
                backing_inner: Arc<MemoryFunctionBacking>,
                key: String,
                events: Arc<Mutex<Vec<OrderEvent>>>,
            ) -> Self {
                let listener = TcpListener::bind("127.0.0.1:0").unwrap();
                let addr = listener.local_addr().unwrap();
                listener.set_nonblocking(true).unwrap();
                let stop = Arc::new(AtomicBool::new(false));
                let stop_t = Arc::clone(&stop);
                let handle = thread::spawn(move || {
                    let mut workers = Vec::new();
                    while !stop_t.load(Ordering::Acquire) {
                        match listener.accept() {
                            Ok((mut stream, _)) => {
                                let _ = stream.set_nonblocking(false);
                                let _ = stream.set_read_timeout(Some(Duration::from_millis(20)));
                                let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
                                let stop_c = Arc::clone(&stop_t);
                                let log_c = log.clone();
                                let backing_c = Arc::clone(&backing_inner);
                                let key_c = key.clone();
                                let events_c = Arc::clone(&events);
                                workers.push(thread::spawn(move || {
                                    while !stop_c.load(Ordering::Acquire) {
                                        match read_control_frame(&mut stream) {
                                            Ok((hdr, msg)) => {
                                                if matches!(
                                                    msg,
                                                    ControlMessage::AppendCreate { .. }
                                                ) {
                                                    let pending_durable_in_backing = backing_c
                                                        .get(&key_c)
                                                        .ok()
                                                        .flatten()
                                                        .and_then(|b| decode_entry(&b).ok())
                                                        .is_some_and(|e| {
                                                            e.revisions.values().any(|r| {
                                                                !r.pending_slots.is_empty()
                                                            })
                                                        });
                                                    events_c.lock().unwrap().push(
                                                        OrderEvent::LogCreate {
                                                            pending_durable_in_backing,
                                                        },
                                                    );
                                                }
                                                let Ok(reply) = log_c.handle_control_message(msg)
                                                else {
                                                    break;
                                                };
                                                if write_control_frame(
                                                    &mut stream,
                                                    hdr.correlation_id,
                                                    &reply,
                                                )
                                                .is_err()
                                                {
                                                    break;
                                                }
                                            }
                                            Err(rvisor_infra_log::rpc::RpcError::Io(ref e))
                                                if matches!(
                                                    e.kind(),
                                                    std::io::ErrorKind::WouldBlock
                                                        | std::io::ErrorKind::TimedOut
                                                ) =>
                                            {
                                                continue;
                                            }
                                            Err(_) => break,
                                        }
                                    }
                                }));
                            }
                            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                                thread::sleep(Duration::from_millis(2));
                            }
                            Err(_) => break,
                        }
                    }
                    for w in workers {
                        let _ = w.join();
                    }
                });
                Self {
                    addr,
                    stop,
                    handle: Some(handle),
                }
            }
        }

        impl Drop for RecordingLogProxy {
            fn drop(&mut self) {
                self.stop.store(true, Ordering::Release);
                if let Some(h) = self.handle.take() {
                    let _ = h.join();
                }
            }
        }

        let log = rvisor_infra_log::SharedShardLog::new(rvisor_infra_log::ShardLog::in_memory(
            0,
            rvisor_protocol::LeaderTerm(1),
        ));
        let _worker = InProcessWorker::start(log.clone(), true);
        let shared = Arc::new(MemoryFunctionBacking::new());
        let events = Arc::new(Mutex::new(Vec::new()));
        let proxy = RecordingLogProxy::start(
            log.clone(),
            Arc::clone(&shared),
            function_store_key(1, "order-fn"),
            Arc::clone(&events),
        );
        let backing = Arc::new(RecordingBacking {
            inner: Arc::clone(&shared),
            events: Arc::clone(&events),
        });
        let state =
            make_test_api_state_with_backend(crate::ApiBackend::RemoteLog(proxy.addr), backing);

        let create_body = format!(
            r#"{{"name":"order-fn","spec_digest":"{TEST_SPEC_HEX}","queue_object_id":931,"min_replicas":0,"max_replicas":4}}"#
        );
        assert_eq!(
            dispatch_functions(
                &test_http_req("POST", "/v1/functions", None, &create_body),
                AuthIdentity::Tenant(1),
                &state,
            )
            .status,
            201
        );

        // 1. Scale-up: CAS adding pending_slots must strictly precede AppendCreate on the log.
        let scale_up = handle_internal_scale_function(
            &test_http_req(
                "POST",
                "/v1/internal/functions/scale",
                None,
                r#"{"tenant_id":1,"name":"order-fn","revision":1,"desired_replicas":1,"sample":{"queued":1,"in_flight":0,"oldest_queued_age_ms":0,"sampled_at_unix_ms":100}}"#,
            ),
            &state,
        );
        assert_eq!(scale_up.status, 200);
        {
            let recorded = events.lock().unwrap();
            assert_eq!(
                recorded.as_slice(),
                &[
                    OrderEvent::CasPendingSlots {
                        rev: 1,
                        slots: vec![0],
                    },
                    OrderEvent::LogCreate {
                        pending_durable_in_backing: true,
                    },
                ],
                "scale-up must persist pending_slots via CAS before creating log job"
            );
        }

        // 2. Rollback to draining rev 1 with min_replicas = 1: same ordering invariant.
        let patch_body = format!(
            r#"{{"spec_digest":"{}","queue_object_id":932,"min_replicas":1}}"#,
            "dd".repeat(32)
        );
        assert_eq!(
            dispatch_functions(
                &test_http_req("PATCH", "/v1/functions/order-fn", None, &patch_body),
                AuthIdentity::Tenant(1),
                &state,
            )
            .status,
            200
        );
        let scale_down = handle_internal_scale_function(
            &test_http_req(
                "POST",
                "/v1/internal/functions/scale",
                None,
                r#"{"tenant_id":1,"name":"order-fn","revision":1,"desired_replicas":0,"sample":{"queued":0,"in_flight":0,"oldest_queued_age_ms":0,"sampled_at_unix_ms":101}}"#,
            ),
            &state,
        );
        assert_eq!(scale_down.status, 200);
        events.lock().unwrap().clear();

        let rb = dispatch_functions(
            &test_http_req(
                "POST",
                "/v1/functions/order-fn/rollback",
                None,
                r#"{"revision":1}"#,
            ),
            AuthIdentity::Tenant(1),
            &state,
        );
        assert_eq!(rb.status, 200);
        {
            let recorded = events.lock().unwrap();
            assert_eq!(
                recorded.as_slice(),
                &[
                    OrderEvent::CasPendingSlots {
                        rev: 1,
                        slots: vec![1],
                    },
                    OrderEvent::LogCreate {
                        pending_durable_in_backing: true,
                    },
                ],
                "rollback must persist pending_slots via CAS before creating log job"
            );
        }
    }

    #[test]
    fn admission_hot_path_avoids_store_writes_and_op_lock_on_warm_and_429() {
        use std::sync::atomic::AtomicUsize;

        struct CountingBacking {
            inner: MemoryFunctionBacking,
            cas_writes: Arc<AtomicUsize>,
        }

        impl FunctionStoreBacking for CountingBacking {
            fn load_all(&self) -> Result<Vec<(String, Vec<u8>)>, FunctionBackingError> {
                self.inner.load_all()
            }
            fn get(&self, key: &str) -> Result<Option<Vec<u8>>, FunctionBackingError> {
                self.inner.get(key)
            }
            fn cas(
                &self,
                key: &str,
                expected: Option<&[u8]>,
                new_value: Option<&[u8]>,
            ) -> Result<(), FunctionBackingError> {
                self.cas_writes.fetch_add(1, Ordering::AcqRel);
                self.inner.cas(key, expected, new_value)
            }
        }

        let log = rvisor_infra_log::SharedShardLog::new(rvisor_infra_log::ShardLog::in_memory(
            0,
            rvisor_protocol::LeaderTerm(1),
        ));
        let _worker = InProcessWorker::start(log.clone(), false);
        let cas_writes = Arc::new(AtomicUsize::new(0));
        let backing = Arc::new(CountingBacking {
            inner: MemoryFunctionBacking::new(),
            cas_writes: Arc::clone(&cas_writes),
        });

        let base_ms = 1_700_000_000_000u64;
        let clock = Arc::new(AtomicU64::new(base_ms));
        let clock_fn = Arc::clone(&clock);
        let mut state = Arc::try_unwrap(make_test_api_state(log.clone(), backing))
            .ok()
            .expect("unique test ApiState");
        state.admission_hold = Duration::from_secs(20); // hold / 4 = 5_000 ms
        state.clock = Some(Arc::new(move || clock_fn.load(Ordering::Acquire)));
        let state = Arc::new(state);

        let create_body = format!(
            r#"{{"name":"hot-fn","spec_digest":"{TEST_SPEC_HEX}","queue_object_id":951,"min_replicas":0,"max_replicas":4,"max_queued":20}}"#
        );
        assert_eq!(
            dispatch_functions(
                &test_http_req("POST", "/v1/functions", None, &create_body),
                AuthIdentity::Tenant(1),
                &state,
            )
            .status,
            201
        );

        // Scale to 1 ready replica and seed a fresh sample (queued = 4).
        let scale_body = format!(
            r#"{{"tenant_id":1,"name":"hot-fn","revision":1,"desired_replicas":1,"sample":{{"queued":4,"in_flight":0,"oldest_queued_age_ms":0,"sampled_at_unix_ms":{base_ms}}}}}"#
        );
        assert_eq!(
            handle_internal_scale_function(
                &test_http_req("POST", "/v1/internal/functions/scale", None, &scale_body),
                &state,
            )
            .status,
            200
        );
        let rep = live_fn_jobs(&log)[0];
        InProcessWorker::place_now(&log, rep);

        // Reset write counter and run warm admissions inside hold / 4 (5_000 ms):
        // first warm admission writes the hold; the rest inside hold / 4 make 0 writes.
        cas_writes.store(0, Ordering::Release);
        for step in 0..=10u64 {
            clock.store(base_ms + step * 500, Ordering::Release);
            let resp = dispatch_functions(
                &test_http_req(
                    "POST",
                    "/v1/functions/hot-fn/admissions",
                    None,
                    r#"{"count":1}"#,
                ),
                AuthIdentity::Tenant(1),
                &state,
            );
            assert_eq!(resp.status, 200);
        }
        assert_eq!(
            cas_writes.load(Ordering::Acquire),
            1,
            "11 warm admissions inside hold/4 must perform exactly 1 store write"
        );

        // 429 queue_full leaves the store write count unchanged (0 writes).
        // Estimated depth is 4 + 11 = 15, max_queued = 20 -> count 6 exceeds cap.
        let writes_before_429 = cas_writes.load(Ordering::Acquire);
        let refused = dispatch_functions(
            &test_http_req(
                "POST",
                "/v1/functions/hot-fn/admissions",
                None,
                r#"{"count":6}"#,
            ),
            AuthIdentity::Tenant(1),
            &state,
        );
        assert_eq!(refused.status, 429);
        assert_eq!(
            cas_writes.load(Ordering::Acquire),
            writes_before_429,
            "429 queue_full must perform 0 store writes"
        );

        // Once the hold would advance by more than hold / 4 (> 5_000 ms), one write refreshes it.
        clock.store(base_ms + 5_001, Ordering::Release);
        let refreshed = dispatch_functions(
            &test_http_req(
                "POST",
                "/v1/functions/hot-fn/admissions",
                None,
                r#"{"count":1}"#,
            ),
            AuthIdentity::Tenant(1),
            &state,
        );
        assert_eq!(refreshed.status, 200);
        assert_eq!(
            cas_writes.load(Ordering::Acquire),
            writes_before_429 + 1,
            "warm admission past hold/4 must refresh the hold with 1 write"
        );

        // Another warm admission inside hold/4 of the refreshed hold writes nothing, and neither
        // warm no-write nor 429 acquires the per-function op lock.
        clock.store(base_ms + 7_000, Ordering::Release);
        let writes_before_lock_test = cas_writes.load(Ordering::Acquire);
        let op_lock = state.functions.lock_function(1, "hot-fn");
        let _held_guard = op_lock.lock().unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let state_bg = Arc::clone(&state);
        let bg = thread::spawn(move || {
            let ok = dispatch_functions(
                &test_http_req(
                    "POST",
                    "/v1/functions/hot-fn/admissions",
                    None,
                    r#"{"count":1}"#,
                ),
                AuthIdentity::Tenant(1),
                &state_bg,
            );
            let full = dispatch_functions(
                &test_http_req(
                    "POST",
                    "/v1/functions/hot-fn/admissions",
                    None,
                    r#"{"count":10}"#,
                ),
                AuthIdentity::Tenant(1),
                &state_bg,
            );
            let _ = tx.send((ok.status, full.status));
        });
        let (ok_st, full_st) = rx
            .recv_timeout(Duration::from_secs(2))
            .expect("warm no-write and 429 admissions must not block on per-function op lock");
        drop(_held_guard);
        bg.join().unwrap();
        assert_eq!(ok_st, 200);
        assert_eq!(full_st, 429);
        assert_eq!(
            cas_writes.load(Ordering::Acquire),
            writes_before_lock_test,
            "lock-free warm no-write and 429 must perform 0 store writes"
        );

        // Deploy rev 2, reject on rev 2, roll back to rev 1: per-process counters remain in status.
        let patch_body = format!(
            r#"{{"spec_digest":"{}","queue_object_id":952}}"#,
            "cc".repeat(32)
        );
        assert_eq!(
            dispatch_functions(
                &test_http_req("PATCH", "/v1/functions/hot-fn", None, &patch_body),
                AuthIdentity::Tenant(1),
                &state,
            )
            .status,
            200
        );
        let scale_v2 = format!(
            r#"{{"tenant_id":1,"name":"hot-fn","revision":2,"desired_replicas":0,"sample":{{"queued":20,"in_flight":0,"oldest_queued_age_ms":0,"sampled_at_unix_ms":{}}}}}"#,
            base_ms + 7_000
        );
        assert_eq!(
            handle_internal_scale_function(
                &test_http_req("POST", "/v1/internal/functions/scale", None, &scale_v2),
                &state,
            )
            .status,
            200
        );
        assert_eq!(
            dispatch_functions(
                &test_http_req(
                    "POST",
                    "/v1/functions/hot-fn/admissions",
                    None,
                    r#"{"count":3}"#,
                ),
                AuthIdentity::Tenant(1),
                &state,
            )
            .status,
            429
        );
        assert_eq!(
            dispatch_functions(
                &test_http_req(
                    "POST",
                    "/v1/functions/hot-fn/rollback",
                    None,
                    r#"{"revision":1}"#,
                ),
                AuthIdentity::Tenant(1),
                &state,
            )
            .status,
            200
        );

        let st_resp = dispatch_functions(
            &test_http_req("GET", "/v1/functions/hot-fn/status", None, ""),
            AuthIdentity::Tenant(1),
            &state,
        );
        assert_eq!(st_resp.status, 200);
        let st_json = crate::json::parse_json(std::str::from_utf8(&st_resp.body).unwrap()).unwrap();
        let revs = st_json
            .as_object()
            .unwrap()
            .get("revisions")
            .unwrap()
            .as_array()
            .unwrap();
        let rev1 = revs
            .iter()
            .find(|r| {
                r.as_object()
                    .unwrap()
                    .get("revision")
                    .and_then(JsonValue::as_u64)
                    == Some(1)
            })
            .unwrap()
            .as_object()
            .unwrap();
        let rev2 = revs
            .iter()
            .find(|r| {
                r.as_object()
                    .unwrap()
                    .get("revision")
                    .and_then(JsonValue::as_u64)
                    == Some(2)
            })
            .unwrap()
            .as_object()
            .unwrap();
        // rev1: 11 + 1 + 1 = 13 accepted; 6 + 10 = 16 rejected. rev2: 0 accepted; 3 rejected.
        assert_eq!(rev1.get("accepted").and_then(JsonValue::as_u64), Some(13));
        assert_eq!(rev1.get("rejected").and_then(JsonValue::as_u64), Some(16));
        assert_eq!(rev2.get("accepted").and_then(JsonValue::as_u64), Some(0));
        assert_eq!(rev2.get("rejected").and_then(JsonValue::as_u64), Some(3));
    }

    #[test]
    fn later_sync_skips_undecodable_v1_entry_logs_once_loads_others_and_answers_non_retryable_error()
     {
        let log = rvisor_infra_log::SharedShardLog::new(rvisor_infra_log::ShardLog::in_memory(
            0,
            rvisor_protocol::LeaderTerm(1),
        ));
        let backing = Arc::new(MemoryFunctionBacking::new());
        let state = make_test_api_state(log, backing.clone());

        // Create one valid function first.
        let create_good = format!(
            r#"{{"name":"good-fn","spec_digest":"{TEST_SPEC_HEX}","queue_object_id":961}}"#
        );
        assert_eq!(
            dispatch_functions(
                &test_http_req("POST", "/v1/functions", None, &create_good),
                AuthIdentity::Tenant(1),
                &state,
            )
            .status,
            201
        );

        // Inject a forged v1 entry alongside a second valid v2 entry directly into the backing.
        let good_raw = backing.get("1/good-fn").unwrap().unwrap();
        let mut v1_raw = good_raw.clone();
        v1_raw[4..6].copy_from_slice(&1u16.to_le_bytes());
        backing
            .cas("1/bad-v1-fn", None, Some(&v1_raw))
            .expect("insert v1 entry");

        let mut good2_entry = decode_entry(&good_raw).unwrap();
        good2_entry.current.name = "good-fn-2".to_owned();
        good2_entry.current.queue_object_id = 962;
        good2_entry
            .revisions
            .get_mut(&1)
            .unwrap()
            .meta
            .queue_object_id = 962;
        let good2_raw = encode_entry(&good2_entry).unwrap();
        backing
            .cas("1/good-fn-2", None, Some(&good2_raw))
            .expect("insert second v2 entry");

        // Poll multiple times: sync must succeed (not degraded), skip the v1 key, log once, and load others.
        for _ in 0..3 {
            assert!(
                state.functions.poll_now(),
                "later sync with an undecodable entry must still succeed for other entries"
            );
        }
        assert_eq!(
            state.functions.undecodable_log_count(),
            1,
            "undecodable entry must be logged once per key, not once per sync"
        );
        assert!(
            state.functions.stale_cache_age_ms().is_none(),
            "reachable store with an undecodable entry must not degrade the cache"
        );

        // Other entries load and serve 200 without cache-age header.
        let get_good2 = dispatch_functions(
            &test_http_req("GET", "/v1/functions/good-fn-2", None, ""),
            AuthIdentity::Tenant(1),
            &state,
        );
        assert_eq!(get_good2.status, 200);
        assert!(
            !get_good2
                .extra_headers
                .iter()
                .any(|(k, _)| k.eq_ignore_ascii_case(FUNCTION_CACHE_AGE_HEADER)),
            "healthy cache must not attach cache-age header"
        );

        // Every request for the undecodable function answers a non-retryable 500 naming the cause
        // (not 503 function_store_unavailable, no Retry-After header).
        let responses = [
            (
                "GET",
                dispatch_functions(
                    &test_http_req("GET", "/v1/functions/bad-v1-fn", None, ""),
                    AuthIdentity::Tenant(1),
                    &state,
                ),
            ),
            (
                "GET /status",
                dispatch_functions(
                    &test_http_req("GET", "/v1/functions/bad-v1-fn/status", None, ""),
                    AuthIdentity::Tenant(1),
                    &state,
                ),
            ),
            (
                "POST /admissions",
                dispatch_functions(
                    &test_http_req(
                        "POST",
                        "/v1/functions/bad-v1-fn/admissions",
                        None,
                        r#"{"count":1}"#,
                    ),
                    AuthIdentity::Tenant(1),
                    &state,
                ),
            ),
            (
                "PATCH",
                dispatch_functions(
                    &test_http_req(
                        "PATCH",
                        "/v1/functions/bad-v1-fn",
                        None,
                        r#"{"min_replicas":1}"#,
                    ),
                    AuthIdentity::Tenant(1),
                    &state,
                ),
            ),
            (
                "POST /scale",
                handle_internal_scale_function(
                    &test_http_req(
                        "POST",
                        "/v1/internal/functions/scale",
                        None,
                        r#"{"tenant_id":1,"name":"bad-v1-fn","revision":1,"desired_replicas":0,"sample":{"queued":0,"in_flight":0,"oldest_queued_age_ms":0,"sampled_at_unix_ms":100}}"#,
                    ),
                    &state,
                ),
            ),
        ];
        for (label, resp) in responses {
            let body = String::from_utf8_lossy(&resp.body);
            assert_eq!(
                resp.status, 500,
                "{label} on undecodable v1 entry must return non-retryable 500, got {}: {body}",
                resp.status
            );
            assert!(
                !resp
                    .extra_headers
                    .iter()
                    .any(|(k, _)| k.eq_ignore_ascii_case("retry-after")),
                "{label} must not attach Retry-After on non-retryable decode error"
            );
            assert!(
                !body.contains("function_store_unavailable"),
                "{label} must not report function_store_unavailable: {body}"
            );
            assert!(
                body.contains("1/bad-v1-fn"),
                "{label} must name undecodable key `1/bad-v1-fn`: {body}"
            );
            assert!(
                body.contains("version 1"),
                "{label} must name version found (1): {body}"
            );
        }
        assert!(state.functions.poll_now());
        assert_eq!(
            state.functions.undecodable_log_count(),
            1,
            "repeated requests and syncs must keep a single log line per undecodable key"
        );

        // Cross-tenant lookup still returns 404 (no existence oracle).
        let other_tenant = dispatch_functions(
            &test_http_req("GET", "/v1/functions/bad-v1-fn", None, ""),
            AuthIdentity::Tenant(2),
            &state,
        );
        assert_eq!(other_tenant.status, 404);
    }

    struct FastAdmissionHookGuard;

    impl FastAdmissionHookGuard {
        fn install(hook: FastAdmissionHook) -> Self {
            FAST_ADMISSION_HOOK.with(|slot| {
                *slot.borrow_mut() = Some(hook);
            });
            Self
        }
    }

    impl Drop for FastAdmissionHookGuard {
        fn drop(&mut self) {
            FAST_ADMISSION_HOOK.with(|slot| {
                *slot.borrow_mut() = None;
            });
        }
    }

    #[test]
    fn warm_and_fast_429_admissions_revalidate_cache_before_recording() {
        let log = rvisor_infra_log::SharedShardLog::new(rvisor_infra_log::ShardLog::in_memory(
            0,
            rvisor_protocol::LeaderTerm(1),
        ));
        let worker = InProcessWorker::start(log.clone(), false);
        let backing = Arc::new(MemoryFunctionBacking::new());
        let base_ms = 1_700_000_000_000u64;
        let clock = Arc::new(AtomicU64::new(base_ms));
        let clock_fn = Arc::clone(&clock);
        let mut state = Arc::try_unwrap(make_test_api_state(log.clone(), backing))
            .ok()
            .expect("unique test ApiState");
        state.admission_hold = Duration::from_secs(20); // hold / 4 = 5_000 ms
        state.clock = Some(Arc::new(move || clock_fn.load(Ordering::Acquire)));
        let state = Arc::new(state);

        // Helper: create a function, scale rev 1 to 1 ready replica, and run one warm admission
        // to populate the hold so the next admission inside hold/4 hits the lock-free warm path.
        let setup_warm_fn = |name: &str, queue_id: u64| {
            let create_body = format!(
                r#"{{"name":"{name}","spec_digest":"{TEST_SPEC_HEX}","queue_object_id":{queue_id},"min_replicas":0,"max_replicas":4}}"#
            );
            assert_eq!(
                dispatch_functions(
                    &test_http_req("POST", "/v1/functions", None, &create_body),
                    AuthIdentity::Tenant(1),
                    &state,
                )
                .status,
                201
            );
            let before_jobs: BTreeSet<JobId> = live_fn_jobs(&log).into_iter().collect();
            let scale_body = format!(
                r#"{{"tenant_id":1,"name":"{name}","revision":1,"desired_replicas":1,"sample":{{"queued":0,"in_flight":0,"oldest_queued_age_ms":0,"sampled_at_unix_ms":{base_ms}}}}}"#
            );
            assert_eq!(
                handle_internal_scale_function(
                    &test_http_req("POST", "/v1/internal/functions/scale", None, &scale_body),
                    &state,
                )
                .status,
                200
            );
            let new_job = live_fn_jobs(&log)
                .into_iter()
                .find(|id| !before_jobs.contains(id))
                .expect("spawned replica");
            InProcessWorker::place_now(&log, new_job);
            clock.store(base_ms, Ordering::Release);
            let warm_seed = dispatch_functions(
                &test_http_req(
                    "POST",
                    &format!("/v1/functions/{name}/admissions"),
                    None,
                    r#"{"count":1}"#,
                ),
                AuthIdentity::Tenant(1),
                &state,
            );
            assert_eq!(warm_seed.status, 200);
            assert!(state.functions.has_admission_counter(1, name, 1));
            new_job
        };

        // Case 1: DELETE /v1/functions/<name> completes between replica query and warm re-validation.
        setup_warm_fn("race-del", 971);
        clock.store(base_ms + 500, Ordering::Release);
        {
            let hook_ran = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let hook_ran_c = Arc::clone(&hook_ran);
            let state_c = Arc::clone(&state);
            let _guard = FastAdmissionHookGuard::install(Box::new(move |point| {
                if point == FastAdmissionHookPoint::BeforeWarmRevalidate {
                    hook_ran_c.store(true, Ordering::Release);
                    let del = dispatch_functions(
                        &test_http_req("DELETE", "/v1/functions/race-del", None, ""),
                        AuthIdentity::Tenant(1),
                        &state_c,
                    );
                    assert_eq!(del.status, 200);
                    assert!(!state_c.functions.has_any_admission_counter(1, "race-del"));
                }
            }));
            let resp = dispatch_functions(
                &test_http_req(
                    "POST",
                    "/v1/functions/race-del/admissions",
                    None,
                    r#"{"count":1}"#,
                ),
                AuthIdentity::Tenant(1),
                &state,
            );
            assert!(hook_ran.load(Ordering::Acquire), "warm hook must run");
            assert_eq!(
                resp.status,
                404,
                "warm admission racing delete must answer 404, got {}: {}",
                resp.status,
                String::from_utf8_lossy(&resp.body)
            );
        }
        assert!(
            !state.functions.has_any_admission_counter(1, "race-del"),
            "deleted function must not have resurrected admission counters"
        );
        assert!(
            !state.functions.has_any_last_sample(1, "race-del"),
            "deleted function must not retain last_samples"
        );

        // Case 2: PATCH to rev 2 + DELETE /revisions/1 completes between replica query and re-validation.
        setup_warm_fn("race-retire", 972);
        clock.store(base_ms + 500, Ordering::Release);
        {
            let hook_ran = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let hook_ran_c = Arc::clone(&hook_ran);
            let state_c = Arc::clone(&state);
            let _guard = FastAdmissionHookGuard::install(Box::new(move |point| {
                if point == FastAdmissionHookPoint::BeforeWarmRevalidate {
                    hook_ran_c.store(true, Ordering::Release);
                    let patch_body = format!(
                        r#"{{"spec_digest":"{}","queue_object_id":973}}"#,
                        "dd".repeat(32)
                    );
                    assert_eq!(
                        dispatch_functions(
                            &test_http_req(
                                "PATCH",
                                "/v1/functions/race-retire",
                                None,
                                &patch_body,
                            ),
                            AuthIdentity::Tenant(1),
                            &state_c,
                        )
                        .status,
                        200
                    );
                    assert_eq!(
                        dispatch_functions(
                            &test_http_req(
                                "DELETE",
                                "/v1/functions/race-retire/revisions/1",
                                None,
                                "",
                            ),
                            AuthIdentity::Tenant(1),
                            &state_c,
                        )
                        .status,
                        200
                    );
                    assert!(!state_c.functions.has_admission_counter(1, "race-retire", 1));
                }
            }));
            let resp = dispatch_functions(
                &test_http_req(
                    "POST",
                    "/v1/functions/race-retire/admissions",
                    None,
                    r#"{"count":1}"#,
                ),
                AuthIdentity::Tenant(1),
                &state,
            );
            assert!(hook_ran.load(Ordering::Acquire), "warm hook must run");
            assert_eq!(resp.status, 200);
            let json = crate::json::parse_json(std::str::from_utf8(&resp.body).unwrap()).unwrap();
            let obj = json.as_object().unwrap();
            assert_eq!(
                obj.get("revision").and_then(JsonValue::as_u64),
                Some(2),
                "admission racing rev-1 retirement must fall through to current rev 2: {:?}",
                String::from_utf8_lossy(&resp.body)
            );
            assert_eq!(
                obj.get("queue_object_id").and_then(JsonValue::as_u64),
                Some(973)
            );
            assert_eq!(
                obj.get("ready_replicas").and_then(JsonValue::as_u64),
                Some(0)
            );
            assert_eq!(
                obj.get("starting_replicas").and_then(JsonValue::as_u64),
                Some(1)
            );
        }
        assert!(
            !state.functions.has_admission_counter(1, "race-retire", 1),
            "retired revision 1 must not have resurrected admission counters"
        );
        assert_eq!(
            state.functions.get_admission_counters(1, "race-retire", 2),
            (1, 0)
        );

        // Case 3: Fast-path 429 racing local DELETE must not record `rejected` or answer 429.
        let create_429 = format!(
            r#"{{"name":"race-429","spec_digest":"{TEST_SPEC_HEX}","queue_object_id":974,"min_replicas":0,"max_replicas":4,"max_queued":5}}"#
        );
        assert_eq!(
            dispatch_functions(
                &test_http_req("POST", "/v1/functions", None, &create_429),
                AuthIdentity::Tenant(1),
                &state,
            )
            .status,
            201
        );
        clock.store(base_ms, Ordering::Release);
        let scale_429 = format!(
            r#"{{"tenant_id":1,"name":"race-429","revision":1,"desired_replicas":0,"sample":{{"queued":5,"in_flight":0,"oldest_queued_age_ms":0,"sampled_at_unix_ms":{base_ms}}}}}"#
        );
        assert_eq!(
            handle_internal_scale_function(
                &test_http_req("POST", "/v1/internal/functions/scale", None, &scale_429),
                &state,
            )
            .status,
            200
        );
        {
            let hook_ran = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let hook_ran_c = Arc::clone(&hook_ran);
            let state_c = Arc::clone(&state);
            let _guard = FastAdmissionHookGuard::install(Box::new(move |point| {
                if point == FastAdmissionHookPoint::BeforeFastReject {
                    hook_ran_c.store(true, Ordering::Release);
                    assert_eq!(
                        dispatch_functions(
                            &test_http_req("DELETE", "/v1/functions/race-429", None, ""),
                            AuthIdentity::Tenant(1),
                            &state_c,
                        )
                        .status,
                        200
                    );
                }
            }));
            let resp = dispatch_functions(
                &test_http_req(
                    "POST",
                    "/v1/functions/race-429/admissions",
                    None,
                    r#"{"count":1}"#,
                ),
                AuthIdentity::Tenant(1),
                &state,
            );
            assert!(hook_ran.load(Ordering::Acquire), "fast-429 hook must run");
            assert_eq!(
                resp.status,
                404,
                "fast-path 429 racing delete must answer 404, got {}: {}",
                resp.status,
                String::from_utf8_lossy(&resp.body)
            );
        }
        assert!(
            !state.functions.has_any_admission_counter(1, "race-429"),
            "fast-path 429 for deleted function must record nothing in rejected"
        );

        // Case 4: DELETE + re-CREATE of the same name (new generation) between query and re-validation.
        setup_warm_fn("race-recreate", 975);
        clock.store(base_ms + 500, Ordering::Release);
        {
            let hook_ran = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let hook_ran_c = Arc::clone(&hook_ran);
            let state_c = Arc::clone(&state);
            let _guard = FastAdmissionHookGuard::install(Box::new(move |point| {
                if point == FastAdmissionHookPoint::BeforeWarmRevalidate {
                    hook_ran_c.store(true, Ordering::Release);
                    assert_eq!(
                        dispatch_functions(
                            &test_http_req("DELETE", "/v1/functions/race-recreate", None, ""),
                            AuthIdentity::Tenant(1),
                            &state_c,
                        )
                        .status,
                        200
                    );
                    let recreate = format!(
                        r#"{{"name":"race-recreate","spec_digest":"{TEST_SPEC_HEX}","queue_object_id":976,"min_replicas":0,"max_replicas":4}}"#
                    );
                    assert_eq!(
                        dispatch_functions(
                            &test_http_req("POST", "/v1/functions", None, &recreate),
                            AuthIdentity::Tenant(1),
                            &state_c,
                        )
                        .status,
                        201
                    );
                }
            }));
            let resp = dispatch_functions(
                &test_http_req(
                    "POST",
                    "/v1/functions/race-recreate/admissions",
                    None,
                    r#"{"count":1}"#,
                ),
                AuthIdentity::Tenant(1),
                &state,
            );
            assert!(hook_ran.load(Ordering::Acquire), "recreate hook must run");
            assert_eq!(resp.status, 200);
            let json = crate::json::parse_json(std::str::from_utf8(&resp.body).unwrap()).unwrap();
            let obj = json.as_object().unwrap();
            assert_eq!(
                obj.get("queue_object_id").and_then(JsonValue::as_u64),
                Some(976),
                "admission racing delete+recreate must serve the new generation"
            );
            assert_eq!(
                obj.get("ready_replicas").and_then(JsonValue::as_u64),
                Some(0)
            );
            assert_eq!(
                obj.get("starting_replicas").and_then(JsonValue::as_u64),
                Some(1)
            );
        }

        // Case 5: Replica marked stopping (still running on log) between query and re-validation.
        setup_warm_fn("race-stopping", 977);
        // Step past hold expiry so scale(desired=0) marks the replica stopping.
        // Fail the first terminate so the replica remains tracked with stopping=true and still live on log.
        clock.store(base_ms + 30_000, Ordering::Release);
        // First refresh hold via warm admission at t = base_ms + 30_000, then test stopping with
        // a second admission at base_ms + 30_500 where the hook advances clock past hold and scales to 0.
        assert_eq!(
            dispatch_functions(
                &test_http_req(
                    "POST",
                    "/v1/functions/race-stopping/admissions",
                    None,
                    r#"{"count":1}"#,
                ),
                AuthIdentity::Tenant(1),
                &state,
            )
            .status,
            200
        );
        clock.store(base_ms + 30_500, Ordering::Release);
        {
            let hook_ran = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let hook_ran_c = Arc::clone(&hook_ran);
            let state_c = Arc::clone(&state);
            let clock_c = Arc::clone(&clock);
            let fail_next = Arc::clone(&worker.fail_next_terminates);
            let _guard = FastAdmissionHookGuard::install(Box::new(move |point| {
                if point == FastAdmissionHookPoint::BeforeWarmRevalidate {
                    hook_ran_c.store(true, Ordering::Release);
                    // Advance past hold so scale(desired=0) is not held and marks replica stopping.
                    clock_c.store(base_ms + 60_000, Ordering::Release);
                    fail_next.store(1, Ordering::Release);
                    let scale_down = format!(
                        r#"{{"tenant_id":1,"name":"race-stopping","revision":1,"desired_replicas":0,"sample":{{"queued":0,"in_flight":0,"oldest_queued_age_ms":0,"sampled_at_unix_ms":{}}}}}"#,
                        base_ms + 60_000
                    );
                    let sc = handle_internal_scale_function(
                        &test_http_req("POST", "/v1/internal/functions/scale", None, &scale_down),
                        &state_c,
                    );
                    // Terminate delivery failed once (502), leaving the replica marked stopping=true in cache.
                    assert_eq!(sc.status, 502);
                }
            }));
            let resp = dispatch_functions(
                &test_http_req(
                    "POST",
                    "/v1/functions/race-stopping/admissions",
                    None,
                    r#"{"count":1}"#,
                ),
                AuthIdentity::Tenant(1),
                &state,
            );
            assert!(hook_ran.load(Ordering::Acquire), "stopping hook must run");
            assert_eq!(resp.status, 200);
            let json = crate::json::parse_json(std::str::from_utf8(&resp.body).unwrap()).unwrap();
            let obj = json.as_object().unwrap();
            assert_eq!(
                obj.get("ready_replicas").and_then(JsonValue::as_u64),
                Some(0),
                "admission must not report a stopping replica as ready"
            );
            assert_eq!(
                obj.get("starting_replicas").and_then(JsonValue::as_u64),
                Some(1),
                "admission must fall through and start a replacement replica"
            );
        }
    }

    #[test]
    fn in_memory_maps_prune_on_sync_after_remote_delete_and_retire() {
        use std::sync::atomic::AtomicBool;

        struct ToggleLoadBacking {
            inner: Arc<MemoryFunctionBacking>,
            fail_load_all: Arc<AtomicBool>,
        }

        impl FunctionStoreBacking for ToggleLoadBacking {
            fn load_all(&self) -> Result<Vec<(String, Vec<u8>)>, FunctionBackingError> {
                if self.fail_load_all.load(Ordering::Acquire) {
                    return Err(FunctionBackingError::Unavailable("injected outage".into()));
                }
                self.inner.load_all()
            }
            fn get(&self, key: &str) -> Result<Option<Vec<u8>>, FunctionBackingError> {
                self.inner.get(key)
            }
            fn cas(
                &self,
                key: &str,
                expected: Option<&[u8]>,
                new_value: Option<&[u8]>,
            ) -> Result<(), FunctionBackingError> {
                self.inner.cas(key, expected, new_value)
            }
        }

        let log = rvisor_infra_log::SharedShardLog::new(rvisor_infra_log::ShardLog::in_memory(
            0,
            rvisor_protocol::LeaderTerm(1),
        ));
        let _worker = InProcessWorker::start(log.clone(), false);
        let shared = Arc::new(MemoryFunctionBacking::new());
        let fail_load_a = Arc::new(AtomicBool::new(false));
        let backing_a = Arc::new(ToggleLoadBacking {
            inner: Arc::clone(&shared),
            fail_load_all: Arc::clone(&fail_load_a),
        });
        let front_a = make_test_api_state(log.clone(), backing_a);
        let front_b = make_test_api_state(log.clone(), shared);

        // Create two functions on front A, scale + admit both so front A populates
        // `last_samples` and `admission_counters`.
        for (name, queue_id) in [("gone-fn", 981u64), ("keep-fn", 982u64)] {
            let create = format!(
                r#"{{"name":"{name}","spec_digest":"{TEST_SPEC_HEX}","queue_object_id":{queue_id},"min_replicas":0,"max_replicas":4}}"#
            );
            assert_eq!(
                dispatch_functions(
                    &test_http_req("POST", "/v1/functions", None, &create),
                    AuthIdentity::Tenant(1),
                    &front_a,
                )
                .status,
                201
            );
            let before_jobs: BTreeSet<JobId> = live_fn_jobs(&log).into_iter().collect();
            let scale = format!(
                r#"{{"tenant_id":1,"name":"{name}","revision":1,"desired_replicas":1,"sample":{{"queued":2,"in_flight":0,"oldest_queued_age_ms":10,"sampled_at_unix_ms":1000}}}}"#
            );
            assert_eq!(
                handle_internal_scale_function(
                    &test_http_req("POST", "/v1/internal/functions/scale", None, &scale),
                    &front_a,
                )
                .status,
                200
            );
            let job = live_fn_jobs(&log)
                .into_iter()
                .find(|id| !before_jobs.contains(id))
                .expect("spawned replica");
            InProcessWorker::place_now(&log, job);
            assert_eq!(
                dispatch_functions(
                    &test_http_req(
                        "POST",
                        &format!("/v1/functions/{name}/admissions"),
                        None,
                        r#"{"count":1}"#,
                    ),
                    AuthIdentity::Tenant(1),
                    &front_a,
                )
                .status,
                200
            );
            assert!(front_a.functions.has_admission_counter(1, name, 1));
            assert!(front_a.functions.has_last_sample(1, name, 1));
        }

        // Delete `gone-fn` on front B, then sync front A: front A drops `gone-fn` from both maps
        // while keeping `keep-fn`.
        assert_eq!(
            dispatch_functions(
                &test_http_req("DELETE", "/v1/functions/gone-fn", None, ""),
                AuthIdentity::Tenant(1),
                &front_b,
            )
            .status,
            200
        );
        assert!(front_a.functions.poll_now());
        assert!(
            !front_a.functions.has_any_admission_counter(1, "gone-fn"),
            "sync after remote delete must prune admission_counters"
        );
        assert!(
            !front_a.functions.has_any_last_sample(1, "gone-fn"),
            "sync after remote delete must prune last_samples"
        );
        assert!(front_a.functions.has_admission_counter(1, "keep-fn", 1));
        assert!(front_a.functions.has_last_sample(1, "keep-fn", 1));

        // Deploy rev 2 on front B, record sample + admission on rev 2 on front A, then retire
        // rev 1 on front B and sync front A: rev 1 is pruned while rev 2 stays.
        let patch_v2 = format!(
            r#"{{"spec_digest":"{}","queue_object_id":983}}"#,
            "ee".repeat(32)
        );
        assert_eq!(
            dispatch_functions(
                &test_http_req("PATCH", "/v1/functions/keep-fn", None, &patch_v2),
                AuthIdentity::Tenant(1),
                &front_b,
            )
            .status,
            200
        );
        let scale_v2 = r#"{"tenant_id":1,"name":"keep-fn","revision":2,"desired_replicas":0,"sample":{"queued":1,"in_flight":0,"oldest_queued_age_ms":5,"sampled_at_unix_ms":2000}}"#;
        assert_eq!(
            handle_internal_scale_function(
                &test_http_req("POST", "/v1/internal/functions/scale", None, scale_v2),
                &front_a,
            )
            .status,
            200
        );
        assert_eq!(
            dispatch_functions(
                &test_http_req(
                    "POST",
                    "/v1/functions/keep-fn/admissions",
                    None,
                    r#"{"count":1}"#,
                ),
                AuthIdentity::Tenant(1),
                &front_a,
            )
            .status,
            200
        );
        assert!(front_a.functions.has_admission_counter(1, "keep-fn", 2));
        assert!(front_a.functions.has_last_sample(1, "keep-fn", 2));

        assert_eq!(
            dispatch_functions(
                &test_http_req("DELETE", "/v1/functions/keep-fn/revisions/1", None, ""),
                AuthIdentity::Tenant(1),
                &front_b,
            )
            .status,
            200
        );
        assert!(front_a.functions.poll_now());
        assert!(
            !front_a.functions.has_admission_counter(1, "keep-fn", 1),
            "sync after remote retire must prune retired revision's admission_counters"
        );
        assert!(
            !front_a.functions.has_last_sample(1, "keep-fn", 1),
            "sync after remote retire must prune retired revision's last_samples"
        );
        assert!(front_a.functions.has_admission_counter(1, "keep-fn", 2));
        assert!(front_a.functions.has_last_sample(1, "keep-fn", 2));

        // A degraded sync (backing unreachable) must NOT prune live entries.
        fail_load_a.store(true, Ordering::Release);
        assert!(!front_a.functions.poll_now());
        assert!(front_a.functions.has_admission_counter(1, "keep-fn", 2));
        assert!(front_a.functions.has_last_sample(1, "keep-fn", 2));
    }

    #[test]
    fn recreating_deleted_function_starts_with_zero_counters_and_no_sample() {
        let log = rvisor_infra_log::SharedShardLog::new(rvisor_infra_log::ShardLog::in_memory(
            0,
            rvisor_protocol::LeaderTerm(1),
        ));
        let _worker = InProcessWorker::start(log.clone(), false);
        let shared = Arc::new(MemoryFunctionBacking::new());
        let base_ms = 1_700_000_000_000u64;
        let clock = Arc::new(AtomicU64::new(base_ms));

        let make_front = || {
            let clock_fn = Arc::clone(&clock);
            let mut st = Arc::try_unwrap(make_test_api_state(log.clone(), shared.clone()))
                .ok()
                .expect("unique test ApiState");
            st.clock = Some(Arc::new(move || clock_fn.load(Ordering::Acquire)));
            Arc::new(st)
        };
        let front_a = make_front();
        let front_b = make_front();

        let seed_counters_and_sample = |front: &ApiState, queue_id: u64| {
            let create = format!(
                r#"{{"name":"reborn-fn","spec_digest":"{TEST_SPEC_HEX}","queue_object_id":{queue_id},"min_replicas":0,"max_replicas":4,"max_queued":5}}"#
            );
            assert_eq!(
                dispatch_functions(
                    &test_http_req("POST", "/v1/functions", None, &create),
                    AuthIdentity::Tenant(1),
                    front,
                )
                .status,
                201
            );
            let scale_full = format!(
                r#"{{"tenant_id":1,"name":"reborn-fn","revision":1,"desired_replicas":0,"sample":{{"queued":5,"in_flight":1,"oldest_queued_age_ms":50,"sampled_at_unix_ms":{base_ms}}}}}"#
            );
            assert_eq!(
                handle_internal_scale_function(
                    &test_http_req("POST", "/v1/internal/functions/scale", None, &scale_full),
                    front,
                )
                .status,
                200
            );
            // Trigger 1 rejection (429), then lower sample and trigger 1 acceptance (200).
            assert_eq!(
                dispatch_functions(
                    &test_http_req(
                        "POST",
                        "/v1/functions/reborn-fn/admissions",
                        None,
                        r#"{"count":1}"#,
                    ),
                    AuthIdentity::Tenant(1),
                    front,
                )
                .status,
                429
            );
            let scale_room = format!(
                r#"{{"tenant_id":1,"name":"reborn-fn","revision":1,"desired_replicas":0,"sample":{{"queued":1,"in_flight":0,"oldest_queued_age_ms":10,"sampled_at_unix_ms":{base_ms}}}}}"#
            );
            assert_eq!(
                handle_internal_scale_function(
                    &test_http_req("POST", "/v1/internal/functions/scale", None, &scale_room),
                    front,
                )
                .status,
                200
            );
            let before_jobs: BTreeSet<JobId> = live_fn_jobs(&log).into_iter().collect();
            assert_eq!(
                dispatch_functions(
                    &test_http_req(
                        "POST",
                        "/v1/functions/reborn-fn/admissions",
                        None,
                        r#"{"count":1}"#,
                    ),
                    AuthIdentity::Tenant(1),
                    front,
                )
                .status,
                200
            );
            let job = live_fn_jobs(&log)
                .into_iter()
                .find(|id| !before_jobs.contains(id))
                .expect("spawned replica");
            InProcessWorker::place_now(&log, job);
            assert_eq!(
                front.functions.get_admission_counters(1, "reborn-fn", 1),
                (1, 1)
            );
            assert!(front.functions.has_last_sample(1, "reborn-fn", 1));
        };

        let assert_status_clean = |front: &ApiState, label: &str| {
            let st_resp = dispatch_functions(
                &test_http_req("GET", "/v1/functions/reborn-fn/status", None, ""),
                AuthIdentity::Tenant(1),
                front,
            );
            assert_eq!(st_resp.status, 200, "{label}: status must succeed");
            let json =
                crate::json::parse_json(std::str::from_utf8(&st_resp.body).unwrap()).unwrap();
            let rev1 = json
                .as_object()
                .unwrap()
                .get("revisions")
                .unwrap()
                .as_array()
                .unwrap()[0]
                .as_object()
                .unwrap();
            assert_eq!(
                rev1.get("accepted").and_then(JsonValue::as_u64),
                Some(0),
                "{label}: recreated function must start with accepted=0"
            );
            assert_eq!(
                rev1.get("rejected").and_then(JsonValue::as_u64),
                Some(0),
                "{label}: recreated function must start with rejected=0"
            );
            assert_eq!(
                rev1.get("queued"),
                Some(&JsonValue::Null),
                "{label}: recreated function must start with no sample"
            );
            assert_eq!(rev1.get("sampled_at_unix_ms"), Some(&JsonValue::Null));
            assert!(!front.functions.has_any_admission_counter(1, "reborn-fn"));
            assert!(!front.functions.has_any_last_sample(1, "reborn-fn"));
        };

        // Case 1: Deleted on front B, recreated with same name on front A without syncing A first.
        seed_counters_and_sample(&front_a, 984);
        assert_eq!(
            dispatch_functions(
                &test_http_req("DELETE", "/v1/functions/reborn-fn", None, ""),
                AuthIdentity::Tenant(1),
                &front_b,
            )
            .status,
            200
        );
        // Front A has not synced yet, so stale entries are still in memory until `create_entry`.
        assert!(front_a.functions.has_any_admission_counter(1, "reborn-fn"));
        assert!(front_a.functions.has_any_last_sample(1, "reborn-fn"));
        let recreate_a = format!(
            r#"{{"name":"reborn-fn","spec_digest":"{TEST_SPEC_HEX}","queue_object_id":985,"min_replicas":0,"max_replicas":4,"max_queued":5}}"#
        );
        assert_eq!(
            dispatch_functions(
                &test_http_req("POST", "/v1/functions", None, &recreate_a),
                AuthIdentity::Tenant(1),
                &front_a,
            )
            .status,
            201
        );
        assert_status_clean(&front_a, "remote delete + local recreate");

        // Case 2: Deleted on front A and recreated on front A.
        assert_eq!(
            dispatch_functions(
                &test_http_req("DELETE", "/v1/functions/reborn-fn", None, ""),
                AuthIdentity::Tenant(1),
                &front_a,
            )
            .status,
            200
        );
        seed_counters_and_sample(&front_a, 986);
        assert_eq!(
            dispatch_functions(
                &test_http_req("DELETE", "/v1/functions/reborn-fn", None, ""),
                AuthIdentity::Tenant(1),
                &front_a,
            )
            .status,
            200
        );
        let recreate_local = format!(
            r#"{{"name":"reborn-fn","spec_digest":"{TEST_SPEC_HEX}","queue_object_id":987,"min_replicas":0,"max_replicas":4,"max_queued":5}}"#
        );
        assert_eq!(
            dispatch_functions(
                &test_http_req("POST", "/v1/functions", None, &recreate_local),
                AuthIdentity::Tenant(1),
                &front_a,
            )
            .status,
            201
        );
        assert_status_clean(&front_a, "local delete + local recreate");

        // Case 3: Deleted and recreated on front B between two syncs of front A.
        assert_eq!(
            dispatch_functions(
                &test_http_req("DELETE", "/v1/functions/reborn-fn", None, ""),
                AuthIdentity::Tenant(1),
                &front_a,
            )
            .status,
            200
        );
        seed_counters_and_sample(&front_a, 988);
        assert_eq!(
            dispatch_functions(
                &test_http_req("DELETE", "/v1/functions/reborn-fn", None, ""),
                AuthIdentity::Tenant(1),
                &front_b,
            )
            .status,
            200
        );
        let recreate_b = format!(
            r#"{{"name":"reborn-fn","spec_digest":"{TEST_SPEC_HEX}","queue_object_id":989,"min_replicas":0,"max_replicas":4,"max_queued":5}}"#
        );
        assert_eq!(
            dispatch_functions(
                &test_http_req("POST", "/v1/functions", None, &recreate_b),
                AuthIdentity::Tenant(1),
                &front_b,
            )
            .status,
            201
        );
        assert!(front_a.functions.poll_now());
        assert_status_clean(&front_a, "remote delete + remote recreate + sync");

        // Case 4: Deleted and recreated on front B; front A's first sight of the new function is
        // an admission's single-key read, before any full sync. The old queue's sample (depth 2
        // against `max_queued` 5) must not be held against the new, empty queue.
        assert_eq!(
            dispatch_functions(
                &test_http_req("DELETE", "/v1/functions/reborn-fn", None, ""),
                AuthIdentity::Tenant(1),
                &front_a,
            )
            .status,
            200
        );
        seed_counters_and_sample(&front_a, 990);
        assert_eq!(
            dispatch_functions(
                &test_http_req("DELETE", "/v1/functions/reborn-fn", None, ""),
                AuthIdentity::Tenant(1),
                &front_b,
            )
            .status,
            200
        );
        let recreate_b = format!(
            r#"{{"name":"reborn-fn","spec_digest":"{TEST_SPEC_HEX}","queue_object_id":991,"min_replicas":0,"max_replicas":4,"max_queued":5}}"#
        );
        assert_eq!(
            dispatch_functions(
                &test_http_req("POST", "/v1/functions", None, &recreate_b),
                AuthIdentity::Tenant(1),
                &front_b,
            )
            .status,
            201
        );
        let admit = |front: &ApiState| {
            dispatch_functions(
                &test_http_req(
                    "POST",
                    "/v1/functions/reborn-fn/admissions",
                    None,
                    r#"{"count":5}"#,
                ),
                AuthIdentity::Tenant(1),
                front,
            )
        };
        let resp = admit(&front_a);
        assert_eq!(
            resp.status,
            200,
            "first admission on the recreated function: {}",
            String::from_utf8_lossy(&resp.body)
        );
        assert_eq!(
            front_a.functions.get_admission_counters(1, "reborn-fn", 1),
            (5, 0)
        );
        assert!(!front_a.functions.has_any_last_sample(1, "reborn-fn"));
        // The full sync sees the same incarnation on both sides and keeps its counters.
        assert!(front_a.functions.poll_now());
        assert_eq!(
            front_a.functions.get_admission_counters(1, "reborn-fn", 1),
            (5, 0)
        );
    }
}
