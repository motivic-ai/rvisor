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

use std::collections::BTreeMap;
use std::fmt;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock, Weak};

use rvisor_infra_log::JobState;
use rvisor_protocol::{
    AffinityHint, BlobClass, BlobTag, CreateFlags, CreateMode, Digest, HashAlgorithm,
    JobCreateRequest, JobId, JobKind, JobRuntime, JobTier, PreemptionOutcome, RECORD_VERSION,
    RequestId, TenantId, TerminateStatus,
};

use crate::http::{HttpRequest, HttpResponse};
use crate::json::{JsonObject, JsonValue};
use crate::routes::{
    ApiState, DEFAULT_CPU_MILLIS, DEFAULT_DEADLINE_OFFSET_MS, DEFAULT_MEMORY_MIB,
    DEFAULT_TERMINATE_GRACE_MS, OPERATOR_TENANT_ID, RoutedCreateError, TerminateOpError,
    backend_unavailable_response, execute_terminate, generate_request_id, get_non_null,
    now_unix_ms, parse_digest, parse_json_u32, submit_routed_create, terminate_error_response,
};
use crate::routes_m5::{parse_json_body_object, require_authenticated};
use crate::tenancy::AuthIdentity;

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
            created_at_unix_ms: 0,
            updated_at_unix_ms: 0,
        }
    }

    /// Validate all record invariants.
    pub fn validate(&self) -> Result<(), FunctionPoolError> {
        validate_function_name(&self.name)?;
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
        if self.min_replicas > self.max_replicas {
            return Err(FunctionPoolError::InvalidInput(
                "`min_replicas` must be <= `max_replicas`".to_owned(),
            ));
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
}

/// Errors returned by [`FunctionPoolStore`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum FunctionPoolError {
    InvalidInput(String),
    AlreadyExists { tenant_id: TenantId, name: String },
    RevisionConflict { expected: u64, actual: Option<u64> },
    NotFound,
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
        }
    }
}

impl std::error::Error for FunctionPoolError {}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
struct TrackedReplica {
    job_id: JobId,
    stopping: bool,
}

const REPLICA_REQ_ID_DOMAIN: &[u8] = b"rvisor-fn-replica-slot-v1\0";
/// Extra iterations per spawn call for skipping exited-dedup or expired slots.
const MAX_REPLICA_SLOT_SKIPS: u32 = 8;

#[derive(Clone, Debug)]
struct StoredRevision {
    meta: FunctionRevision,
    replicas: Vec<TrackedReplica>,
    desired_replicas: u32,
    last_sample: Option<QueueSample>,
    next_replica_slot: u64,
}

impl StoredRevision {
    fn new(meta: FunctionRevision) -> Self {
        Self {
            meta,
            replicas: Vec::new(),
            desired_replicas: 0,
            last_sample: None,
            next_replica_slot: 0,
        }
    }
}

#[derive(Clone, Debug)]
struct FunctionPoolEntry {
    generation: u64,
    current: FunctionPoolRecord,
    highest_revision: u64,
    revisions: BTreeMap<u64, StoredRevision>,
}

type FunctionOpLockMap = BTreeMap<(TenantId, String), Weak<Mutex<()>>>;

/// Thread-safe, strictly tenant-scoped store of function pool definitions keyed by
/// `(TenantId, name)`.
pub struct FunctionPoolStore {
    records: RwLock<BTreeMap<(TenantId, String), FunctionPoolEntry>>,
    op_locks: Mutex<FunctionOpLockMap>,
    slot_seed: RequestId,
    next_pool_gen: AtomicU64,
}

impl Default for FunctionPoolStore {
    fn default() -> Self {
        Self::new()
    }
}

impl fmt::Debug for FunctionPoolStore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let count = self.records.read().map(|g| g.len()).unwrap_or(0);
        f.debug_struct("FunctionPoolStore")
            .field("pools", &count)
            .finish()
    }
}

