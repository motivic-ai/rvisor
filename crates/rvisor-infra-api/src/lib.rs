#![forbid(unsafe_code)]

//! Public HTTP/1.1 API front (`rvisor-infra-api`):
//! - Multi-shard deterministic routing (`HomeShard` / `SplitAcrossShards`, resume pinned
//!   to `job_id.shard`) and batched pipelined leader submission with automatic failover
//!   on `NotLeader` / `StaleLeaderTerm` ([`router`]).
//! - Multi-tenancy with salted SHA-256 API keys, per-tenant/per-tier token-bucket rate
//!   limiting (`429` + `Retry-After`), and per-shard/per-tier (`on-demand` vs `spot`)
//!   concurrent-job & memory quotas ([`tenancy`]).
//! - Tenant-isolated sandbox alias directory, shared-address ingress name &
//!   custom-domain ownership directory (fail-closed), and redacted certificate key source
//!   ([`directory`]).
//! - Revocable service bearer tokens, authenticated by default ([`service_auth`]).
//! - Read-only `/v1/frontend/*` JSON display surface cleanly separated from
//!   `/v1/sandboxes`.
//! - Direct `WorkerMessage::TerminateRequest` (`RVSP` frame) routing to hosting workers.
//! - Optional dedicated internal HTTP/1.1 listener (`--internal-listen`, supporting mTLS)
//!   serving `/internal/v1/*` routes separately from the public listener.

mod backend;
pub mod billing;
pub mod bucket_mounts;
mod console;
pub mod constraints;
pub mod control_store;
pub mod cron;
mod cursor;
mod data_browse;
pub mod data_grants;
pub mod directory;
mod exec;
mod exec_handle;
mod function_store;
pub mod functions;
mod http;
pub mod idle_pause;
pub mod image_build_contexts;
pub mod image_builds;
pub mod internal;
pub use internal as internal_ingress;
mod json;
mod locations;
pub mod membership_bridge;
pub mod meshes;
pub mod mtls;
pub mod named_registry;
pub mod region_fallback;
pub mod router;
pub mod router_tokens;
mod routes;
mod rpc_edge;
mod sandbox_fs;
pub mod secrets;
pub mod service_auth;
pub mod spec;
pub mod tenancy;
mod tunnels;
pub mod variant_pools;
mod worker_rpc;
pub mod workflows;

use std::fmt;
use std::io::{self, ErrorKind};
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

pub use backend::{ApiBackend, BackendError, probe_remote_log, probe_remote_log_with_mtls};
pub use billing::{
    BillingDebitEntry, BillingDebitInput, BillingLedgerResponse, BillingStoreBackend,
    BillingStoreConfig, BillingStoreError, BillingStoreHandle, BillingUsageSummary,
    DEFAULT_BILLING_DICT, DEFAULT_BILLING_NAMESPACE, DEFAULT_LEDGER_LIMIT,
    DEFAULT_MAX_LEDGER_ENTRIES_PER_TENANT, DataClientBillingStore, InMemoryBillingStore,
    MAX_LEDGER_LIMIT, tenant_account_key,
};
pub use bucket_mounts::{ApiCloudBucketMount, BucketMountRegistry, MAX_BUCKET_MOUNTS_PER_SANDBOX};
pub use control_store::{
    CONTROL_HISTORY_CATALOG_DICT, CONTROL_HOT_HISTORY_DICT, CONTROL_LEASE_IDLE_PAUSE,
    CONTROL_LEASE_TUNNEL_WATCHER, CONTROL_NAMESPACE, CONTROL_REVOCATIONS_DICT, ControlStore,
    ControlStoreConfig, ControlStoreError, DEFAULT_CONTROL_FAILOVER_BUDGET,
    DEFAULT_CONTROL_RPC_TIMEOUT, DEFAULT_HOT_CACHE_CAPACITY, DEFAULT_HOT_CACHE_TTL_MS,
    DEFAULT_OUTBOX_MAX_BYTES, DEFAULT_OUTBOX_MAX_ENTRIES, DEFAULT_REVOCATION_DICT_CAPACITY,
    DEFAULT_REVOCATION_DICT_TTL_MS, DEFAULT_REVOCATION_WATCH_WAIT_MS,
    DEFAULT_SINGLETON_LEASE_TTL_MS, FlushReport, HistoryOutbox, HistoryOutboxConfig, HistoryStore,
    HistoryStoreConfig, OutboxOverflowPolicy, OutboxStats, ProjectId, REVOCATION_EVENT_MAGIC,
    REVOCATION_EVENT_VERSION, RevocationCallback, RevocationEvent, RevocationWatcher,
    RevocationWatcherConfig, SingletonLeaseConfig, SingletonLeaseGate, UsageQuery,
    UsageQueryResult, decode_revocation_event, encode_revocation_event,
};
pub use cron::{
    CronError, CronExpr, CronTriggerPatch, CronTriggerRecord, CronTriggerSpec, CronTriggerStore,
    MAX_CATCHUP_FIRINGS, MAX_CRON_EXPR_LEN, MAX_CRON_TARGET_LEN, MAX_CRON_TRIGGERS_PER_TENANT,
    MAX_TRIGGER_NAME_LEN, PlannedCronFiring,
};
pub use data_grants::{
    DEFAULT_DATA_GRANT_TTL_MS, DataGrantIssueError, DataGrantIssueParams, IssuedDataGrant,
    MAX_DATA_GRANT_TTL_MS, mint_job_data_grant_from_location,
};
pub use directory::{
    AcmeHttp01Challenge, AliasBinding, BalancingPolicy, CertificateKeySource, CertificateMaterial,
    CertificateMetadata, CustomDomainRecord, DEFAULT_APPS_DOMAIN, DirectoryError, DomainKind,
    DomainOwnership, ExposureMode, IngressDirectory, IngressLookupOutcome, IngressLookupRecord,
    IngressRouteRecord, IngressServiceLookup, IngressTarget, IngressTlsMode,
    MAX_RELEASED_LABELS_PER_TENANT, MAX_TUNNELS_PER_JOB, MAX_TUNNELS_TOTAL,
    PLATFORM_WILDCARD_CERT_ID, PLATFORM_WILDCARD_TENANT_ID, PrivateKeyBytes, RELEASED_LABEL_HOLD,
    ReplicaAddress, ReplicaEndpoint, ReplicaState, TenantAliasDirectory,
};
pub use function_store::{
    FUNCTION_CACHE_AGE_HEADER, FUNCTION_STORE_DICT, FUNCTION_STORE_NAMESPACE,
    FUNCTION_STORE_POLL_INTERVAL,
};
pub use functions::{
    ADMISSION_HOLD, ADMISSION_SAMPLE_STALE, ADMISSION_VALID, FunctionPoolError, FunctionPoolRecord,
    FunctionPoolStore, FunctionPoolUpdate, FunctionRevision, MAX_ADMISSION_COUNT,
    MAX_FUNCTION_MAX_QUEUED, MAX_FUNCTION_NAME_LEN, MAX_FUNCTION_REVISIONS, MAX_SCALE_WINDOW_MS,
    QueueSample, validate_function_name,
};
pub use idle_pause::{
    ActivityGuard, DEFAULT_IDLE_PAUSE_SWEEP_INTERVAL, DEFAULT_IDLE_TIMEOUT_MS, IdleActivityTracker,
    IdlePausePolicy, MAX_IDLE_TIMEOUT_MS, MIN_IDLE_TIMEOUT_MS,
};
pub use image_build_contexts::{
    CONTEXT_UPLOAD_DEADLINE, ContextUploadLimits, DEFAULT_MAX_CONTEXT_BYTES,
    DEFAULT_MAX_CONTEXT_ENTRIES, MAX_CONCURRENT_CONTEXT_UPLOADS,
};
pub use image_builds::{
    DEFAULT_BUILD_CPU_MILLIS, DEFAULT_BUILD_DEADLINE_OFFSET_MS, DEFAULT_BUILD_MEMORY_MIB,
    DEFAULT_BUILD_TIER, DEFAULT_CONTEXT_GRACE, ImageBuildStore, ImageBuildStoreError,
    MAX_BUILD_NAME_LEN, MAX_BUILD_NAMES_PER_TENANT, MAX_BUILT_IMAGES_PER_TENANT,
    MAX_CONTEXTS_PER_TENANT, MAX_TRACKED_NAMED_JOBS_PER_TENANT,
};
pub use internal_ingress::{
    DEFAULT_INGRESS_SIGN_BURST, DEFAULT_INGRESS_SIGN_RATE_PER_SEC, DEFAULT_MAX_VERSION_WAITERS,
    DEFAULT_WAKEUP_TIMEOUT_MS, DefaultIngressWakeupHandler, INGRESS_VERSION_PATH,
    IngressRemoteSigner, IngressSignError, IngressSignRateLimit, IngressSignRequest,
    IngressSignScheme, IngressWakeupError, IngressWakeupHandler, IngressWakeupRequest,
    IngressWakeupResult, MAX_SIGN_RATE_LIMITER_BUCKETS, MAX_VERSION_WAIT_TIMEOUT_MS,
    MAX_WAKEUP_TIMEOUT_MS, RingIngressRemoteSigner, ServiceWakeDemand, TLS13_CERT_VERIFY_SPACES,
    TLS13_SERVER_CERT_VERIFY_CONTEXT, TLS13_SERVER_CERT_VERIFY_PREFIX_LEN,
    TLS13_SERVER_CERT_VERIFY_SHA256_LEN, TLS13_SERVER_CERT_VERIFY_SHA384_LEN,
    build_tls13_server_cert_verify_payload, validate_tls13_server_cert_verify_payload,
};
pub use membership_bridge::{
    MembershipApiBridge, MembershipApiBridgeConfig, MembershipApiError, MembershipWorkerView,
    ShardEndpointConfig,
};
pub use meshes::{MAX_MESH_NAME_LEN, MeshRecord, MeshStore, MeshStoreError, is_valid_mesh_name};
pub use named_registry::NamedRegistryHandle;
pub use region_fallback::{
    MAX_FALLBACK_REGIONS, RegionEndpointEntry, RegionFallbackDecision, RegionFallbackDemand,
    RegionFallbackRouter, RegionFallbackRouterStats, SkippedRegion,
};
pub use router::{
    BatchMetrics, DEFAULT_BATCH_WINDOW, DEFAULT_LEADER_RETRY_BACKOFF, DEFAULT_MAX_BATCH_SIZE,
    DEFAULT_MAX_LEADER_RETRIES, MultiShardBackend, MultiShardConfig, ShardEndpoint,
    TenantQuotaMode, home_shard, route_create, route_request, route_resume,
};
pub use router_tokens::{
    IssuedRouterToken, MAX_ROUTER_TOKEN_LABEL_LEN, MAX_ROUTER_TOKENS_PER_SERVICE,
    MAX_ROUTER_TOKENS_TOTAL, ROUTER_TOKEN_HASH_DOMAIN, RouterTokenError, RouterTokenMetadata,
    RouterTokenScope, RouterTokenStore, router_token_hash,
};
pub use secrets::{
    CreateOrUpdateSecretRequest, DEFAULT_MAX_SECRETS_PER_TENANT, DEFAULT_SECRETS_DICT,
    DEFAULT_SECRETS_NAMESPACE, DataClientSecretStore, InMemorySecretStore, MAX_SECRET_ALLOW_HOSTS,
    MAX_SECRET_NAME_LEN, MAX_SECRET_VALUE_LEN, ResolvedSecretEntry, SecretMetadata,
    SecretMountMode, SecretStoreBackend, SecretStoreError, SecretStoreHandle, parse_secret_mode,
    secret_dict_key, secret_mode_as_str, secret_tenant_prefix, validate_allow_host,
    validate_secret_name,
};
pub use service_auth::{
    DEFAULT_SERVICE_AUTH_REQUIRED, IssuedServiceToken, MAX_SERVICE_TOKENS_PER_TENANT,
    SERVICE_AUTH_SNAPSHOT_MAX_AGE_MS, SERVICE_TOKEN_HASH_DOMAIN, ServiceAuthDecision,
    ServiceAuthError, ServiceAuthMode, ServiceAuthSnapshot, ServiceTokenHash, ServiceTokenMetadata,
    ServiceTokenScope, ServiceTokenStore, authorize_service_request, service_auth_snapshot,
    service_token_hash,
};
pub use spec::{
    MAX_IMAGE_ALIAS_LEN, MAX_INLINE_SPEC_BYTES, MAX_INLINE_SPEC_STRINGS, MAX_NET_POLICY_SPEC_BYTES,
    NET_POLICY_HEADER_LEN, NET_POLICY_SPEC_MAGIC, NET_POLICY_SPEC_VERSION, SpecStore,
    format_blob_id_hex, parse_blob_id_hex, parse_image_alias,
};
pub use tenancy::{
    ApiKeyMetadata, AuthIdentity, IssuedApiKey, QuotaDenial, QuotaReservation, ShardUsage,
    TenancyError, TenantQuotaSnapshot, TenantRecord, TenantRegistry, TierQuota, TierQuotaUsage,
};
pub use tunnels::{
    DEFAULT_TUNNEL_WATCH_BUDGET, MIN_TUNNEL_TOKEN_KEY_LEN, TUNNEL_TOKEN_DOMAIN,
    TUNNEL_WATCH_INTERVAL,
};
pub use variant_pools::{
    MAX_VARIANT_ENV_ENTRIES, MAX_VARIANT_NAME_LEN, MAX_VARIANT_POOLS_PER_TEMPLATE,
    MAX_VARIANT_RULES_PER_TEMPLATE, ResolvedVariantRouting, ServerTemplateSpec, VariantPoolError,
    VariantPoolSpec, VariantRuleSpec, normalize_and_validate_prefix, validate_header_name,
    validate_variant_name, validate_variant_rule,
};
pub use workflows::{
    CreateWorkflowInput, DEFAULT_WORKFLOW_MAX_RETRIES, DEFAULT_WORKFLOW_TIMEOUT_MS,
    MAX_DESCRIPTION_LEN, MAX_ENTRY_FUNCTION_LEN, MAX_HISTORICAL_RUNS_PER_WORKFLOW,
    MAX_IDEMPOTENCY_KEY_LEN, MAX_RUN_ID_LEN, MAX_RUNS_PER_WORKFLOW, MAX_STEP_ERROR_LEN,
    MAX_STEP_KEY_LEN, MAX_STEPS_PER_RUN, MAX_WORKFLOW_NAME_LEN, MAX_WORKFLOW_RETRIES,
    MAX_WORKFLOW_TIMEOUT_MS, MAX_WORKFLOWS_PER_TENANT, PatchWorkflowInput, StepCheckpointInput,
    WorkflowDefinition, WorkflowError, WorkflowRun, WorkflowRunStatus, WorkflowStepRecord,
    WorkflowStepStatus, WorkflowStore,
};

