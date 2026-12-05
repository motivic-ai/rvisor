use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::sync::{Mutex, Weak};
use std::time::{Duration, Instant};

use crate::routes::{DEFAULT_CPU_MILLIS, DEFAULT_MEMORY_MIB};
use rvisor_protocol::{JobId, JobRuntime, JobTier, ProjectId, RequestId};

use crate::function_store::{MAX_ENCODED_REPLICAS_PER_REVISION, MAX_ENCODED_STRING_LEN};
use crate::variant_pools::{
    MAX_VARIANT_POOLS_PER_TEMPLATE, MAX_VARIANT_RULES_PER_TEMPLATE, VariantPoolSpec,
    VariantRuleSpec, validate_service_id, validate_variant_name, validate_variant_rule,
};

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
pub(super) const ADMISSION_HOLD_REFRESH_DIVISOR: u64 = 4;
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

/// Last queue sample posted to `POST /internal/v1/functions/scale` for one revision.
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
    pub init_snapshot_id: Option<String>,
    pub queue_object_id: u64,
    pub created_at_unix_ms: u64,
}

/// Stored definition of one tenant-scoped function pool.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FunctionPoolRecord {
    pub name: String,
    pub tenant_id: ProjectId,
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
    pub init_snapshot: bool,
    pub init_snapshot_id: Option<String>,
    pub base_snapshot_id: Option<String>,
    /// Optional ingress `service_id` bound to this pool/template (defaults to `name` when omitted).
    pub service_id: Option<String>,
    /// Optional default variant used by `rvisor-infra-edge` when no rule matches.
    pub default_variant: Option<String>,
    /// Ordered declarative variant routing rules evaluated by `rvisor-infra-edge`.
    pub variant_rules: Vec<VariantRuleSpec>,
    /// Attached named variant pools (single source of truth, sorted by `variant` name).
    pub variants: Vec<VariantPoolSpec>,
    pub created_at_unix_ms: u64,
    pub updated_at_unix_ms: u64,
}