impl FunctionPoolStore {
    /// Create an empty function pool store.
    pub fn new() -> Self {
        Self {
            records: RwLock::new(BTreeMap::new()),
            op_locks: Mutex::new(BTreeMap::new()),
            slot_seed: generate_request_id(),
            next_pool_gen: AtomicU64::new(1),
        }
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

        let key = (record.tenant_id, record.name.clone());
        let mut guard = self.records.write().unwrap_or_else(|e| e.into_inner());
        if guard.contains_key(&key) {
            return Err(FunctionPoolError::AlreadyExists {
                tenant_id: record.tenant_id,
                name: record.name,
            });
        }
        let initial_rev = FunctionRevision {
            revision: 1,
            image: record.image.clone(),
            spec_digest: record.spec_digest.clone(),
            queue_object_id: record.queue_object_id,
            created_at_unix_ms: record.created_at_unix_ms,
        };
        let entry = FunctionPoolEntry {
            generation: self.next_pool_gen.fetch_add(1, Ordering::Relaxed),
            current: record,
            highest_revision: 1,
            revisions: BTreeMap::from([(1, StoredRevision::new(initial_rev))]),
        };
        guard.insert(key, entry.clone());
        Ok(entry)
    }

    /// Look up one function pool owned by `tenant_id`.
    pub fn get(&self, tenant_id: TenantId, name: &str) -> Option<FunctionPoolRecord> {
        self.get_entry(tenant_id, name).map(|e| e.current)
    }

    fn get_entry(&self, tenant_id: TenantId, name: &str) -> Option<FunctionPoolEntry> {
        let guard = self.records.read().unwrap_or_else(|e| e.into_inner());
        guard.get(&(tenant_id, name.to_owned())).cloned()
    }

    /// Return all retained revisions for `(tenant_id, name)` sorted ascending by revision number.
    pub fn revisions(&self, tenant_id: TenantId, name: &str) -> Option<Vec<FunctionRevision>> {
        let guard = self.records.read().unwrap_or_else(|e| e.into_inner());
        guard
            .get(&(tenant_id, name.to_owned()))
            .map(|e| e.revisions.values().map(|r| r.meta.clone()).collect())
    }

    /// List all function pools owned by `tenant_id`, sorted deterministically by name.
    pub fn list_for_tenant(&self, tenant_id: TenantId) -> Vec<FunctionPoolRecord> {
        self.list_entries_for_tenant(tenant_id)
            .into_iter()
            .map(|e| e.current)
            .collect()
    }

    fn list_entries_for_tenant(&self, tenant_id: TenantId) -> Vec<FunctionPoolEntry> {
        let guard = self.records.read().unwrap_or_else(|e| e.into_inner());
        guard
            .iter()
            .filter(|((tid, _), _)| *tid == tenant_id)
            .map(|(_, entry)| entry.clone())
            .collect()
    }

    /// List all function pools across every tenant, sorted deterministically by
    /// `(tenant_id, name)`.
    pub fn list_all(&self) -> Vec<FunctionPoolRecord> {
        self.list_all_entries()
            .into_iter()
            .map(|e| e.current)
            .collect()
    }