use backend::LogBackend;
use internal_ingress::{SignRateLimiter, VersionWaiterSlots, WakeDemandTracker};
use routes::{
    AdminKeyHash, ApiState, DEFAULT_WAIT_TIMEOUT_MS, dispatch_internal_listener_request,
    dispatch_internal_listener_request_with_peer, dispatch_request,
};

/// Default maximum number of concurrently handled HTTP/1.1 client connections.
pub const DEFAULT_MAX_CONNECTIONS: usize = 256;

/// Configuration for mounting [`rvisor_infra_svid::EnrollmentHttpServer`] inside [`ApiServer`].
#[derive(Clone)]
pub struct ApiEnrollmentConfig {
    /// Plain TCP address to bind for bootstrap enrollment (`POST /v1/join-tokens`,
    /// `POST /v1/enroll`, `GET /v1/trust-bundle`). Supports ephemeral port `127.0.0.1:0`.
    pub plain_listen_addr: SocketAddr,
    /// Optional mTLS 1.3 listener address for authenticated worker SVID renewals
    /// (`POST /v1/renew`). Supports ephemeral port `127.0.0.1:0`.
    pub mtls_listen_addr: Option<SocketAddr>,
    /// Optional custom mTLS 1.3 server configuration for `mtls_listen_addr`.
    /// When `None` and `mtls_listen_addr` is `Some`, [`ApiServer::start`] mints an API
    /// leaf SVID from `service.authority()` and accepts `Worker` and control-plane peers
    /// in the authority's trust domain.
    pub mtls_server_config: Option<rvisor_infra_svid::ServiceMtlsServerConfig>,
    /// Backing worker enrollment service (join tokens, two-loop CA, revocations, endpoints).
    pub service: Arc<rvisor_infra_svid::WorkerEnrollmentService>,
    /// HTTP/1.1 framing, timeouts, clock, and optional admin bearer token.
    /// When `admin_bearer_token` is `None` and [`ApiConfig::api_key`] is set,
    /// [`ApiServer::start`] propagates the API admin key automatically.
    pub http_config: rvisor_infra_svid::EnrollmentHttpConfig,
}

impl fmt::Debug for ApiEnrollmentConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ApiEnrollmentConfig")
            .field("plain_listen_addr", &self.plain_listen_addr)
            .field("mtls_listen_addr", &self.mtls_listen_addr)
            .field("has_mtls_server_config", &self.mtls_server_config.is_some())
            .field("http_config", &self.http_config)
            .finish_non_exhaustive()
    }
}

impl ApiEnrollmentConfig {
    /// Constructs a new enrollment listener configuration bound to `plain_listen_addr`
    /// with default HTTP/1.1 limits and no mTLS listener.
    pub fn new(
        plain_listen_addr: SocketAddr,
        service: Arc<rvisor_infra_svid::WorkerEnrollmentService>,
    ) -> Self {
        Self {
            plain_listen_addr,
            mtls_listen_addr: None,
            mtls_server_config: None,
            service,
            http_config: rvisor_infra_svid::EnrollmentHttpConfig::default(),
        }
    }

    /// Enables the companion mTLS 1.3 listener on `addr` for authenticated `/v1/renew` requests.
    pub fn with_mtls_listen(mut self, addr: SocketAddr) -> Self {
        self.mtls_listen_addr = Some(addr);
        self
    }

    /// Supplies a custom [`rvisor_infra_svid::ServiceMtlsServerConfig`] for the mTLS listener.
    pub fn with_mtls_server_config(
        mut self,
        config: rvisor_infra_svid::ServiceMtlsServerConfig,
    ) -> Self {
        self.mtls_server_config = Some(config);
        self
    }

    /// Overrides the [`rvisor_infra_svid::EnrollmentHttpConfig`].
    pub fn with_http_config(mut self, config: rvisor_infra_svid::EnrollmentHttpConfig) -> Self {
        self.http_config = config;
        self
    }
}

const ACCEPT_ERROR_BACKOFF: Duration = Duration::from_millis(5);
const ACCEPT_WAKE_TIMEOUT: Duration = Duration::from_secs(1);
const SHUTDOWN_JOIN_TIMEOUT: Duration = Duration::from_secs(5);
const DEFAULT_LOG_RPC_TIMEOUT: Duration = Duration::from_secs(5);
const DEFAULT_WORKER_RPC_TIMEOUT: Duration = Duration::from_secs(5);
const DEFAULT_TERMINATE_WAIT_TIMEOUT: Duration = Duration::from_secs(5);