impl FunctionPoolRecord {
    /// Construct a record with default resource, tier (`JobTier::Spot`), runtime
    /// (`JobRuntime::Warden`), and `PoolScalerConfig` scaling fields.
    pub fn new(tenant_id: ProjectId, name: impl Into<String>, queue_object_id: u64) -> Self {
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
            runtime: JobRuntime::Warden,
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
            init_snapshot: false,
            init_snapshot_id: None,
            base_snapshot_id: None,
            service_id: None,
            default_variant: None,
            variant_rules: Vec::new(),
            variants: Vec::new(),
            created_at_unix_ms: 0,
            updated_at_unix_ms: 0,
        }
    }

    /// Effective ingress `service_id` bound to this pool (`service_id` if set, else `name`).
    pub fn effective_service_id(&self) -> &str {
        self.service_id.as_deref().unwrap_or(self.name.as_str())
    }

    /// Returns `true` when this pool carries server-template / multi-variant routing metadata.
    pub fn is_server_template(&self) -> bool {
        self.service_id.is_some()
            || self.default_variant.is_some()
            || !self.variant_rules.is_empty()
            || !self.variants.is_empty()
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
        if self.image.is_none()
            && self.spec_digest.is_none()
            && self.base_snapshot_id.is_none()
            && !self.is_server_template()
        {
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
        if self.runtime == JobRuntime::Bare
            && (self.init_snapshot
                || self.init_snapshot_id.is_some()
                || self.base_snapshot_id.is_some())
        {
            return Err(FunctionPoolError::InvalidInput(
                "`init_snapshot`, `init_snapshot_id`, and `base_snapshot_id` are not supported on runtime `bare`"
                    .to_owned(),
            ));
        }
        validate_optional_snapshot_id(&self.init_snapshot_id, "init_snapshot_id")?;
        validate_optional_snapshot_id(&self.base_snapshot_id, "base_snapshot_id")?;
        if let Some(ref sid) = self.service_id {
            validate_service_id(sid, "service_id")
                .map_err(|err| FunctionPoolError::InvalidInput(err.to_string()))?;
        }
        if let Some(ref def) = self.default_variant {
            validate_variant_name(def)
                .map_err(|err| FunctionPoolError::InvalidInput(err.to_string()))?;
        }
        if self.variant_rules.len() > MAX_VARIANT_RULES_PER_TEMPLATE {
            return Err(FunctionPoolError::InvalidInput(format!(
                "`variant_rules` cannot exceed {MAX_VARIANT_RULES_PER_TEMPLATE} entries"
            )));
        }
        for rule in &self.variant_rules {
            validate_variant_rule(rule)
                .map_err(|err| FunctionPoolError::InvalidInput(err.to_string()))?;
        }
        if self.variants.len() > MAX_VARIANT_POOLS_PER_TEMPLATE {
            return Err(FunctionPoolError::InvalidInput(format!(
                "`variants` cannot exceed {MAX_VARIANT_POOLS_PER_TEMPLATE} entries"
            )));
        }
        let mut prev_variant: Option<&str> = None;
        for vp in &self.variants {
            let mut copy = vp.clone();
            copy.normalize_and_validate()
                .map_err(|err| FunctionPoolError::InvalidInput(err.to_string()))?;
            if vp.tenant_id != self.tenant_id {
                return Err(FunctionPoolError::InvalidInput(format!(
                    "variant `{}` tenant_id {} does not match pool tenant_id {}",
                    vp.variant, vp.tenant_id, self.tenant_id
                )));
            }
            if vp.template_name != self.name {
                return Err(FunctionPoolError::InvalidInput(format!(
                    "variant `{}` template_name `{}` does not match pool name `{}`",
                    vp.variant, vp.template_name, self.name
                )));
            }
            if self.runtime == JobRuntime::Bare
                && (vp.init_snapshot || vp.init_snapshot_id.is_some())
            {
                return Err(FunctionPoolError::InvalidInput(
                    "`init_snapshot` and `init_snapshot_id` on variants are not supported on runtime `bare`"
                        .to_owned(),
                ));
            }
            if let Some(prev) = prev_variant
                && vp.variant.as_str() <= prev
            {
                return Err(FunctionPoolError::InvalidInput(format!(
                    "`variants` must be sorted strictly ascending with unique names: `{}` after `{prev}`",
                    vp.variant
                )));
            }
            prev_variant = Some(vp.variant.as_str());
        }
        Ok(())
    }
}

/// Partial atomic update applied by `PATCH /v1/functions/<name>`.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct FunctionPoolUpdate {
    pub image: Option<Option<String>>,
    pub spec_digest: Option<Option<String>>,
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
    pub init_snapshot: Option<bool>,
    pub init_snapshot_id: Option<Option<String>>,
    pub base_snapshot_id: Option<Option<String>>,
}