    fn list_all_entries(&self) -> Vec<FunctionPoolEntry> {
        let guard = self.records.read().unwrap_or_else(|e| e.into_inner());
        guard.values().cloned().collect()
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
        let key = (tenant_id, name.to_owned());
        let mut guard = self.records.write().unwrap_or_else(|e| e.into_inner());
        let Some(entry) = guard.get_mut(&key) else {
            return Err(FunctionPoolError::NotFound);
        };

        let existing = &entry.current;
        let mut candidate = existing.clone();
        if let Some(image) = patch.image {
            candidate.image = image;
            normalize_optional_string(&mut candidate.image);
        }
        if let Some(spec_digest) = patch.spec_digest {
            candidate.spec_digest = spec_digest;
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

        candidate.validate()?;

        let creates_revision = candidate.image != existing.image
            || candidate.spec_digest != existing.spec_digest
            || candidate.queue_object_id != existing.queue_object_id;

        let next_revision = entry.highest_revision.checked_add(1).ok_or_else(|| {
            FunctionPoolError::InvalidInput("revision counter overflow".to_owned())
        })?;

        if let Some(expected) = patch.expected_revision
            && (!creates_revision || next_revision != expected)
        {
            return Err(FunctionPoolError::RevisionConflict {
                expected,
                actual: creates_revision.then_some(next_revision),
            });
        }

        if creates_revision {
            if let Some(conflict) = entry
                .revisions
                .values()
                .find(|rev| rev.meta.queue_object_id == candidate.queue_object_id)
            {
                return Err(FunctionPoolError::InvalidInput(format!(
                    "a new revision needs its own queue: `queue_object_id` {} is already used by revision {}",
                    candidate.queue_object_id, conflict.meta.revision
                )));
            }
            if entry.revisions.len() >= MAX_FUNCTION_REVISIONS {
                return Err(FunctionPoolError::InvalidInput(format!(
                    "function pool already has {MAX_FUNCTION_REVISIONS} retained revisions; retire a revision first"
                )));
            }
            let now = now_unix_ms().max(existing.updated_at_unix_ms);
            candidate.revision = next_revision;
            candidate.updated_at_unix_ms = now;
            entry.highest_revision = next_revision;
            entry.revisions.insert(
                next_revision,
                StoredRevision::new(FunctionRevision {
                    revision: next_revision,
                    image: candidate.image.clone(),
                    spec_digest: candidate.spec_digest.clone(),
                    queue_object_id: candidate.queue_object_id,
                    created_at_unix_ms: now,
                }),
            );
            entry.current = candidate;
        } else {
            candidate.updated_at_unix_ms = now_unix_ms().max(existing.updated_at_unix_ms);
            entry.current = candidate;
        }

        Ok(entry.clone())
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
        let key = (tenant_id, name.to_owned());
        let mut guard = self.records.write().unwrap_or_else(|e| e.into_inner());
        let Some(entry) = guard.get_mut(&key) else {
            return Err(FunctionPoolError::NotFound);
        };
        if entry.current.revision == revision {
            return Ok(entry.clone());
        }
        let Some(target_rev) = entry.revisions.get_mut(&revision) else {
            return Err(FunctionPoolError::NotFound);
        };
        let target = target_rev.meta.clone();
        if target_rev.desired_replicas < entry.current.min_replicas {
            target_rev.desired_replicas = entry.current.min_replicas;
        }
        entry.current.revision = target.revision;
        entry.current.image = target.image;
        entry.current.spec_digest = target.spec_digest;
        entry.current.queue_object_id = target.queue_object_id;
        entry.current.updated_at_unix_ms = now_unix_ms().max(entry.current.updated_at_unix_ms);
        Ok(entry.clone())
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
        let key = (tenant_id, name.to_owned());
        let mut guard = self.records.write().unwrap_or_else(|e| e.into_inner());
        let Some(entry) = guard.get_mut(&key) else {
            return Err(FunctionPoolError::NotFound);
        };
        if entry.current.revision == revision {
            return Err(FunctionPoolError::InvalidInput(format!(
                "cannot retire current revision {revision}"
            )));
        }
        if entry.revisions.remove(&revision).is_none() {
            return Err(FunctionPoolError::NotFound);
        }
        Ok(())
    }

    /// Delete `(tenant_id, name)` and all its retained revisions. Returns `true` if removed.
    pub fn delete(&self, tenant_id: TenantId, name: &str) -> bool {
        let mut guard = self.records.write().unwrap_or_else(|e| e.into_inner());
        guard.remove(&(tenant_id, name.to_owned())).is_some()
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

    fn set_revision_replicas(
        &self,
        tenant_id: TenantId,
        name: &str,
        revision: u64,
        replicas: Vec<TrackedReplica>,
    ) {
        let mut guard = self.records.write().unwrap_or_else(|e| e.into_inner());
        if let Some(rev) = guard
            .get_mut(&(tenant_id, name.to_owned()))
            .and_then(|e| e.revisions.get_mut(&revision))
        {
            rev.replicas = replicas;
        }
    }

    fn replica_request_id(
        &self,
        pool_gen: u64,
        tenant_id: TenantId,
        name: &str,
        revision: u64,
        slot: u64,
    ) -> RequestId {
        let mut ctx = ring::digest::Context::new(&ring::digest::SHA256);
        ctx.update(REPLICA_REQ_ID_DOMAIN);
        ctx.update(&self.slot_seed);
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

    fn record_created_replica(
        &self,
        tenant_id: TenantId,
        name: &str,
        revision: u64,
        job_id: JobId,
    ) {
        let mut guard = self.records.write().unwrap_or_else(|e| e.into_inner());
        if let Some(rev) = guard
            .get_mut(&(tenant_id, name.to_owned()))
            .and_then(|e| e.revisions.get_mut(&revision))
        {
            if !rev.replicas.iter().any(|r| r.job_id == job_id) {
                rev.replicas.push(TrackedReplica {
                    job_id,
                    stopping: false,
                });
            }
            rev.next_replica_slot = rev.next_replica_slot.saturating_add(1);
        }
    }

    fn advance_replica_slot(&self, tenant_id: TenantId, name: &str, revision: u64) {
        let mut guard = self.records.write().unwrap_or_else(|e| e.into_inner());
        if let Some(rev) = guard
            .get_mut(&(tenant_id, name.to_owned()))
            .and_then(|e| e.revisions.get_mut(&revision))
        {
            rev.next_replica_slot = rev.next_replica_slot.saturating_add(1);
        }
    }

    fn prune_exited_replicas(
        &self,
        tenant_id: TenantId,
        name: &str,
        revision: u64,
        exited: &[JobId],
    ) {
        if exited.is_empty() {
            return;
        }
        let mut guard = self.records.write().unwrap_or_else(|e| e.into_inner());
        if let Some(rev) = guard
            .get_mut(&(tenant_id, name.to_owned()))
            .and_then(|e| e.revisions.get_mut(&revision))
        {
            rev.replicas.retain(|r| !exited.contains(&r.job_id));
        }
    }

    fn record_scale_state(
        &self,
        tenant_id: TenantId,
        name: &str,
        revision: u64,
        desired_replicas: u32,
        sample: QueueSample,
    ) {
        let mut guard = self.records.write().unwrap_or_else(|e| e.into_inner());
        if let Some(rev) = guard
            .get_mut(&(tenant_id, name.to_owned()))
            .and_then(|e| e.revisions.get_mut(&revision))
        {
            rev.desired_replicas = desired_replicas;
            rev.last_sample = Some(sample);
        }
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
        other => Err(format!(
            "invalid `runtime` `{other}`: expected `rvisor` or `bare`"
        )),
    }
}

const fn job_runtime_as_str(runtime: JobRuntime) -> &'static str {
    match runtime {
        JobRuntime::Rvisor => "rvisor",
        JobRuntime::Bare => "bare",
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
    let mut items = Vec::new();
    for entry in state.functions.list_all_entries() {
        push_internal_entry_json(&entry, &mut items);
    }
    let mut obj = JsonObject::new();
    obj.insert("functions".into(), JsonValue::Array(items));
    HttpResponse::json(200, "OK", &JsonValue::Object(obj))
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

    let Some(entry) = state.functions.get_entry(tenant_id, name) else {
        return not_found("function pool not found");
    };
    let Some(stored_rev) = entry.revisions.get(&revision).cloned() else {
        return not_found("function revision not found");
    };

    let pool = &entry.current;
    let is_current = pool.revision == revision;
    let min_bound = if is_current { pool.min_replicas } else { 0 };
    let clamped_desired = desired_replicas.clamp(min_bound, pool.max_replicas);

    let mut live =
        match refresh_live_replicas(state, tenant_id, name, revision, stored_rev.replicas) {
            Ok(live) => live,
            Err(resp) => return resp,
        };

    let active_count = live.iter().filter(|(r, _)| !r.stopping).count() as u32;

    if clamped_desired > active_count {
        let spec_digest = match resolve_revision_spec_digest(&stored_rev.meta) {
            Ok(d) => d,
            Err(resp) => return resp,
        };
        let missing = clamped_desired - active_count;
        if let Err(resp) = spawn_revision_replicas(
            state,
            pool,
            entry.generation,
            revision,
            stored_rev.next_replica_slot,
            spec_digest,
            missing,
            &mut live,
        ) {
            return resp;
        }
    } else if active_count > clamped_desired {
        let mut to_stop = active_count - clamped_desired;
        let mut idx = live.len();
        while to_stop > 0 && idx > 0 {
            idx -= 1;
            if live[idx].0.stopping {
                continue;
            }
            let job_id = live[idx].0.job_id;
            match execute_terminate(
                job_id,
                DEFAULT_TERMINATE_GRACE_MS,
                AuthIdentity::Admin,
                state,
                None,
            ) {
                Ok(success) => {
                    let exited_now = matches!(success.status, TerminateStatus::AlreadyExited)
                        || state
                            .backend
                            .query_job(job_id)
                            .is_ok_and(|q| !q.found || q.state == JobState::Exited);
                    if exited_now {
                        live.remove(idx);
                    } else {
                        live[idx].0.stopping = true;
                    }
                    let kept: Vec<TrackedReplica> = live.iter().map(|(r, _)| *r).collect();
                    state
                        .functions
                        .set_revision_replicas(tenant_id, name, revision, kept);
                    to_stop -= 1;
                }
                Err(TerminateOpError::NotFound) => {
                    live.remove(idx);
                    let kept: Vec<TrackedReplica> = live.iter().map(|(r, _)| *r).collect();
                    state
                        .functions
                        .set_revision_replicas(tenant_id, name, revision, kept);
                    to_stop -= 1;
                }
                Err(err) => return terminate_error_response(err, job_id, true),
            }
        }
    }

    state
        .functions
        .record_scale_state(tenant_id, name, revision, clamped_desired, sample);

    let (starting, ready, stopping) = count_replica_states(&live);
    let mut resp = JsonObject::new();
    resp.insert("revision".into(), JsonValue::from(revision));
    resp.insert("desired".into(), JsonValue::from(clamped_desired));
    resp.insert("starting".into(), JsonValue::from(starting));
    resp.insert("ready".into(), JsonValue::from(ready));
    resp.insert("stopping".into(), JsonValue::from(stopping));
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

fn refresh_live_replicas(
    state: &ApiState,
    tenant_id: TenantId,
    name: &str,
    revision: u64,
    replicas: Vec<TrackedReplica>,
) -> Result<Vec<(TrackedReplica, Option<bool>)>, HttpResponse> {
    let mut live: Vec<(TrackedReplica, Option<bool>)> = Vec::with_capacity(replicas.len());
    let mut pruned = false;
    for rep in replicas {
        let status = state
            .backend
            .query_job(rep.job_id)
            .map_err(|err| backend_unavailable_response(&err, true))?;
        if !status.found || status.state == JobState::Exited {
            pruned = true;
            continue;
        }
        let is_ready = status.ready || status.state == JobState::Running;
        live.push((rep, Some(is_ready)));
    }
    if pruned {
        let kept: Vec<TrackedReplica> = live.iter().map(|(r, _)| *r).collect();
        state
            .functions
            .set_revision_replicas(tenant_id, name, revision, kept);
    }
    Ok(live)
}

#[allow(clippy::too_many_arguments)]
fn spawn_revision_replicas(
    state: &ApiState,
    pool: &FunctionPoolRecord,
    pool_gen: u64,
    revision: u64,
    mut next_slot: u64,
    spec_digest: Digest,
    count: u32,
    live: &mut Vec<(TrackedReplica, Option<bool>)>,
) -> Result<(), HttpResponse> {
    if count == 0 {
        return Ok(());
    }
    let auth = if pool.tenant_id == OPERATOR_TENANT_ID {
        AuthIdentity::Admin
    } else {
        AuthIdentity::Tenant(pool.tenant_id)
    };
    let mut created = 0u32;
    let max_attempts = count.saturating_add(MAX_REPLICA_SLOT_SKIPS);
    for _ in 0..max_attempts {
        let now_ms = now_unix_ms();
        let request_id = state.functions.replica_request_id(
            pool_gen,
            pool.tenant_id,
            &pool.name,
            revision,
            next_slot,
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
            Err(RoutedCreateError::RequestExpired(_)) => {
                state
                    .functions
                    .advance_replica_slot(pool.tenant_id, &pool.name, revision);
                next_slot = next_slot.saturating_add(1);
                continue;
            }
            Err(RoutedCreateError::Response(resp)) => return Err(resp),
        };
        if res
            .verified_dedup_status
            .as_ref()
            .is_some_and(|st| !st.found || st.state == JobState::Exited)
        {
            state
                .functions
                .advance_replica_slot(pool.tenant_id, &pool.name, revision);
            next_slot = next_slot.saturating_add(1);
            continue;
        }
        let job_id = res.outcome.job_id;
        state
            .functions
            .record_created_replica(pool.tenant_id, &pool.name, revision, job_id);
        next_slot = next_slot.saturating_add(1);
        if !live.iter().any(|(r, _)| r.job_id == job_id) {
            let is_ready = res
                .verified_dedup_status
                .is_some_and(|st| st.ready || st.state == JobState::Running);
            live.push((
                TrackedReplica {
                    job_id,
                    stopping: false,
                },
                Some(is_ready),
            ));
            created += 1;
            if created == count {
                return Ok(());
            }
        }
    }
    Err(HttpResponse::error(
        true,
        503,
        "Service Unavailable",
        "replica_spawn_exhausted",
        "exceeded replica creation attempt limit after skipped slots",
    ))
}

fn build_function_replica_create(
    pool: &FunctionPoolRecord,
    spec_digest: Digest,
    request_id: RequestId,
    now_ms: u64,
) -> JobCreateRequest {
    let preemption_outcome = match pool.runtime {
        JobRuntime::Bare => PreemptionOutcome::Terminate,
        JobRuntime::Rvisor => PreemptionOutcome::Move,
    };
    let batch_start_deadline_unix_ms = if pool.tier == JobTier::Batch {
        now_ms
    } else {
        0
    };
    JobCreateRequest {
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

/// Stop every live tracked replica for one revision; on any error, persist progress made so
/// far and return the error so the caller does not forget the revision or function.
fn stop_revision_replicas(
    tenant_id: TenantId,
    name: &str,
    revision: u64,
    replicas: Vec<TrackedReplica>,
    auth: AuthIdentity,
    state: &ApiState,
) -> Result<(), HttpResponse> {
    if replicas.is_empty() {
        return Ok(());
    }
    let mut tracked = replicas;
    let mut i = tracked.len();
    while i > 0 {
        i -= 1;
        let job_id = tracked[i].job_id;
        let status = state
            .backend
            .query_job(job_id)
            .map_err(|err| backend_unavailable_response(&err, true))?;
        if !status.found || status.state == JobState::Exited {
            tracked.remove(i);
            state
                .functions
                .set_revision_replicas(tenant_id, name, revision, tracked.clone());
            continue;
        }
        match execute_terminate(job_id, DEFAULT_TERMINATE_GRACE_MS, auth, state, None) {
            Ok(success) => {
                let exited_now = matches!(success.status, TerminateStatus::AlreadyExited)
                    || state
                        .backend
                        .query_job(job_id)
                        .is_ok_and(|q| !q.found || q.state == JobState::Exited);
                if exited_now {
                    tracked.remove(i);
                } else {
                    tracked[i].stopping = true;
                }
                state
                    .functions
                    .set_revision_replicas(tenant_id, name, revision, tracked.clone());
            }
            Err(TerminateOpError::NotFound) => {
                tracked.remove(i);
                state
                    .functions
                    .set_revision_replicas(tenant_id, name, revision, tracked.clone());
            }
            Err(err) => return Err(terminate_error_response(err, job_id, true)),
        }
    }
    Ok(())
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

    let lock = state.functions.lock_function(tenant_id, name);
    let _op_guard = lock.lock().unwrap_or_else(|e| e.into_inner());

    match state.functions.create_entry(rec) {
        Ok(created) => HttpResponse::json(201, "Created", &entry_to_json(&created)),
        Err(err) => map_store_error(err),
    }
}

fn handle_list_functions(req: &HttpRequest, auth: AuthIdentity, state: &ApiState) -> HttpResponse {
    let entries = match auth {
        AuthIdentity::Tenant(tid) => state.functions.list_entries_for_tenant(tid),
        AuthIdentity::Admin => match parse_optional_query_tenant_id(req) {
            Ok(Some(tid)) => state.functions.list_entries_for_tenant(tid),
            Ok(None) => state.functions.list_all_entries(),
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
    HttpResponse::json(200, "OK", &JsonValue::Object(obj))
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
    match state.functions.get_entry(tenant_id, name) {
        Some(entry) => HttpResponse::json(200, "OK", &entry_to_json(&entry)),
        None => not_found("function pool not found"),
    }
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
    let Some(entry) = state.functions.get_entry(tenant_id, name) else {
        return not_found("function pool not found");
    };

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
        state
            .functions
            .prune_exited_replicas(tenant_id, name, rev.meta.revision, &exited);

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
        match rev.last_sample {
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
    HttpResponse::json(200, "OK", &JsonValue::Object(obj))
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

    let lock = state.functions.lock_function(tenant_id, name);
    let _op_guard = lock.lock().unwrap_or_else(|e| e.into_inner());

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

    let Some(entry) = state.functions.get_entry(tenant_id, name) else {
        return not_found("function pool not found");
    };
    if entry.current.revision == revision {
        return HttpResponse::json(200, "OK", &entry_to_json(&entry));
    }
    let Some(stored_rev) = entry.revisions.get(&revision) else {
        return not_found("function revision not found");
    };

    if entry.current.min_replicas > 0 {
        let spec_digest = match resolve_revision_spec_digest(&stored_rev.meta) {
            Ok(d) => d,
            Err(resp) => return resp,
        };
        let mut live = match refresh_live_replicas(
            state,
            tenant_id,
            name,
            revision,
            stored_rev.replicas.clone(),
        ) {
            Ok(live) => live,
            Err(resp) => return resp,
        };
        let active_count = live.iter().filter(|(r, _)| !r.stopping).count() as u32;
        if entry.current.min_replicas > active_count {
            let missing = entry.current.min_replicas - active_count;
            // Replicas created before a failure stay tracked on the still-draining target revision.
            if let Err(resp) = spawn_revision_replicas(
                state,
                &entry.current,
                entry.generation,
                revision,
                stored_rev.next_replica_slot,
                spec_digest,
                missing,
                &mut live,
            ) {
                return resp;
            }
        }
    }

    match state.functions.rollback_entry(tenant_id, name, revision) {
        Ok(updated) => HttpResponse::json(200, "OK", &entry_to_json(&updated)),
        Err(err) => map_store_error(err),
    }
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

    let Some(entry) = state.functions.get_entry(tenant_id, name) else {
        return not_found("function pool not found");
    };
    if entry.current.revision == revision {
        return bad_request(&format!("cannot retire current revision {revision}"));
    }
    let Some(stored_rev) = entry.revisions.get(&revision) else {
        return not_found("function revision not found");
    };
    if let Err(resp) = stop_revision_replicas(
        tenant_id,
        name,
        revision,
        stored_rev.replicas.clone(),
        auth,
        state,
    ) {
        return resp;
    }

    match state.functions.retire_revision(tenant_id, name, revision) {
        Ok(()) => {
            let mut obj = JsonObject::new();
            obj.insert("deleted".into(), JsonValue::from(true));
            obj.insert("name".into(), JsonValue::from(name));
            obj.insert("revision".into(), JsonValue::from(revision));
            HttpResponse::json(200, "OK", &JsonValue::Object(obj))
        }
        Err(err) => map_store_error(err),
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

    let Some(entry) = state.functions.get_entry(tenant_id, name) else {
        return not_found("function pool not found");
    };
    for (&rev_num, stored_rev) in &entry.revisions {
        if let Err(resp) = stop_revision_replicas(
            tenant_id,
            name,
            rev_num,
            stored_rev.replicas.clone(),
            auth,
            state,
        ) {
            return resp;
        }
    }

    if !state.functions.delete(tenant_id, name) {
        return not_found("function pool not found");
    }
    let mut obj = JsonObject::new();
    obj.insert("deleted".into(), JsonValue::from(true));
    obj.insert("name".into(), JsonValue::from(name));
    HttpResponse::json(200, "OK", &JsonValue::Object(obj))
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
}