/// Configuration for [`ApiServer`].
///
/// `Debug` redacts `api_key`, `ingress_signer_token`, and `rpc_tls_pem` so bearer secrets and TLS
/// private keys never leak into logs or diagnostics.
#[derive(Clone)]
pub struct ApiConfig {
    /// Local TCP address to bind (supports ephemeral port `127.0.0.1:0`).
    pub listen_addr: SocketAddr,
    /// Dedicated TCP address to bind the internal HTTP/1.1 listener serving
    /// `/internal/v1/*` routes (defaults to ephemeral loopback `127.0.0.1:0`).
    pub internal_listen_addr: SocketAddr,
    /// Optional SPIFFE X.509-SVID mTLS 1.3 configuration for the internal listener.
    pub internal_mtls_config: Option<mtls::ApiMtlsConfig>,
    /// Optional local TCP address to bind the `rvisor-rpc` (`RVRP`) binary SDK edge server
    /// (supports ephemeral port `127.0.0.1:0`).
    pub rpc_listen_addr: Option<SocketAddr>,
    /// Optional `(cert_chain_pem, private_key_pem)` for TLS 1.3 on the `RVRP` binary SDK edge.
    pub rpc_tls_pem: Option<(Vec<u8>, Vec<u8>)>,
    /// Backing request log (single remote/embedded shard or multi-shard cluster).
    pub backend: ApiBackend,
    /// Optional legacy/admin API key required as `Authorization: Bearer <key>` on `/v1/*`.
    /// `/healthz` is always unauthenticated.
    pub api_key: Option<String>,
    /// Optional dedicated bearer token authorizing internal ingress certificate fetch
    /// (`POST /v1/internal/ingress/certs/fetch`) and remote signing
    /// (`POST /v1/internal/ingress/sign`). Never grants admin access to other `/v1/*` routes.
    pub ingress_signer_token: Option<String>,
    /// Multi-tenant registry (API keys, token-bucket rate limiters, per-tier quotas).
    pub tenants: TenantRegistry,
    /// Per-tenant sandbox alias directory (`(tenant_id, alias) -> JobId`).
    pub aliases: TenantAliasDirectory,
    /// Shared-address ingress name & custom-domain ownership directory (Issue #105).
    pub ingress: IngressDirectory,
    /// Certificate & private key source keyed by `(tenant_id, cert_id)` (Issue #105).
    pub certs: CertificateKeySource,
    /// Revocable bearer tokens for authenticated services (issue #210).
    pub service_tokens: ServiceTokenStore,
    /// Revocable router credentials scoped to one `(tenant_id, service_id)` (issue #433).
    pub router_tokens: RouterTokenStore,
    /// Tenant-scoped 5-field UTC cron triggers (Roadmap Step 4).
    pub cron_triggers: CronTriggerStore,
    /// Tenant-isolated workflow definitions and durable step-state run store (Step 4).
    pub workflows: WorkflowStore,
    /// Tenant-scoped encrypted secrets store (`/v1/secrets`, `/internal/v1/secrets/resolve`).
    pub secrets: SecretStoreHandle,
    /// Tenant billing usage/ledger store and live credit-balance admission gate.
    pub billing: BillingStoreHandle,
    /// In-memory tenant-scoped image build context ownership, named cache, and built image store.
    pub image_builds: ImageBuildStore,
    /// Tenant-scoped named images and named snapshots registry (Wave 2B #2897).
    pub named_registry: NamedRegistryHandle,
    /// Streaming byte and entry budgets enforced on `POST /v1/image-builds/contexts`.
    pub context_upload_limits: ContextUploadLimits,
    /// Overall deadline for a single streaming context upload (default [`CONTEXT_UPLOAD_DEADLINE`]).
    pub context_upload_deadline: Duration,
    /// Maximum concurrently streaming `POST /v1/image-builds/contexts` uploads
    /// (default [`MAX_CONCURRENT_CONTEXT_UPLOADS`], 8).
    pub max_concurrent_context_uploads: usize,
    /// Optional pluggable scale-from-zero wakeup handler for `POST /v1/internal/ingress/wakeup`.
    pub ingress_wakeup_handler: Option<Arc<dyn IngressWakeupHandler>>,
    /// Optional pluggable remote TLS 1.3 signer for `POST /v1/internal/ingress/sign`.
    pub ingress_remote_signer: Option<Arc<dyn IngressRemoteSigner>>,
    /// Per-tenant token-bucket rate limit enforced on `POST /v1/internal/ingress/sign`.
    pub ingress_sign_rate_limit: IngressSignRateLimit,
    /// Optional live C0 membership bridge for replicated worker listing and shard discovery.
    pub membership: Option<MembershipApiBridge>,
    /// Blob store for specs composed from a create's `image`, `argv`, `env` and `tty`, with
    /// the image aliases. Without it such a create is refused with `501`.
    pub spec_store: Option<SpecStore>,
    /// Hard cap on concurrently serviced HTTP client connections.
    pub max_connections: usize,
    /// Overall per-request read deadline covering headers + body (prevents slowloris stalls).
    pub request_read_timeout: Duration,
    /// Per-RPC connect/read/write timeout when calling a remote `LogServer`.
    pub log_rpc_timeout: Duration,
    /// Connect/read/write timeout when delivering direct `TerminateRequest` frames to workers.
    pub worker_rpc_timeout: Duration,
    /// Optional SPIFFE X.509-SVID mTLS 1.3 connector for outbound worker RPCs
    /// (`terminate`, `snapshot`, `exec`, and console `/output` & `/attach`).
    pub worker_mtls: Option<Arc<mtls::ApiMtlsConnector>>,
    /// Maximum time `POST /v1/sandboxes/<id>/terminate` waits for a `Pending` job to be placed.
    pub terminate_wait_timeout: Duration,
    /// Default wait timeout (ms) for `POST /v1/sandboxes?wait=true` when caller omits `wait_timeout_ms`.
    pub default_wait_timeout_ms: u64,
    /// Key shared with workers (`--peer-key-file`) that signs console requests to their
    /// `--listen` port; without one they are sent unsigned, which only a loopback worker serves.
    pub peer_key: Option<Vec<u8>>,
    /// Accept `"tier":"batch"` creates. Off by default (interim rollout gate): turn it on only once
    /// every log replica, scheduler and API front runs a build at or after `c468eec`.
    pub enable_batch_tier: bool,
    /// Optional Ed25519 attach ticket issuer for `POST /v1/sandboxes/<id>/attach-ticket`.
    /// When `None`, the endpoint returns `501 Not Implemented`.
    pub attach_ticket_issuer: Option<Arc<rvisor_infra_svid::AttachTicketIssuer>>,
    /// TTL in milliseconds for issued direct-attach tickets.
    pub attach_ticket_ttl_ms: u64,
    /// Optional Ed25519 data grant issuer for `POST /v1/sandboxes/<id>/data-grants` and
    /// `POST /internal/v1/sandboxes/<id>/data-grants`.
    /// When `None`, the endpoints return `501 Not Implemented`.
    pub data_grant_issuer: Option<Arc<rvisor_infra_svid::DataGrantIssuer>>,
    /// Default target data service audience embedded in issued [`rvisor_protocol::DataGrant`]s
    /// (for example `"rvisor.local/data"`).
    pub data_grant_audience: Option<String>,
    /// Default TTL in milliseconds for issued [`rvisor_protocol::DataGrant`]s when omitted by
    /// the caller (bounded by [`MAX_DATA_GRANT_TTL_MS`]).
    pub data_grant_default_ttl_ms: u64,
    /// Maximum concurrently parked `GET /v1/internal/ingress/version` long-poll waiters
    /// (default [`DEFAULT_MAX_VERSION_WAITERS`], 64).
    ///
    /// Clamped at startup to `min(max_version_waiters, max_connections / 4)` (`0` when
    /// `max_connections <= 1`, and for any `max_connections < 4`, in which case long-polls return
    /// `503 too_many_waiters` immediately). Alongside `attaches` at `(max_connections / 2).max(1)`,
    /// this leaves room for ordinary requests:
    /// - `max_connections = 1`: 0 version waiters (1 attach)
    /// - `max_connections = 2`: 0 version waiters (1 attach, 1 ordinary)
    /// - `max_connections = 8`: 2 version waiters (4 attaches, 2 ordinary)
    /// - `max_connections = 128`: 32 version waiters (64 attaches, 32 ordinary)
    /// - `max_connections = 256`: 64 version waiters (128 attaches, 64 ordinary)
    /// - `max_connections = 1024`: 64 version waiters (default cap; 512 attaches, 448 ordinary)
    pub max_version_waiters: usize,
    /// Optional edge address advertised in issued attach tickets (`target_kind = "edge"`).
    /// When `None`, tickets target the sandbox's placed worker address (`target_kind = "worker"`).
    pub attach_ticket_edge_addr: Option<String>,
    /// Interval between background tunnel reconciliation rounds (default [`TUNNEL_WATCH_INTERVAL`]).
    pub tunnel_watch_interval: Duration,
    /// Maximum tunnel-owning jobs reconciled per watcher round (default [`DEFAULT_TUNNEL_WATCH_BUDGET`]).
    pub tunnel_watch_budget: usize,
    /// Optional HMAC-SHA256 key bytes deriving sandbox tunnel tokens (`--tunnel-token-key-file`);
    /// must be at least [`MIN_TUNNEL_TOKEN_KEY_LEN`] bytes when set. Drawn randomly at start if `None`.
    pub tunnel_token_key: Option<Vec<u8>>,
    /// Optional `rvisor-infra-data` endpoints for durable, shared function pool persistence,
    /// unified `ControlStore` (`rvisor.control`), cross-front revocation watching, and singleton
    /// leases. When empty, uses the default in-memory / single-front mode.
    pub data_addrs: Vec<String>,
    /// Optional TLS 1.3 mTLS client config presenting an `SvidRoleKind::Api` leaf SVID for
    /// outbound `ControlStore` connections to `rvisor-infra-data`.
    pub control_store_mtls: Option<Arc<rustls::ClientConfig>>,
    /// Lease TTL (ms) for distributed `idle_pause` and `tunnel_watcher` singletons
    /// (default [`DEFAULT_SINGLETON_LEASE_TTL_MS`], 5,000 ms).
    pub singleton_lease_ttl_ms: u64,
    /// Optional hook invoked on every cross-front [`RevocationEvent`] received via `DictChanges`.
    pub revocation_callback: Option<RevocationCallback>,
    /// Configuration for the bounded shard outbox, Parquet partition width, and bounded hot cache.
    pub history_store_config: HistoryStoreConfig,
    /// Optional [`rvisor_blob::BlobStore`] backing per-project Parquet history segments
    /// (defaults to an in-memory store when `None`).
    pub history_blob_store: Option<Arc<dyn rvisor_blob::BlobStore>>,
    /// Hold duration keeping a function revision's desired count at least 1 after an admission.
    pub admission_hold: Duration,
    /// Warm admission validity window (ms) returned when at least one replica is ready.
    pub admission_valid_ms: u64,
    /// Maximum age of an autoscaler queue sample before depth checks stop refusing admissions.
    pub admission_sample_stale: Duration,
    /// Optional wall-clock override (Unix ms) for admission hold and sample staleness checks.
    pub clock: Option<Arc<dyn Fn() -> u64 + Send + Sync>>,
    /// Optional background sweep interval for idle auto-pause (`None` disables the background
    /// sweeper so callers/tests can drive [`ApiServer::sweep_idle_pauses_once`] explicitly).
    pub idle_pause_sweep_interval: Option<Duration>,
    /// Optional worker enrollment HTTP/1.1 + mTLS 1.3 server (`--enroll-listen` /
    /// `--enroll-mtls-listen`) mounted alongside the public and internal API listeners.
    pub enrollment: Option<ApiEnrollmentConfig>,
    /// Optional multi-region fallback router (`#2902`).
    pub region_fallback: Option<Arc<RegionFallbackRouter>>,
    /// Durable tenant-scoped mesh ID registry (`#1479`).
    pub meshes: Arc<MeshStore>,
}

impl fmt::Debug for ApiConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ApiConfig")
            .field("listen_addr", &self.listen_addr)
            .field("internal_listen_addr", &self.internal_listen_addr)
            .field(
                "internal_mtls_config",
                &self.internal_mtls_config.as_ref().map(|_| "<configured>"),
            )
            .field("rpc_listen_addr", &self.rpc_listen_addr)
            .field(
                "rpc_tls_pem",
                &self.rpc_tls_pem.as_ref().map(|_| "<redacted>"),
            )
            .field("backend", &self.backend)
            .field("api_key", &self.api_key.as_ref().map(|_| "<redacted>"))
            .field(
                "ingress_signer_token",
                &self.ingress_signer_token.as_ref().map(|_| "<redacted>"),
            )
            .field("tenants", &self.tenants)
            .field("aliases", &self.aliases)
            .field("ingress", &self.ingress)
            .field("certs", &self.certs)
            .field("service_tokens", &self.service_tokens)
            .field("router_tokens", &self.router_tokens)
            .field("cron_triggers", &self.cron_triggers)
            .field("workflows", &self.workflows)
            .field("secrets", &self.secrets)
            .field("billing", &self.billing)
            .field(
                "ingress_wakeup_handler",
                &self.ingress_wakeup_handler.as_ref().map(|_| "<custom>"),
            )
            .field(
                "ingress_remote_signer",
                &self.ingress_remote_signer.as_ref().map(|_| "<custom>"),
            )
            .field("ingress_sign_rate_limit", &self.ingress_sign_rate_limit)
            .field("membership", &self.membership)
            .field("image_builds", &self.image_builds)
            .field("named_registry", &self.named_registry)
            .field("context_upload_limits", &self.context_upload_limits)
            .field("context_upload_deadline", &self.context_upload_deadline)
            .field(
                "max_concurrent_context_uploads",
                &self.max_concurrent_context_uploads,
            )
            .field(
                "spec_store",
                &self.spec_store.as_ref().map(SpecStore::image_alias_count),
            )
            .field("max_connections", &self.max_connections)
            .field("request_read_timeout", &self.request_read_timeout)
            .field("log_rpc_timeout", &self.log_rpc_timeout)
            .field("worker_rpc_timeout", &self.worker_rpc_timeout)
            .field("worker_mtls", &self.worker_mtls)
            .field("terminate_wait_timeout", &self.terminate_wait_timeout)
            .field("default_wait_timeout_ms", &self.default_wait_timeout_ms)
            .field("peer_key", &self.peer_key.as_ref().map(|_| "<redacted>"))
            .field("enable_batch_tier", &self.enable_batch_tier)
            .field(
                "attach_ticket_issuer",
                &self.attach_ticket_issuer.as_ref().map(|_| "<configured>"),
            )
            .field("attach_ticket_ttl_ms", &self.attach_ticket_ttl_ms)
            .field(
                "data_grant_issuer",
                &self.data_grant_issuer.as_ref().map(|_| "<configured>"),
            )
            .field("data_grant_audience", &self.data_grant_audience)
            .field("data_grant_default_ttl_ms", &self.data_grant_default_ttl_ms)
            .field("max_version_waiters", &self.max_version_waiters)
            .field("attach_ticket_edge_addr", &self.attach_ticket_edge_addr)
            .field("tunnel_watch_interval", &self.tunnel_watch_interval)
            .field("tunnel_watch_budget", &self.tunnel_watch_budget)
            .field(
                "tunnel_token_key",
                &self.tunnel_token_key.as_ref().map(|_| "<redacted>"),
            )
            .field("data_addrs", &self.data_addrs)
            .field(
                "control_store_mtls",
                &self.control_store_mtls.as_ref().map(|_| "<mtls-api>"),
            )
            .field("singleton_lease_ttl_ms", &self.singleton_lease_ttl_ms)
            .field(
                "revocation_callback",
                &self.revocation_callback.as_ref().map(|_| "<custom>"),
            )
            .field("history_store_config", &self.history_store_config)
            .field(
                "history_blob_store",
                &self.history_blob_store.as_ref().map(|_| "<configured>"),
            )
            .field("admission_hold", &self.admission_hold)
            .field("admission_valid_ms", &self.admission_valid_ms)
            .field("admission_sample_stale", &self.admission_sample_stale)
            .field("clock", &self.clock.as_ref().map(|_| "<custom>"))
            .field("idle_pause_sweep_interval", &self.idle_pause_sweep_interval)
            .field("enrollment", &self.enrollment)
            .field(
                "region_fallback",
                &self.region_fallback.as_ref().map(|_| "<configured>"),
            )
            .field("meshes", &"<configured>")
            .finish()
    }
}