/// Errors returned by [`FunctionPoolStore`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum FunctionPoolError {
    InvalidInput(String),
    AlreadyExists {
        tenant_id: ProjectId,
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
                Some(current) => write!(
                    f,
                    "expected revision {expected}, but current revision is {current}"
                ),
                None => write!(
                    f,
                    "expected revision {expected}, but revision does not match"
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

pub(super) const REPLICA_REQ_ID_DOMAIN: &[u8] = b"rvisor-fn-replica-slot-v1\0";
/// Extra iterations per spawn call for skipping exited-dedup or expired slots.
pub(super) const MAX_REPLICA_SLOT_SKIPS: u32 = 8;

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

pub(super) type FunctionOpLockMap = BTreeMap<(ProjectId, String), Weak<Mutex<()>>>;
pub(super) type RevisionKey = (ProjectId, String, u64);
pub(super) type RevisionSampleMap = BTreeMap<RevisionKey, RevisionQueueState>;
pub(super) type RevisionCounterMap = BTreeMap<RevisionKey, RevisionAdmissionCounters>;

pub(super) struct FunctionCache {
    pub(super) entries: BTreeMap<(ProjectId, String), FunctionPoolEntry>,
    pub(super) undecodable: BTreeMap<(ProjectId, String), String>,
    pub(super) logged_undecodable: BTreeSet<(ProjectId, String)>,
    #[cfg(test)]
    pub(super) undecodable_log_lines: usize,
    pub(super) write_epoch: u64,
    pub(super) key_epochs: BTreeMap<(ProjectId, String), u64>,
    pub(super) last_full_sync_epoch: u64,
    pub(super) last_sync_ok: Instant,
    pub(super) degraded: bool,
}

impl FunctionCache {
    pub(super) fn new() -> Self {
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

    pub(super) fn effective_key_epoch(&self, key: &(ProjectId, String)) -> u64 {
        self.key_epochs
            .get(key)
            .copied()
            .unwrap_or(self.last_full_sync_epoch)
    }

    pub(super) fn apply_locked(
        &mut self,
        key: (ProjectId, String),
        entry: Option<&FunctionPoolEntry>,
    ) {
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

    pub(super) fn record_undecodable_locked(
        &mut self,
        key: (ProjectId, String),
        raw_key: &str,
        cause: String,
    ) {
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

pub(super) enum CachedEntryLookup {
    Found(Box<FunctionPoolEntry>),
    Missing,
    Undecodable,
}

pub(super) enum WarmAdmissionOutcome {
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
pub(super) struct RevisionQueueState {
    pub(super) sample: QueueSample,
    pub(super) received_at_unix_ms: u64,
    pub(super) admitted_since_sample: u64,
}

impl RevisionQueueState {
    pub(super) fn fresh_queued(&self, now_ms: u64, stale_ms: u64) -> Option<u64> {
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
pub(super) struct RevisionAdmissionCounters {
    pub(super) accepted: u64,
    pub(super) rejected: u64,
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

pub(super) fn normalize_optional_string(opt: &mut Option<String>) {
    if let Some(s) = opt {
        let trimmed = s.trim();
        if trimmed.len() != s.len() {
            *s = trimmed.to_owned();
        }
    }
}

pub(super) fn validate_optional_non_empty(
    opt: &Option<String>,
    field: &str,
) -> Result<(), FunctionPoolError> {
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

pub(crate) fn validate_optional_snapshot_id(
    opt: &Option<String>,
    field: &str,
) -> Result<(), FunctionPoolError> {
    if let Some(s) = opt {
        let trimmed = s.trim();
        rvisor_common::id::validate_opaque_id(rvisor_common::id::ID_PREFIX_SNAP, trimmed)
            .map_err(|err| FunctionPoolError::InvalidInput(format!("invalid `{field}`: {err}")))?;
    }
    Ok(())
}

pub(super) fn parse_job_tier(raw: &str) -> Result<JobTier, String> {
    match raw.trim() {
        "on-demand" => Ok(JobTier::OnDemand),
        "spot" => Ok(JobTier::Spot),
        "batch" => Ok(JobTier::Batch),
        other => Err(format!(
            "invalid `tier` `{other}`: expected `on-demand`, `spot`, or `batch`"
        )),
    }
}

pub(super) const fn job_tier_as_str(tier: JobTier) -> &'static str {
    match tier {
        JobTier::OnDemand => "on-demand",
        JobTier::Spot => "spot",
        JobTier::Batch => "batch",
    }
}

pub(super) fn parse_job_runtime(raw: &str) -> Result<JobRuntime, String> {
    match raw.trim() {
        "warden" => Ok(JobRuntime::Warden),
        "bare" => Ok(JobRuntime::Bare),
        "vivid" => Err(crate::routes::VIVID_SANDBOX_ONLY.to_owned()),
        other => Err(format!(
            "invalid `runtime` `{other}`: expected `warden` or `bare`"
        )),
    }
}

pub(super) const fn job_runtime_as_str(runtime: JobRuntime) -> &'static str {
    match runtime {
        JobRuntime::Warden => "warden",
        JobRuntime::Bare => "bare",
        JobRuntime::Vivid => "vivid",
    }
}

// ============================================================================
// HTTP Handlers: `/v1/functions`, `/v1/functions/<name>`, `/v1/internal/functions`
// ============================================================================
