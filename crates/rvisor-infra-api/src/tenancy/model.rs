use std::collections::BTreeMap;
use std::fmt;

use rvisor_protocol::{JobTier, ProjectId, ShardId};

use super::registry::now_unix_ms;
use crate::router::TenantQuotaMode;

pub(super) const KEY_HASH_DOMAIN: &[u8] = b"rvisor-api-key-v1\0";
pub(super) const TENANT_REQ_ID_DOMAIN: &[u8] = b"rvisor-tenant-req-v1\0";
pub(super) const KEY_HASH_ROUNDS: usize = 16;
pub(super) const MICRO_TOKENS_PER_UNIT: u64 = 1_000_000;
pub(super) const MAX_KNOWN_REQUEST_TTL_MS: u64 = 24 * 60 * 60 * 1_000;
pub(super) const MAX_KNOWN_REQUESTS: usize = 100_000;

/// Per-tier resource and rate quota configuration (one per [`JobTier`]).
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct TierQuota {
    /// Maximum concurrent live (non-exited) jobs allowed in this tier.
    pub max_concurrent_jobs: u32,
    /// Maximum sustained create rate per second allowed in this tier.
    pub max_create_rate_per_sec: u32,
    /// Optional explicit token-bucket burst size (defaults to `max_create_rate_per_sec`).
    pub burst_override: Option<u32>,
    /// Maximum total memory (MiB) across live (non-exited) jobs in this tier.
    pub max_memory_mib: u64,
}

impl TierQuota {
    /// Construct a tier quota with burst defaulting to `max_create_rate_per_sec`.
    pub const fn new(
        max_concurrent_jobs: u32,
        max_create_rate_per_sec: u32,
        max_memory_mib: u64,
    ) -> Self {
        Self {
            max_concurrent_jobs,
            max_create_rate_per_sec,
            burst_override: None,
            max_memory_mib,
        }
    }

    /// Set an explicit token-bucket burst size.
    pub const fn with_burst(mut self, burst: u32) -> Self {
        self.burst_override = Some(burst);
        self
    }

    /// Effectively unbounded quota (convenient for testing or admin tenants).
    pub const fn unlimited() -> Self {
        Self {
            max_concurrent_jobs: u32::MAX,
            max_create_rate_per_sec: u32::MAX,
            burst_override: None,
            max_memory_mib: u64::MAX,
        }
    }

    /// Sensible default quota for `JobTier::OnDemand`.
    pub const fn default_on_demand() -> Self {
        Self::new(100, 50, 65_536)
    }

    /// Sensible default quota for `JobTier::Spot`.
    pub const fn default_spot() -> Self {
        Self::new(200, 100, 131_072)
    }

    /// Default quota for `JobTier::Batch`: the same as spot's (interim; whether a promoted batch
    /// job is charged to the spot line is the owner's open question). A waiting batch job counts
    /// against it from acceptance, not from start.
    pub const fn default_batch() -> Self {
        Self::default_spot()
    }

    /// Effective token-bucket burst size.
    pub const fn effective_burst(&self) -> u32 {
        match self.burst_override {
            Some(b) => b,
            None => self.max_create_rate_per_sec,
        }
    }

    /// Effective per-shard concurrent-job cap given `quota_mode` and `shard_count`.
    pub const fn per_shard_max_concurrent_jobs(
        &self,
        quota_mode: TenantQuotaMode,
        shard_count: u16,
    ) -> u32 {
        if self.max_concurrent_jobs == 0 {
            return 0;
        }
        match quota_mode {
            TenantQuotaMode::HomeShard => self.max_concurrent_jobs,
            TenantQuotaMode::SplitAcrossShards => {
                let n = if shard_count == 0 {
                    1
                } else {
                    shard_count as u32
                };
                self.max_concurrent_jobs.div_ceil(n)
            }
        }
    }

    /// Effective per-shard memory MiB cap given `quota_mode` and `shard_count`.
    pub const fn per_shard_max_memory_mib(
        &self,
        quota_mode: TenantQuotaMode,
        shard_count: u16,
    ) -> u64 {
        if self.max_memory_mib == 0 {
            return 0;
        }
        match quota_mode {
            TenantQuotaMode::HomeShard => self.max_memory_mib,
            TenantQuotaMode::SplitAcrossShards => {
                let n = if shard_count == 0 {
                    1
                } else {
                    shard_count as u64
                };
                self.max_memory_mib.div_ceil(n)
            }
        }
    }
}

/// Registered tenant record stored in [`TenantRegistry`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TenantRecord {
    pub tenant_id: ProjectId,
    pub name: String,
    pub quota_mode: TenantQuotaMode,
    pub enabled: bool,
    pub on_demand: TierQuota,
    pub spot: TierQuota,
    pub batch: TierQuota,
    /// Optional overall per-tenant create rate limit across all tiers (`(rate_per_sec, burst)`).
    pub global_rate_limit: Option<(u32, u32)>,
    pub created_at_unix_ms: u64,
}