impl ApiConfig {
    /// Construct a configuration with sensible production and test defaults.
    pub fn new(listen_addr: SocketAddr, backend: ApiBackend) -> Self {
        Self {
            listen_addr,
            internal_listen_addr: SocketAddr::from(([127, 0, 0, 1], 0)),
            internal_mtls_config: None,
            rpc_listen_addr: None,
            rpc_tls_pem: None,
            backend,
            api_key: None,
            ingress_signer_token: None,
            tenants: TenantRegistry::new(),
            aliases: TenantAliasDirectory::new(),
            ingress: IngressDirectory::default(),
            certs: CertificateKeySource::new(),
            service_tokens: ServiceTokenStore::new(),
            router_tokens: RouterTokenStore::new(),
            cron_triggers: CronTriggerStore::new(),
            workflows: WorkflowStore::new(),
            secrets: SecretStoreHandle::in_memory(),
            billing: BillingStoreHandle::in_memory(),
            image_builds: ImageBuildStore::new(),
            named_registry: NamedRegistryHandle::in_memory(),
            context_upload_limits: ContextUploadLimits::default(),
            context_upload_deadline: CONTEXT_UPLOAD_DEADLINE,
            max_concurrent_context_uploads: MAX_CONCURRENT_CONTEXT_UPLOADS,
            ingress_wakeup_handler: None,
            ingress_remote_signer: None,
            ingress_sign_rate_limit: IngressSignRateLimit::default(),
            membership: None,
            spec_store: None,
            max_connections: DEFAULT_MAX_CONNECTIONS,
            max_version_waiters: DEFAULT_MAX_VERSION_WAITERS,
            request_read_timeout: http::DEFAULT_REQUEST_READ_TIMEOUT,
            log_rpc_timeout: DEFAULT_LOG_RPC_TIMEOUT,
            worker_rpc_timeout: DEFAULT_WORKER_RPC_TIMEOUT,
            worker_mtls: None,
            terminate_wait_timeout: DEFAULT_TERMINATE_WAIT_TIMEOUT,
            default_wait_timeout_ms: DEFAULT_WAIT_TIMEOUT_MS,
            peer_key: None,
            enable_batch_tier: false,
            attach_ticket_issuer: None,
            attach_ticket_ttl_ms: rvisor_protocol::DEFAULT_ATTACH_TICKET_TTL_MS,
            attach_ticket_edge_addr: None,
            data_grant_issuer: None,
            data_grant_audience: None,
            data_grant_default_ttl_ms: DEFAULT_DATA_GRANT_TTL_MS,
            tunnel_watch_interval: TUNNEL_WATCH_INTERVAL,
            tunnel_watch_budget: DEFAULT_TUNNEL_WATCH_BUDGET,
            tunnel_token_key: None,
            data_addrs: Vec::new(),
            control_store_mtls: None,
            singleton_lease_ttl_ms: DEFAULT_SINGLETON_LEASE_TTL_MS,
            revocation_callback: None,
            history_store_config: HistoryStoreConfig::default(),
            history_blob_store: None,
            admission_hold: ADMISSION_HOLD,
            admission_valid_ms: ADMISSION_VALID,
            admission_sample_stale: ADMISSION_SAMPLE_STALE,
            clock: None,
            idle_pause_sweep_interval: Some(DEFAULT_IDLE_PAUSE_SWEEP_INTERVAL),
            enrollment: None,
            region_fallback: None,
            meshes: Arc::new(MeshStore::in_memory()),
        }
    }

    /// Attach a [`RegionFallbackRouter`] for multi-region failover on sandbox create (`#2902`).
    pub fn with_region_fallback_router(mut self, router: Arc<RegionFallbackRouter>) -> Self {
        self.region_fallback = Some(router);
        self
    }

    /// Supply a durable [`MeshStore`] for tenant-scoped mesh ID management (`#1479`).
    pub fn with_mesh_store(mut self, meshes: Arc<MeshStore>) -> Self {
        self.meshes = meshes;
        self
    }

    /// Override the background tunnel reconciliation interval (primarily for tests).
    pub fn with_tunnel_watch_interval(mut self, interval: Duration) -> Self {
        self.tunnel_watch_interval = interval;
        self
    }

    /// Override the maximum jobs examined per background tunnel reconciliation round.
    pub fn with_tunnel_watch_budget(mut self, budget: usize) -> Self {
        self.tunnel_watch_budget = budget;
        self
    }

    /// Configure the HMAC-SHA256 key used to derive sandbox tunnel tokens.
    pub fn with_tunnel_token_key(mut self, key: Option<Vec<u8>>) -> Self {
        self.tunnel_token_key = key;
        self
    }

    /// Configure one or more `rvisor-infra-data` endpoints for durable function pool persistence
    /// and the unified `ControlStore` (`rvisor.control`).
    pub fn with_data_addrs(mut self, addrs: Vec<String>) -> Self {
        self.data_addrs = addrs;
        self
    }

    /// Attach an `SvidRoleKind::Api` mTLS `ClientConfig` for outbound `ControlStore` connections
    /// to `rvisor-infra-data`.
    pub fn with_control_store_mtls(mut self, tls_config: Arc<rustls::ClientConfig>) -> Self {
        self.control_store_mtls = Some(tls_config);
        self
    }

    /// Override the distributed singleton lease TTL (ms) for `idle_pause` and `tunnel_watcher`.
    pub fn with_singleton_lease_ttl_ms(mut self, ttl_ms: u64) -> Self {
        self.singleton_lease_ttl_ms = ttl_ms;
        self
    }

    /// Register a callback invoked whenever the `DictChanges` revocation watcher applies an event.
    pub fn with_revocation_callback(mut self, cb: RevocationCallback) -> Self {
        self.revocation_callback = Some(cb);
        self
    }

    /// Override the bounded outbox / hot cache / Parquet partition configuration for `HistoryStore`.
    pub fn with_history_store_config(mut self, cfg: HistoryStoreConfig) -> Self {
        self.history_store_config = cfg;
        self
    }

    /// Attach a [`rvisor_blob::BlobStore`] for persisting per-project Parquet history segments.
    pub fn with_history_blob_store(mut self, store: Arc<dyn rvisor_blob::BlobStore>) -> Self {
        self.history_blob_store = Some(store);
        self
    }

    /// Override the hold duration after a function admission (defaults to [`ADMISSION_HOLD`]).
    pub fn with_admission_hold(mut self, hold: Duration) -> Self {
        self.admission_hold = hold;
        self
    }

    /// Override the warm admission validity window in milliseconds (defaults to [`ADMISSION_VALID`]).
    pub fn with_admission_valid_ms(mut self, valid_ms: u64) -> Self {
        self.admission_valid_ms = valid_ms;
        self
    }

    /// Override the sample staleness bound for `max_queued` checks (defaults to
    /// [`ADMISSION_SAMPLE_STALE`]).
    pub fn with_admission_sample_stale(mut self, stale: Duration) -> Self {
        self.admission_sample_stale = stale;
        self
    }

    /// Override the wall clock (Unix milliseconds) used for admission hold and staleness checks.
    pub fn with_clock(mut self, clock: Arc<dyn Fn() -> u64 + Send + Sync>) -> Self {
        self.clock = Some(clock);
        self
    }

    /// Override (or disable with `None`) the background idle-pause sweep interval.
    pub fn with_idle_pause_sweep_interval(mut self, interval: Option<Duration>) -> Self {
        self.idle_pause_sweep_interval = interval;
        self
    }

    /// Set the key shared with workers that signs console requests.
    pub fn with_peer_key(mut self, key: Option<Vec<u8>>) -> Self {
        self.peer_key = key;
        self
    }

    /// Configure an optional legacy/admin Bearer API key (empty or whitespace-only keys are treated as unset).
    pub fn with_api_key(mut self, api_key: Option<String>) -> Self {
        self.api_key = normalize_api_key(api_key);
        self
    }

    /// Configure the dedicated internal HTTP/1.1 listener address (supports `127.0.0.1:0`),
    /// serving `/internal/v1/*` routes.
    pub fn with_internal_listen(mut self, addr: SocketAddr) -> Self {
        self.internal_listen_addr = addr;
        self
    }

    /// Enable SPIFFE X.509-SVID mTLS 1.3 on the dedicated internal HTTP/1.1 listener.
    pub fn with_internal_mtls(mut self, config: mtls::ApiMtlsConfig) -> Self {
        self.internal_mtls_config = Some(config);
        self
    }

    /// Enable the `rvisor-rpc` (`RVRP`) binary SDK edge server on `addr` (supports `127.0.0.1:0`).
    pub fn with_rpc_listen(mut self, addr: SocketAddr) -> Self {
        self.rpc_listen_addr = Some(addr);
        self
    }

    /// Enable `rustls` TLS 1.3 on the `RVRP` binary SDK edge server using PEM-encoded
    /// certificate chain and private key bytes.
    pub fn with_rpc_tls_pem(mut self, cert_pem: Vec<u8>, key_pem: Vec<u8>) -> Self {
        self.rpc_tls_pem = Some((cert_pem, key_pem));
        self
    }

    /// Configure an optional dedicated Bearer token for internal ingress certificate fetch
    /// and remote TLS signing (empty or whitespace-only tokens are treated as unset).
    pub fn with_ingress_signer_token(mut self, token: Option<String>) -> Self {
        self.ingress_signer_token = normalize_api_key(token);
        self
    }

    /// Supply a pre-populated [`TenantRegistry`].
    pub fn with_tenants(mut self, tenants: TenantRegistry) -> Self {
        self.tenants = tenants;
        self
    }

    /// Supply a pre-populated [`TenantAliasDirectory`].
    pub fn with_aliases(mut self, aliases: TenantAliasDirectory) -> Self {
        self.aliases = aliases;
        self
    }

    /// Supply a custom [`IngressDirectory`] (for example with a custom platform apps domain).
    pub fn with_ingress(mut self, ingress: IngressDirectory) -> Self {
        self.ingress = ingress;
        self
    }

    /// Supply a pre-populated [`CertificateKeySource`].
    pub fn with_certs(mut self, certs: CertificateKeySource) -> Self {
        self.certs = certs;
        self
    }

    /// Supply a pre-populated [`ServiceTokenStore`].
    pub fn with_service_tokens(mut self, tokens: ServiceTokenStore) -> Self {
        self.service_tokens = tokens;
        self
    }

    /// Supply a pre-populated [`RouterTokenStore`] for scoped service router credentials.
    pub fn with_router_tokens(mut self, tokens: RouterTokenStore) -> Self {
        self.router_tokens = tokens;
        self
    }

    /// Supply a pre-populated [`WorkflowStore`] for `/v1/workflows`.
    pub fn with_workflows(mut self, workflows: WorkflowStore) -> Self {
        self.workflows = workflows;
        self
    }

    /// Supply a custom [`SecretStoreHandle`] for `/v1/secrets` and `/internal/v1/secrets/resolve`.
    pub fn with_secrets(mut self, secrets: SecretStoreHandle) -> Self {
        self.secrets = secrets;
        self
    }

    /// Supply a [`BillingStoreHandle`] and enable live `402 quota_exhausted` credit admission
    /// enforcement on sandbox creation.
    pub fn with_billing(mut self, billing: BillingStoreHandle) -> Self {
        self.billing = billing.with_enforce_credit_admission(true);
        self
    }

    /// Supply a [`BillingStoreHandle`] with live `402 quota_exhausted` credit admission
    /// enforcement explicitly enabled.
    pub fn with_billing_enforced(mut self, billing: BillingStoreHandle) -> Self {
        self.billing = billing.with_enforce_credit_admission(true);
        self
    }

    /// Supply a [`BillingStoreHandle`] preserving its existing [`BillingStoreConfig`].
    pub fn with_billing_handle(mut self, billing: BillingStoreHandle) -> Self {
        self.billing = billing;
        self
    }

    /// Attach a custom [`IngressWakeupHandler`] for `POST /v1/internal/ingress/wakeup`.
    pub fn with_ingress_wakeup_handler(mut self, handler: Arc<dyn IngressWakeupHandler>) -> Self {
        self.ingress_wakeup_handler = Some(handler);
        self
    }

    /// Attach a custom [`IngressRemoteSigner`] for `POST /v1/internal/ingress/sign`.
    pub fn with_ingress_remote_signer(mut self, signer: Arc<dyn IngressRemoteSigner>) -> Self {
        self.ingress_remote_signer = Some(signer);
        self
    }

    /// Override the per-tenant token-bucket rate limit enforced on `POST /v1/internal/ingress/sign`.
    pub fn with_ingress_sign_rate_limit(mut self, rate_limit: IngressSignRateLimit) -> Self {
        self.ingress_sign_rate_limit = rate_limit;
        self
    }

    /// Attach a live [`MembershipApiBridge`] so worker listing endpoints serve live C0 state.
    pub fn with_membership(mut self, membership: MembershipApiBridge) -> Self {
        self.membership = Some(membership);
        self
    }

    /// Accept creates that name `image`, `argv`, `env` and `tty`, writing their specs to `specs`.
    pub fn with_spec_store(mut self, specs: SpecStore) -> Self {
        self.spec_store = Some(specs);
        self
    }

    /// Supply a pre-populated [`ImageBuildStore`].
    pub fn with_image_builds(mut self, image_builds: ImageBuildStore) -> Self {
        self.image_builds = image_builds;
        self
    }

    /// Supply a pre-configured [`rvisor_infra_registry::ManifestRegistry`] for tenant-scoped
    /// named images and named snapshots (`/v1/images/*`, `/v1/snapshots/*`).
    pub fn with_named_registry(
        mut self,
        registry: Arc<rvisor_infra_registry::ManifestRegistry>,
    ) -> Self {
        self.named_registry = NamedRegistryHandle::new(registry);
        self
    }

    /// Override the unreferenced context expiry grace on [`Self::image_builds`].
    pub fn with_image_build_context_grace(mut self, grace: Duration) -> Self {
        self.image_builds = self.image_builds.with_context_grace(grace);
        self
    }

    /// Override the streaming byte and entry budgets on `POST /v1/image-builds/contexts`.
    pub fn with_context_upload_limits(
        mut self,
        max_uncompressed_bytes: u64,
        max_entries: usize,
    ) -> Self {
        self.context_upload_limits = ContextUploadLimits {
            max_uncompressed_bytes,
            max_entries,
        };
        self
    }

    /// Override the overall deadline for a single streaming context upload.
    pub fn with_context_upload_deadline(mut self, deadline: Duration) -> Self {
        self.context_upload_deadline = deadline;
        self
    }

    /// Override the maximum number of concurrently streaming context uploads.
    pub fn with_max_concurrent_context_uploads(mut self, max_uploads: usize) -> Self {
        self.max_concurrent_context_uploads = max_uploads;
        self
    }

    /// Override the maximum concurrent HTTP client connections.
    pub fn with_max_connections(mut self, max_connections: usize) -> Self {
        self.max_connections = max_connections.max(1);
        self
    }

    /// Override the maximum concurrently parked `GET /v1/internal/ingress/version` waiters.
    pub fn with_max_version_waiters(mut self, max_waiters: usize) -> Self {
        self.max_version_waiters = max_waiters;
        self
    }

    /// Override the overall per-request HTTP header+body read timeout.
    pub fn with_request_read_timeout(mut self, timeout: Duration) -> Self {
        self.request_read_timeout = timeout;
        self
    }

    /// Override the timeout for remote `LogClient` RPCs.
    pub fn with_log_rpc_timeout(mut self, timeout: Duration) -> Self {
        self.log_rpc_timeout = timeout;
        self
    }

    /// Override the timeout for direct worker `TerminateRequest` TCP calls.
    pub fn with_worker_rpc_timeout(mut self, timeout: Duration) -> Self {
        self.worker_rpc_timeout = timeout;
        self
    }

    /// Enable SPIFFE X.509-SVID mTLS 1.3 on all outbound worker RPCs.
    pub fn with_worker_mtls(mut self, connector: Arc<mtls::ApiMtlsConnector>) -> Self {
        self.worker_mtls = Some(connector);
        self
    }

    /// Override the maximum time `terminate` waits for a newly created job to be placed.
    pub fn with_terminate_wait_timeout(mut self, timeout: Duration) -> Self {
        self.terminate_wait_timeout = timeout;
        self
    }

    /// Accept or refuse `JobTier::Batch` creates (see [`Self::enable_batch_tier`]).
    pub fn with_batch_tier(mut self, enabled: bool) -> Self {
        self.enable_batch_tier = enabled;
        self
    }

    /// Override the default wait-ready timeout for `POST /v1/sandboxes?wait=true`.
    pub fn with_default_wait_timeout(mut self, timeout: Duration) -> Self {
        self.default_wait_timeout_ms =
            u64::try_from(timeout.as_millis()).unwrap_or(DEFAULT_WAIT_TIMEOUT_MS);
        self
    }

    /// Enable direct-attach ticket issuance with the given [`rvisor_infra_svid::AttachTicketIssuer`].
    pub fn with_attach_ticket_issuer(
        mut self,
        issuer: Arc<rvisor_infra_svid::AttachTicketIssuer>,
    ) -> Self {
        self.attach_ticket_issuer = Some(issuer);
        self
    }

    /// Override the TTL (in milliseconds) for issued direct-attach tickets.
    pub fn with_attach_ticket_ttl_ms(mut self, ttl_ms: u64) -> Self {
        self.attach_ticket_ttl_ms = ttl_ms;
        self
    }

    /// Advertise an edge endpoint address (`target_kind = "edge"`) in issued direct-attach tickets.
    pub fn with_attach_ticket_edge_addr(mut self, addr: Option<String>) -> Self {
        self.attach_ticket_edge_addr = addr;
        self
    }

    /// Mount an [`rvisor_infra_svid::EnrollmentHttpServer`] alongside the API server.
    pub fn with_enrollment(mut self, enrollment: ApiEnrollmentConfig) -> Self {
        self.enrollment = Some(enrollment);
        self
    }

    /// Enable job-scoped [`rvisor_protocol::DataGrant`] issuance with the given
    /// [`rvisor_infra_svid::DataGrantIssuer`].
    pub fn with_data_grant_issuer(
        mut self,
        issuer: Arc<rvisor_infra_svid::DataGrantIssuer>,
    ) -> Self {
        self.data_grant_issuer = Some(issuer);
        self
    }

    /// Set the default target data service audience for issued [`rvisor_protocol::DataGrant`]s.
    pub fn with_data_grant_audience(mut self, audience: impl Into<String>) -> Self {
        self.data_grant_audience = Some(audience.into());
        self
    }

    /// Override the default TTL (in milliseconds) for issued [`rvisor_protocol::DataGrant`]s.
    pub fn with_data_grant_default_ttl_ms(mut self, ttl_ms: u64) -> Self {
        self.data_grant_default_ttl_ms = ttl_ms;
        self
    }
}

/// Compute the effective cap on parked `GET /v1/internal/ingress/version` waiters:
/// at most `max_connections / 4` (`0` when `max_connections <= 1`), bounded by `configured`.
pub(crate) fn effective_max_version_waiters(configured: usize, max_connections: usize) -> usize {
    if max_connections <= 1 {
        return 0;
    }
    configured.min(max_connections / 4)
}

fn normalize_api_key(key: Option<String>) -> Option<String> {
    key.and_then(|k| {
        let trimmed = k.trim();
        if trimmed.is_empty() {
            None
        } else {
            Some(trimmed.to_owned())
        }
    })
}

struct ClientSlotGuard {
    active_clients: Arc<(Mutex<usize>, Condvar)>,
}

impl Drop for ClientSlotGuard {
    fn drop(&mut self) {
        let (lock, cv) = &*self.active_clients;
        let mut count = lock.lock().unwrap_or_else(|p| p.into_inner());
        *count = count.saturating_sub(1);
        cv.notify_all();
    }
}

/// Running HTTP/1.1 API v1 server instance (with optional `RVRP` binary SDK edge server),
/// bounded worker threads, and clean shutdown.
pub struct ApiServer {
    addr: SocketAddr,
    internal_addr: SocketAddr,
    stop: Arc<AtomicBool>,
    state: Arc<ApiState>,
    accept_thread: Option<JoinHandle<()>>,
    internal_accept_thread: Option<JoinHandle<()>>,
    tunnel_watch_wake: Arc<(Mutex<bool>, Condvar)>,
    tunnel_watch_thread: Option<JoinHandle<()>>,
    idle_pause_wake: Arc<(Mutex<bool>, Condvar)>,
    idle_pause_thread: Option<JoinHandle<()>>,
    revocation_watcher: Option<RevocationWatcher>,
    active_clients: Arc<(Mutex<usize>, Condvar)>,
    rpc_server: Option<rvisor_rpc::RvrpServer>,
    enrollment_server: Option<rvisor_infra_svid::EnrollmentHttpServer>,
}