impl TenantRecord {
    /// Construct a new enabled tenant with default quotas.
    pub fn new(tenant_id: ProjectId, name: impl Into<String>, quota_mode: TenantQuotaMode) -> Self {
        Self {
            tenant_id,
            name: name.into(),
            quota_mode,
            enabled: true,
            on_demand: TierQuota::default_on_demand(),
            spot: TierQuota::default_spot(),
            batch: TierQuota::default_batch(),
            global_rate_limit: None,
            created_at_unix_ms: now_unix_ms(),
        }
    }

    /// Return the configured [`TierQuota`] for `tier`.
    pub const fn quota_for_tier(&self, tier: JobTier) -> TierQuota {
        match tier {
            JobTier::OnDemand => self.on_demand,
            JobTier::Spot => self.spot,
            JobTier::Batch => self.batch,
        }
    }
}

/// Public non-secret metadata describing a tenant API key.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ApiKeyMetadata {
    pub key_id: String,
    pub tenant_id: ProjectId,
    pub label: String,
    pub revoked: bool,
    pub created_at_unix_ms: u64,
}

/// One-time response returned when issuing a new tenant API key.
///
/// `Debug` redacts `plaintext_key` so secrets never leak into logs or panics.
#[derive(Clone, Eq, PartialEq)]
pub struct IssuedApiKey {
    pub metadata: ApiKeyMetadata,
    pub plaintext_key: String,
}

impl fmt::Debug for IssuedApiKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("IssuedApiKey")
            .field("metadata", &self.metadata)
            .field("plaintext_key", &"<redacted>")
            .finish()
    }
}

/// Internal stored API key entry — holds ONLY a salted SHA-256 hash, never plaintext.
#[derive(Clone)]
pub(super) struct StoredApiKey {
    pub(super) metadata: ApiKeyMetadata,
    pub(super) salt: [u8; 16],
    pub(super) hash: [u8; 32],
    /// `true` when the key has the structured prefix `rvk_<key_id>.<secret>` enabling O(1) lookup.
    pub(super) structured_prefix: bool,
}

impl fmt::Debug for StoredApiKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("StoredApiKey")
            .field("metadata", &self.metadata)
            .field("salt", &"<redacted>")
            .field("hash", &"<redacted>")
            .finish()
    }
}

/// Result of authenticating an incoming request's `Authorization: Bearer <token>` header.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum AuthIdentity {
    /// Legacy single-tenant unauthenticated mode (no `--api-key` and no tenants registered).
    Unauthenticated,
    /// Admin / legacy `--api-key` credential with cross-tenant visibility & tenant admin rights.
    Admin,
    /// Tenant-scoped API key authenticated to a single [`ProjectId`].
    Tenant(ProjectId),
}

/// Denial returned when a create or resume request violates tenant status, rate limits, or quotas.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum QuotaDenial {
    TenantDisabled {
        tenant_id: ProjectId,
    },
    RateLimited {
        tenant_id: ProjectId,
        tier: JobTier,
        retry_after_secs: u64,
        retry_after_ms: u64,
    },
    ConcurrentJobsExceeded {
        tenant_id: ProjectId,
        shard_id: ShardId,
        tier: JobTier,
        current: u32,
        limit: u32,
    },
    MemoryQuotaExceeded {
        tenant_id: ProjectId,
        shard_id: ShardId,
        tier: JobTier,
        current_mib: u64,
        requested_mib: u64,
        limit_mib: u64,
    },
}

/// Errors produced by tenant management operations.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum TenancyError {
    TenantNotFound(ProjectId),
    TenantAlreadyExists(ProjectId),
    InvalidInput(String),
    RngFailed(String),
}

impl fmt::Display for TenancyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TenantNotFound(id) => write!(f, "tenant {id} not found"),
            Self::TenantAlreadyExists(id) => write!(f, "tenant {id} already exists"),
            Self::InvalidInput(msg) => f.write_str(msg),
            Self::RngFailed(msg) => write!(f, "CSPRNG unavailable: {msg}"),
        }
    }
}

impl std::error::Error for TenancyError {}

/// Live per-shard usage numbers for one `(tenant, tier)`.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct ShardUsage {
    pub active_jobs: u32,
    pub active_memory_mib: u64,
}

/// Reconciled quota and usage snapshot for one [`JobTier`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TierQuotaUsage {
    pub tier: JobTier,
    pub configured: TierQuota,
    pub per_shard_max_concurrent_jobs: u32,
    pub per_shard_max_memory_mib: u64,
    pub total_active_jobs: u32,
    pub total_active_memory_mib: u64,
    pub per_shard: BTreeMap<ShardId, ShardUsage>,
}

/// Full quota inspection snapshot for a tenant (`GET /v1/tenants/{id}/quotas`, `GET /v1/frontend/quotas`).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TenantQuotaSnapshot {
    pub tenant_id: ProjectId,
    pub name: String,
    pub quota_mode: TenantQuotaMode,
    pub enabled: bool,
    pub shard_count: u16,
    pub home_shard: Option<ShardId>,
    pub on_demand: TierQuotaUsage,
    pub spot: TierQuotaUsage,
    pub batch: TierQuotaUsage,
}