impl ApiServer {
    /// Bind `config.listen_addr` (and optional `config.rpc_listen_addr`) and start serving
    /// HTTP/1.1 API v1 (and optional `RVRP` binary SDK edge) requests.
    pub fn start(config: ApiConfig) -> io::Result<Self> {
        if config.rpc_tls_pem.is_some() && config.rpc_listen_addr.is_none() {
            return Err(io::Error::new(
                ErrorKind::InvalidInput,
                "rpc_tls_pem requires rpc_listen_addr to be set",
            ));
        }

        let backend = LogBackend::from_config(config.backend, config.log_rpc_timeout)?;
        let listener = match TcpListener::bind(config.listen_addr) {
            Ok(l) => l,
            Err(err) => {
                backend.shutdown();
                return Err(err);
            }
        };
        let local_addr = match listener.local_addr() {
            Ok(a) => a,
            Err(err) => {
                backend.shutdown();
                return Err(err);
            }
        };
        let stop = Arc::new(AtomicBool::new(false));
        let active_clients = Arc::new((Mutex::new(0usize), Condvar::new()));
        let max_connections = config.max_connections.max(1);
        let request_read_timeout = config.request_read_timeout;
        let context_upload_deadline = config.context_upload_deadline;
        let raw_api_key = normalize_api_key(config.api_key);
        let admin_key = match raw_api_key
            .as_deref()
            .map(AdminKeyHash::from_plaintext)
            .transpose()
        {
            Ok(k) => k,
            Err(msg) => {
                backend.shutdown();
                return Err(io::Error::other(msg));
            }
        };
        let ingress_signer_key = match normalize_api_key(config.ingress_signer_token)
            .map(|k| AdminKeyHash::from_plaintext(&k))
            .transpose()
        {
            Ok(k) => k,
            Err(msg) => {
                backend.shutdown();
                return Err(io::Error::other(msg));
            }
        };

        let tunnel_token_key = match config.tunnel_token_key {
            Some(ref bytes) => {
                if bytes.len() < MIN_TUNNEL_TOKEN_KEY_LEN {
                    backend.shutdown();
                    return Err(io::Error::new(
                        ErrorKind::InvalidInput,
                        format!(
                            "tunnel_token_key must be at least {MIN_TUNNEL_TOKEN_KEY_LEN} bytes"
                        ),
                    ));
                }
                ring::hmac::Key::new(ring::hmac::HMAC_SHA256, bytes)
            }
            None => {
                let mut key = [0u8; MIN_TUNNEL_TOKEN_KEY_LEN];
                if let Err(msg) = tenancy::fill_random_bytes(&mut key) {
                    backend.shutdown();
                    return Err(io::Error::other(msg));
                }
                ring::hmac::Key::new(ring::hmac::HMAC_SHA256, &key)
            }
        };

        let data_addrs = config.data_addrs;
        let start_function_poll = !data_addrs.is_empty();
        let functions = if data_addrs.is_empty() {
            Arc::new(FunctionPoolStore::default())
        } else {
            let backing = Arc::new(function_store::DataFunctionBacking::new(data_addrs.clone()));
            match FunctionPoolStore::try_with_backing(backing, None) {
                Ok(store) => Arc::new(store),
                Err(msg) => {
                    backend.shutdown();
                    return Err(io::Error::new(ErrorKind::InvalidData, msg));
                }
            }
        };

        let control_store = if data_addrs.is_empty() {
            None
        } else {
            let mut cs_cfg = ControlStoreConfig::new(data_addrs);
            if let Some(tls_cfg) = config.control_store_mtls {
                cs_cfg = cs_cfg.with_tls_config(tls_cfg);
            }
            match ControlStore::new(cs_cfg) {
                Ok(cs) => Some(cs),
                Err(err) => {
                    functions.shutdown();
                    backend.shutdown();
                    return Err(io::Error::new(ErrorKind::InvalidInput, err.to_string()));
                }
            }
        };

        let mut front_id_bytes = [0u8; 8];
        let _ = tenancy::fill_random_bytes(&mut front_id_bytes);
        let front_id = tenancy::encode_hex(&front_id_bytes);
        let (idle_pause_lease, tunnel_watcher_lease) = match control_store.as_ref() {
            Some(cs) => {
                let idle_gate = match SingletonLeaseGate::start(
                    cs.clone(),
                    SingletonLeaseConfig::new(
                        CONTROL_LEASE_IDLE_PAUSE,
                        format!("api-{front_id}-idle-pause"),
                        config.singleton_lease_ttl_ms,
                    ),
                ) {
                    Ok(g) => Arc::new(g),
                    Err(err) => {
                        functions.shutdown();
                        backend.shutdown();
                        return Err(err);
                    }
                };
                let tunnel_gate = match SingletonLeaseGate::start(
                    cs.clone(),
                    SingletonLeaseConfig::new(
                        CONTROL_LEASE_TUNNEL_WATCHER,
                        format!("api-{front_id}-tunnel-watcher"),
                        config.singleton_lease_ttl_ms,
                    ),
                ) {
                    Ok(g) => Arc::new(g),
                    Err(err) => {
                        idle_gate.shutdown();
                        functions.shutdown();
                        backend.shutdown();
                        return Err(err);
                    }
                };
                (idle_gate, tunnel_gate)
            }
            None => (
                Arc::new(SingletonLeaseGate::always_leader(CONTROL_LEASE_IDLE_PAUSE)),
                Arc::new(SingletonLeaseGate::always_leader(
                    CONTROL_LEASE_TUNNEL_WATCHER,
                )),
            ),
        };

        let history_blobs: Arc<dyn rvisor_blob::BlobStore> = config
            .history_blob_store
            .unwrap_or_else(|| Arc::new(rvisor_blob::MemoryStore::new()));
        let history = match HistoryStore::new(
            history_blobs,
            control_store.clone(),
            config.history_store_config,
        ) {
            Ok(h) => h,
            Err(err) => {
                tunnel_watcher_lease.shutdown();
                idle_pause_lease.shutdown();
                functions.shutdown();
                backend.shutdown();
                return Err(io::Error::new(ErrorKind::InvalidInput, err.to_string()));
            }
        };

        let state = Arc::new(ApiState {
            backend,
            admin_key,
            ingress_signer_key,
            tenants: config.tenants,
            aliases: config.aliases,
            ingress: config.ingress,
            certs: config.certs,
            service_tokens: config.service_tokens,
            router_tokens: config.router_tokens,
            functions,
            workflows: config.workflows,
            secrets: config.secrets,
            billing: config.billing,
            image_builds: config.image_builds,
            named_registry: config.named_registry,
            context_upload_limits: config.context_upload_limits,
            context_upload_slots: image_build_contexts::ContextUploadSlots::new(
                config.max_concurrent_context_uploads,
            ),
            ingress_wakeup_handler: config.ingress_wakeup_handler,
            wake_demand: WakeDemandTracker::new(),
            version_waiters: VersionWaiterSlots::new(effective_max_version_waiters(
                config.max_version_waiters,
                max_connections,
            )),
            ingress_remote_signer: config.ingress_remote_signer,
            ingress_sign_limiter: SignRateLimiter::new(config.ingress_sign_rate_limit),
            cron_triggers: config.cron_triggers,
            membership: config.membership,
            spec_store: config.spec_store,
            worker_rpc_timeout: config.worker_rpc_timeout,
            worker_mtls: config.worker_mtls,
            terminate_wait_timeout: config.terminate_wait_timeout,
            default_wait_timeout_ms: config.default_wait_timeout_ms,
            enable_batch_tier: config.enable_batch_tier,
            stop: Arc::clone(&stop),
            attaches: console::AttachSlots::new((max_connections / 2).max(1)),
            execs: exec::ExecSlots::new((max_connections / 2).max(1)),
            peer_key: config
                .peer_key
                .as_deref()
                .map(|k| ring::hmac::Key::new(ring::hmac::HMAC_SHA256, k)),
            tunnel_token_key,
            tunnel_watch_rounds: AtomicU64::new(0),
            attach_ticket_issuer: config.attach_ticket_issuer,
            attach_ticket_ttl_ms: config.attach_ticket_ttl_ms,
            attach_ticket_edge_addr: config.attach_ticket_edge_addr,
            data_grant_issuer: config.data_grant_issuer,
            data_grant_audience: config.data_grant_audience,
            data_grant_default_ttl_ms: config.data_grant_default_ttl_ms,
            admission_hold: config.admission_hold,
            admission_valid_ms: config.admission_valid_ms,
            admission_sample_stale: config.admission_sample_stale,
            idle_tracker: Arc::new(IdleActivityTracker::with_clock(config.clock.clone())),
            clock: config.clock,
            snapshots: routes::SnapshotIdMap::new(),
            bucket_mounts: bucket_mounts::BucketMountRegistry::new(),
            self_weak: std::sync::OnceLock::new(),
            resume_ready_in_flight: Mutex::new(std::collections::HashSet::new()),
            control_store: control_store.clone(),
            history,
            idle_pause_lease,
            tunnel_watcher_lease,
            region_fallback: config.region_fallback,
            meshes: config.meshes,
        });
        let _ = state.self_weak.set(Arc::downgrade(&state));

        let revocation_watcher = match control_store.as_ref() {
            Some(cs) => {
                let wcfg = RevocationWatcherConfig {
                    on_event: config.revocation_callback,
                    ..RevocationWatcherConfig::default()
                };
                match RevocationWatcher::start(
                    cs.clone(),
                    state.tenants.clone(),
                    state.router_tokens.clone(),
                    state.service_tokens.clone(),
                    wcfg,
                ) {
                    Ok(w) => Some(w),
                    Err(err) => {
                        state.tunnel_watcher_lease.shutdown();
                        state.idle_pause_lease.shutdown();
                        state.functions.shutdown();
                        state.backend.shutdown();
                        return Err(err);
                    }
                }
            }
            None => None,
        };

        if start_function_poll {
            state
                .functions
                .start_poll_loop(Some(Arc::downgrade(&state)), FUNCTION_STORE_POLL_INTERVAL);
        }

        let rpc_server = if let Some(rpc_addr) = config.rpc_listen_addr {
            let tls = match config.rpc_tls_pem {
                Some((cert_pem, key_pem)) => {
                    match rvisor_rpc::build_server_tls_config(&cert_pem, &key_pem) {
                        Ok(cfg) => Some(cfg),
                        Err(err) => {
                            state.functions.shutdown();
                            state.backend.shutdown();
                            return Err(io::Error::new(
                                ErrorKind::InvalidInput,
                                format!("invalid RVRP TLS config: {err}"),
                            ));
                        }
                    }
                }
                None => None,
            };
            let rpc_cfg = rvisor_rpc::RvrpServerConfig {
                listen_addr: rpc_addr.to_string(),
                tls,
                ..rvisor_rpc::RvrpServerConfig::default()
            };
            let handler = Arc::new(rpc_edge::ApiRpcHandler::new(Arc::clone(&state)));
            match rvisor_rpc::RvrpServer::start(rpc_cfg, handler) {
                Ok(srv) => Some(srv),
                Err(msg) => {
                    state.functions.shutdown();
                    state.backend.shutdown();
                    return Err(io::Error::other(msg));
                }
            }
        } else {
            None
        };

        let enrollment_server = match config.enrollment {
            Some(enroll_cfg) => match start_enrollment_server(enroll_cfg, raw_api_key.as_deref()) {
                Ok(srv) => Some(srv),
                Err(err) => {
                    drop(rpc_server);
                    state.functions.shutdown();
                    state.backend.shutdown();
                    return Err(err);
                }
            },
            None => None,
        };

        enum InternalListenerKind {
            Plain(TcpListener),
            Mtls(Arc<mtls::ApiMtlsListener>),
        }

        let iaddr = config.internal_listen_addr;
        let (internal_addr, internal_listener) = match config.internal_mtls_config {
            Some(mtls_cfg) => match mtls::ApiMtlsListener::bind(iaddr, mtls_cfg) {
                Ok(ml) => {
                    let bound = match ml.local_addr() {
                        Ok(a) => a,
                        Err(err) => {
                            drop(rpc_server);
                            state.functions.shutdown();
                            state.backend.shutdown();
                            return Err(err);
                        }
                    };
                    (bound, InternalListenerKind::Mtls(Arc::new(ml)))
                }
                Err(err) => {
                    drop(rpc_server);
                    state.functions.shutdown();
                    state.backend.shutdown();
                    return Err(io::Error::other(format!(
                        "failed to bind internal mTLS listener on {iaddr}: {err}"
                    )));
                }
            },
            None => match TcpListener::bind(iaddr) {
                Ok(l) => {
                    let bound = match l.local_addr() {
                        Ok(a) => a,
                        Err(err) => {
                            drop(rpc_server);
                            state.functions.shutdown();
                            state.backend.shutdown();
                            return Err(err);
                        }
                    };
                    (bound, InternalListenerKind::Plain(l))
                }
                Err(err) => {
                    drop(rpc_server);
                    state.functions.shutdown();
                    state.backend.shutdown();
                    return Err(err);
                }
            },
        };

        let tunnel_watch_wake = Arc::new((Mutex::new(false), Condvar::new()));
        let tunnel_watch_thread = match tunnels::spawn_tunnel_watcher(
            Arc::clone(&state),
            Arc::clone(&tunnel_watch_wake),
            config.tunnel_watch_interval,
            config.tunnel_watch_budget,
        ) {
            Ok(h) => h,
            Err(err) => {
                drop(internal_listener);
                drop(rpc_server);
                state.functions.shutdown();
                state.backend.shutdown();
                return Err(err);
            }
        };

        let internal_accept_thread = {
            let ilistener = internal_listener;
            let i_stop = Arc::clone(&stop);
            let i_clients = Arc::clone(&active_clients);
            let i_state = Arc::clone(&state);
            match thread::Builder::new()
                .name("rvisor-api-internal-accept".into())
                .spawn(move || {
                    while !i_stop.load(Ordering::Acquire) {
                        enum AcceptedInternal {
                            Plain(TcpStream),
                            MtlsPending {
                                listener: Arc<mtls::ApiMtlsListener>,
                                stream: TcpStream,
                            },
                        }
                        let accepted = match &ilistener {
                            InternalListenerKind::Plain(l) => match l.accept() {
                                Ok(_) if i_stop.load(Ordering::Acquire) => break,
                                Ok((stream, _)) => Ok(AcceptedInternal::Plain(stream)),
                                Err(err) if err.kind() == ErrorKind::Interrupted => continue,
                                Err(_) => Err(()),
                            },
                            InternalListenerKind::Mtls(ml) => match ml.listener().accept() {
                                Ok(_) if i_stop.load(Ordering::Acquire) => break,
                                Ok((stream, _)) => Ok(AcceptedInternal::MtlsPending {
                                    listener: Arc::clone(ml),
                                    stream,
                                }),
                                Err(err) if err.kind() == ErrorKind::Interrupted => continue,
                                Err(_) => Err(()),
                            },
                        };
                        let stream = match accepted {
                            Ok(s) => s,
                            Err(()) => {
                                if i_stop.load(Ordering::Acquire) {
                                    break;
                                }
                                thread::sleep(ACCEPT_ERROR_BACKOFF);
                                continue;
                            }
                        };

                        let (lock, _) = &*i_clients;
                        let mut count = lock.lock().unwrap_or_else(|p| p.into_inner());
                        if *count >= max_connections {
                            drop(count);
                            drop(stream);
                            continue;
                        }
                        *count += 1;
                        drop(count);

                        let client_stop = Arc::clone(&i_stop);
                        let client_state = Arc::clone(&i_state);
                        let client_slots = Arc::clone(&i_clients);
                        let spawn_res = thread::Builder::new()
                            .name("rvisor-api-internal-conn".into())
                            .spawn(move || {
                                let _slot = ClientSlotGuard {
                                    active_clients: client_slots,
                                };
                                match stream {
                                    AcceptedInternal::Plain(s) => {
                                        http::serve_buffered_connection(
                                            s,
                                            &client_stop,
                                            request_read_timeout,
                                            |req| {
                                                dispatch_internal_listener_request(
                                                    req,
                                                    &client_state,
                                                )
                                            },
                                        );
                                    }
                                    AcceptedInternal::MtlsPending { listener, stream } => {
                                        if let Ok((mtls_stream, peer)) =
                                            listener.accept_internal_stream(stream)
                                        {
                                            http::serve_buffered_connection(
                                                mtls_stream,
                                                &client_stop,
                                                request_read_timeout,
                                                |req| {
                                                    dispatch_internal_listener_request_with_peer(
                                                        req,
                                                        &client_state,
                                                        Some(&peer),
                                                    )
                                                },
                                            );
                                        }
                                    }
                                }
                            });
                        if spawn_res.is_err() {
                            let (lock, cv) = &*i_clients;
                            let mut count = lock.lock().unwrap_or_else(|p| p.into_inner());
                            *count = count.saturating_sub(1);
                            cv.notify_all();
                        }
                    }
                }) {
                Ok(h) => Some(h),
                Err(err) => {
                    stop.store(true, Ordering::Release);
                    {
                        let (lock, cv) = &*tunnel_watch_wake;
                        let mut stopped = lock.lock().unwrap_or_else(|e| e.into_inner());
                        *stopped = true;
                        cv.notify_all();
                    }
                    let _ = tunnel_watch_thread.join();
                    drop(rpc_server);
                    state.functions.shutdown();
                    state.backend.shutdown();
                    return Err(err);
                }
            }
        };

        let accept_stop = Arc::clone(&stop);
        let accept_clients = Arc::clone(&active_clients);
        let accept_state = Arc::clone(&state);

        let accept_thread = match thread::Builder::new()
            .name("rvisor-api-accept".into())
            .spawn(move || {
                while !accept_stop.load(Ordering::Acquire) {
                    match listener.accept() {
                        Ok(_) if accept_stop.load(Ordering::Acquire) => break,
                        Ok((stream, _peer)) => {
                            let (lock, _) = &*accept_clients;
                            let mut count = lock.lock().unwrap_or_else(|p| p.into_inner());
                            if *count >= max_connections {
                                drop(count);
                                drop(stream);
                                continue;
                            }
                            *count += 1;
                            drop(count);

                            let client_stop = Arc::clone(&accept_stop);
                            let client_state = Arc::clone(&accept_state);
                            let client_slots = Arc::clone(&accept_clients);
                            let spawn_res = thread::Builder::new()
                                .name("rvisor-api-conn".into())
                                .spawn(move || {
                                    let _slot = ClientSlotGuard {
                                        active_clients: client_slots,
                                    };
                                    if let Some((handoff, stream, buffered)) =
                                        http::serve_connection(
                                            stream,
                                            &client_stop,
                                            request_read_timeout,
                                            context_upload_deadline,
                                            |req| dispatch_request(req, &client_state),
                                            |req| {
                                                image_build_contexts::is_context_upload_route(req)
                                                    || sandbox_fs::is_fs_write_route(req)
                                            },
                                            |req, body| {
                                                if sandbox_fs::is_fs_write_route(req) {
                                                    sandbox_fs::handle_write_file(
                                                        req,
                                                        body,
                                                        &client_state,
                                                    )
                                                } else {
                                                    image_build_contexts::handle_upload_context(
                                                        req,
                                                        body,
                                                        &client_state,
                                                    )
                                                }
                                            },
                                        )
                                    {
                                        match handoff {
                                            http::ConnectionHandoff::Console(upgrade) => {
                                                console::relay(
                                                    *upgrade,
                                                    stream,
                                                    buffered,
                                                    &client_state,
                                                );
                                            }
                                            http::ConnectionHandoff::ExecStream(relay) => {
                                                exec_handle::relay_stream(
                                                    *relay,
                                                    stream,
                                                    &client_stop,
                                                );
                                            }
                                            http::ConnectionHandoff::FsRead(fs_read) => {
                                                sandbox_fs::relay_read(
                                                    *fs_read,
                                                    stream,
                                                    &client_state.stop,
                                                );
                                            }
                                            http::ConnectionHandoff::FsWatch(fs_watch) => {
                                                sandbox_fs::relay_watch(
                                                    *fs_watch,
                                                    stream,
                                                    &client_state.stop,
                                                );
                                            }
                                        }
                                    }
                                });
                            if spawn_res.is_err() {
                                let (lock, cv) = &*accept_clients;
                                let mut count = lock.lock().unwrap_or_else(|p| p.into_inner());
                                *count = count.saturating_sub(1);
                                cv.notify_all();
                            }
                        }
                        Err(err) if err.kind() == ErrorKind::Interrupted => continue,
                        Err(_) => {
                            if accept_stop.load(Ordering::Acquire) {
                                break;
                            }
                            thread::sleep(ACCEPT_ERROR_BACKOFF);
                        }
                    }
                }
            }) {
            Ok(h) => h,
            Err(err) => {
                stop.store(true, Ordering::Release);
                if let Some(handle) = internal_accept_thread
                    && wake_accept(internal_addr)
                {
                    let _ = handle.join();
                }
                {
                    let (lock, cv) = &*tunnel_watch_wake;
                    let mut stopped = lock.lock().unwrap_or_else(|e| e.into_inner());
                    *stopped = true;
                    cv.notify_all();
                }
                let _ = tunnel_watch_thread.join();
                drop(rpc_server);
                state.functions.shutdown();
                state.backend.shutdown();
                return Err(err);
            }
        };

        let idle_pause_wake = Arc::new((Mutex::new(false), Condvar::new()));
        let idle_pause_thread = match config.idle_pause_sweep_interval {
            Some(interval) => match idle_pause::spawn_idle_pause_sweeper(
                Arc::clone(&state),
                Arc::clone(&idle_pause_wake),
                interval,
            ) {
                Ok(h) => Some(h),
                Err(err) => {
                    stop.store(true, Ordering::Release);
                    if wake_accept(local_addr) {
                        let _ = accept_thread.join();
                    }
                    if let Some(handle) = internal_accept_thread
                        && wake_accept(internal_addr)
                    {
                        let _ = handle.join();
                    }
                    {
                        let (lock, cv) = &*tunnel_watch_wake;
                        let mut stopped = lock.lock().unwrap_or_else(|e| e.into_inner());
                        *stopped = true;
                        cv.notify_all();
                    }
                    let _ = tunnel_watch_thread.join();
                    drop(rpc_server);
                    state.functions.shutdown();
                    state.backend.shutdown();
                    return Err(err);
                }
            },
            None => None,
        };

        Ok(Self {
            addr: local_addr,
            internal_addr,
            stop,
            state,
            accept_thread: Some(accept_thread),
            internal_accept_thread,
            tunnel_watch_wake,
            tunnel_watch_thread: Some(tunnel_watch_thread),
            idle_pause_wake,
            idle_pause_thread,
            revocation_watcher,
            active_clients,
            rpc_server,
            enrollment_server,
        })
    }

    /// Return the actual bound HTTP/1.1 socket address (useful when binding port `0`).
    pub fn local_addr(&self) -> SocketAddr {
        self.addr
    }

    /// Return the actual bound internal HTTP/1.1 socket address.
    pub fn internal_addr(&self) -> SocketAddr {
        self.internal_addr
    }

    /// Return the actual bound `RVRP` binary SDK edge socket address, if enabled.
    pub fn rpc_addr(&self) -> Option<SocketAddr> {
        self.rpc_server.as_ref().map(rvisor_rpc::RvrpServer::addr)
    }

    /// Return the actual bound plain-TCP worker enrollment listener address, if enabled.
    pub fn enroll_addr(&self) -> Option<SocketAddr> {
        self.enrollment_server
            .as_ref()
            .map(rvisor_infra_svid::EnrollmentHttpServer::plain_addr)
    }

    /// Return the actual bound mTLS 1.3 worker enrollment renewal listener address, if enabled.
    pub fn enroll_mtls_addr(&self) -> Option<SocketAddr> {
        self.enrollment_server
            .as_ref()
            .and_then(rvisor_infra_svid::EnrollmentHttpServer::mtls_addr)
    }

    /// Initiate graceful `GOAWAY` drain on the `RVRP` binary SDK edge server, if enabled.
    ///
    /// Stops accepting new `RVRP` connections and refuses new streams on open connections
    /// while letting all in-flight RPC streams complete cleanly.
    pub fn initiate_rpc_drain(&self) {
        if let Some(ref srv) = self.rpc_server {
            srv.initiate_graceful_drain();
        }
    }

    /// Access the server's live [`TenantRegistry`].
    pub fn tenants(&self) -> &TenantRegistry {
        &self.state.tenants
    }

    /// Access the server's live [`ImageBuildStore`].
    pub fn image_builds(&self) -> &ImageBuildStore {
        &self.state.image_builds
    }

    /// Access the server's live [`rvisor_infra_registry::ManifestRegistry`] for named images
    /// and named snapshots.
    pub fn named_registry(&self) -> &Arc<rvisor_infra_registry::ManifestRegistry> {
        self.state.named_registry.registry()
    }

    /// Access the server's live [`TenantAliasDirectory`].
    pub fn aliases(&self) -> &TenantAliasDirectory {
        &self.state.aliases
    }

    /// Access the server's live [`IngressDirectory`].
    pub fn ingress(&self) -> &IngressDirectory {
        &self.state.ingress
    }

    /// Access the server's live [`CronTriggerStore`].
    pub fn cron_triggers(&self) -> &CronTriggerStore {
        &self.state.cron_triggers
    }

    /// Access the server's live [`CertificateKeySource`].
    pub fn certs(&self) -> &CertificateKeySource {
        &self.state.certs
    }

    /// Access the server's live [`ServiceTokenStore`].
    pub fn service_tokens(&self) -> &ServiceTokenStore {
        &self.state.service_tokens
    }

    /// Access the server's live [`RouterTokenStore`].
    pub fn router_tokens(&self) -> &RouterTokenStore {
        &self.state.router_tokens
    }

    /// Access the server's live [`FunctionPoolStore`].
    pub fn functions(&self) -> &FunctionPoolStore {
        &self.state.functions
    }

    /// Access the server's live [`WorkflowStore`].
    pub fn workflows(&self) -> &WorkflowStore {
        &self.state.workflows
    }

    /// Access the server's live per-sandbox [`IdleActivityTracker`].
    pub fn idle_tracker(&self) -> &Arc<IdleActivityTracker> {
        &self.state.idle_tracker
    }

    /// Run one idle auto-pause sweep at `now_ms`, triggering `SnapshotMode::Stop` for every
    /// eligible idle sandbox and returning the number of sandboxes paused.
    pub fn sweep_idle_pauses_once(&self, now_ms: u64) -> usize {
        idle_pause::sweep_idle_pauses_once(&self.state, now_ms)
    }

    /// Return the currently active (non-expired) wake demand recorded for `service_id`, if any.
    pub fn wake_demand(&self, service_id: &str) -> Option<ServiceWakeDemand> {
        self.state.wake_demand.get(service_id, Instant::now())
    }

    /// Return the number of currently parked `GET /v1/internal/ingress/version` waiters.
    pub fn parked_version_waiters(&self) -> usize {
        self.state.version_waiters.active()
    }

    /// Return the number of completed background tunnel reconciliation rounds.
    pub fn tunnel_watch_rounds(&self) -> u64 {
        self.state.tunnel_watch_rounds.load(Ordering::Acquire)
    }

    /// Return the number of currently active streaming `POST /v1/image-builds/contexts` uploads.
    pub fn active_context_uploads(&self) -> usize {
        self.state.context_upload_slots.active()
    }

    /// Access the unified `rvisor.control` [`ControlStore`], when `--data-addr` is configured.
    pub fn control_store(&self) -> Option<&ControlStore> {
        self.state.control_store.as_ref()
    }

    /// Access the server's bounded outbox + Parquet + hot-cache [`HistoryStore`].
    pub fn history_store(&self) -> &HistoryStore {
        &self.state.history
    }

    /// Returns `true` iff this front currently holds the `idle_pause` singleton lease.
    pub fn is_idle_pause_leader(&self) -> bool {
        self.state.idle_pause_lease.is_leader()
    }

    /// Returns `true` iff this front currently holds the `tunnel_watcher` singleton lease.
    pub fn is_tunnel_watcher_leader(&self) -> bool {
        self.state.tunnel_watcher_lease.is_leader()
    }

    /// Access the `idle_pause` [`SingletonLeaseGate`].
    pub fn idle_pause_lease(&self) -> &Arc<SingletonLeaseGate> {
        &self.state.idle_pause_lease
    }

    /// Access the `tunnel_watcher` [`SingletonLeaseGate`].
    pub fn tunnel_watcher_lease(&self) -> &Arc<SingletonLeaseGate> {
        &self.state.tunnel_watcher_lease
    }

    /// Number of cross-front revocation events applied by the `DictChanges` watcher.
    pub fn revocation_events_applied(&self) -> u64 {
        self.revocation_watcher
            .as_ref()
            .map_or(0, RevocationWatcher::events_applied)
    }

    /// Returns `true` once the `DictChanges` revocation watcher has completed initial sync
    /// (always `true` when running in single-front mode without `--data-addr`).
    pub fn is_revocation_watcher_ready(&self) -> bool {
        self.revocation_watcher
            .as_ref()
            .is_none_or(RevocationWatcher::is_ready)
    }

    /// Block until the accept loop terminates (used by the standalone CLI binary).
    pub fn wait(&mut self) {
        if let Some(handle) = self.accept_thread.take() {
            let _ = handle.join();
        }
    }

    /// Stop accepting new connections and wait cleanly for active HTTP/RVRP client threads and
    /// per-shard batching submitters to finish.
    pub fn shutdown(&mut self) {
        self.stop.store(true, Ordering::Release);
        {
            let (lock, cv) = &*self.tunnel_watch_wake;
            let mut stopped = lock.lock().unwrap_or_else(|e| e.into_inner());
            *stopped = true;
            cv.notify_all();
        }
        {
            let (lock, cv) = &*self.idle_pause_wake;
            let mut stopped = lock.lock().unwrap_or_else(|e| e.into_inner());
            *stopped = true;
            cv.notify_all();
        }
        self.state.ingress.notify_waiters();
        if let Some(handle) = self.idle_pause_thread.take() {
            let _ = handle.join();
        }
        if let Some(handle) = self.tunnel_watch_thread.take() {
            let _ = handle.join();
        }
        if let Some(mut watcher) = self.revocation_watcher.take() {
            watcher.shutdown();
        }
        self.state.idle_pause_lease.shutdown();
        self.state.tunnel_watcher_lease.shutdown();
        if let Some(mut rpc) = self.rpc_server.take() {
            rpc.shutdown();
        }
        drop(self.enrollment_server.take());
        if let Some(handle) = self.accept_thread.take()
            && wake_accept(self.addr)
        {
            let _ = handle.join();
        }
        if let Some(handle) = self.internal_accept_thread.take()
            && wake_accept(self.internal_addr)
        {
            let _ = handle.join();
        }
        let (lock, cv) = &*self.active_clients;
        let deadline = Instant::now() + SHUTDOWN_JOIN_TIMEOUT;
        let mut count = lock.lock().unwrap_or_else(|p| p.into_inner());
        while *count > 0 {
            let now = Instant::now();
            if now >= deadline {
                break;
            }
            let (next_count, wait_res) = cv
                .wait_timeout(count, deadline.saturating_duration_since(now))
                .unwrap_or_else(|p| p.into_inner());
            count = next_count;
            if wait_res.timed_out() {
                break;
            }
        }
        self.state.functions.shutdown();
        self.state.backend.shutdown();
    }

    #[cfg(test)]
    pub(crate) fn test_state(&self) -> &Arc<ApiState> {
        &self.state
    }
}

/// Starts [`rvisor_infra_svid::EnrollmentHttpServer`] from [`ApiEnrollmentConfig`], propagating
/// the API server's admin key into `EnrollmentHttpConfig` when no explicit bearer token was set.
fn start_enrollment_server(
    cfg: ApiEnrollmentConfig,
    api_key: Option<&str>,
) -> io::Result<rvisor_infra_svid::EnrollmentHttpServer> {
    let mut http_config = cfg.http_config;
    if http_config.admin_bearer_token.is_none()
        && let Some(key) = api_key
    {
        http_config = http_config.with_admin_bearer_token(key.to_owned());
    }

    let mtls_listener = match cfg.mtls_listen_addr {
        Some(mtls_addr) => {
            let server_cfg = match cfg.mtls_server_config {
                Some(custom) => custom,
                None => {
                    let now = i64::try_from(http_config.clock.now_unix_secs()).unwrap_or(0);
                    let (trust_domain, trust_bundle, leaf) = {
                        let auth = cfg
                            .service
                            .authority()
                            .read()
                            .expect("TwoLoopAuthority lock poisoned");
                        let td = auth.trust_domain().to_owned();
                        let api_id = rvisor_infra_svid::SvidId::from_role(
                            td.clone(),
                            &rvisor_infra_svid::SvidRole::api("control-plane", "enrollment-api"),
                        )
                        .map_err(|e| {
                            io::Error::other(format!("invalid enrollment API SVID identity: {e}"))
                        })?;
                        let leaf = auth
                            .issue_leaf(&api_id, now, rvisor_infra_svid::DEFAULT_LEAF_TTL_SECS)
                            .map_err(|e| {
                                io::Error::other(format!(
                                    "failed to issue enrollment API leaf SVID: {e}"
                                ))
                            })?;
                        (td, auth.trust_bundle_store(), leaf)
                    };
                    let resolver = Arc::new(
                        rvisor_infra_svid::RotatingSvidStore::new(&leaf).map_err(|e| {
                            io::Error::other(format!(
                                "failed to initialize enrollment SVID resolver: {e}"
                            ))
                        })?,
                    );
                    rvisor_infra_svid::ServiceMtlsServerConfig::new(
                        trust_domain,
                        "",
                        vec![
                            rvisor_infra_svid::SvidRoleKind::Worker,
                            rvisor_infra_svid::SvidRoleKind::Api,
                            rvisor_infra_svid::SvidRoleKind::Scheduler,
                            rvisor_infra_svid::SvidRoleKind::Autoscaler,
                            rvisor_infra_svid::SvidRoleKind::Membership,
                        ],
                        resolver,
                        trust_bundle,
                    )
                }
            };
            let listener = rvisor_infra_svid::ServiceMtlsListener::bind(mtls_addr, server_cfg)
                .map_err(|e| {
                    io::Error::other(format!(
                        "failed to bind enrollment mTLS listener on {mtls_addr}: {e}"
                    ))
                })?;
            Some(listener)
        }
        None => None,
    };

    rvisor_infra_svid::EnrollmentHttpServer::bind(
        cfg.plain_listen_addr,
        mtls_listener,
        cfg.service,
        http_config,
    )
}

/// Unblock the accept loop by connecting to it once; false if the connect failed.
fn wake_accept(addr: SocketAddr) -> bool {
    let port = addr.port();
    let targets: Vec<SocketAddr> = match addr {
        SocketAddr::V4(a) if a.ip().is_unspecified() => vec![(Ipv4Addr::LOCALHOST, port).into()],
        SocketAddr::V6(a) if a.ip().is_unspecified() => vec![
            (Ipv6Addr::LOCALHOST, port).into(),
            (Ipv4Addr::LOCALHOST, port).into(),
        ],
        _ => vec![addr],
    };
    targets
        .iter()
        .any(|t| TcpStream::connect_timeout(t, ACCEPT_WAKE_TIMEOUT).is_ok())
}

impl Drop for ApiServer {
    fn drop(&mut self) {
        self.shutdown();
    }
}

#[cfg(test)]
#[path = "lib_test.rs"]
mod tests;
