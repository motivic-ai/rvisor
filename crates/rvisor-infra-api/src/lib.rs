#![forbid(unsafe_code)]

//! Public HTTP/1.1 API front (`rvisor-infra-api` — Packages N2, C2 & C8):
//! - Multi-shard deterministic routing (`HomeShard` / `SplitAcrossShards`, resume pinned
//!   to `job_id.shard`) and batched pipelined leader submission with automatic failover
//!   on `NotLeader` / `StaleLeaderTerm` ([`router`]).
//! - Multi-tenancy with salted SHA-256 API keys, per-tenant/per-tier token-bucket rate
//!   limiting (`429` + `Retry-After`), and per-shard/per-tier (`on-demand` vs `spot`)
//!   concurrent-job & memory quotas ([`tenancy`]).
//! - Tenant-isolated sandbox alias directory, Issue #105 shared-address ingress name &
//!   custom-domain ownership directory (fail-closed), and redacted certificate key source
//!   ([`directory`]).
//! - Issue #210 service bearer tokens, authenticated by default ([`service_auth`]).
//! - Issue #98 read-only `/v1/frontend/*` JSON display surface cleanly separated from
//!   `/v1/sandboxes`.
//! - Direct `WorkerMessage::TerminateRequest` (`RVSP` frame) routing to hosting workers.

mod backend;
mod console;
pub mod constraints;
pub mod cron;
mod cursor;
pub mod directory;
pub mod functions;
mod http;
pub mod internal_ingress;
mod json;
pub mod membership_bridge;
pub mod mtls;
pub mod router;
pub mod router_tokens;
mod routes;
mod routes_m5;
mod rpc_edge;
pub mod service_auth;
pub mod spec;
pub mod tenancy;
mod tunnels;
mod worker_rpc;
pub mod workflows;

use std::fmt;
use std::io::{self, ErrorKind};
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

pub use backend::{ApiBackend, BackendError, probe_remote_log};
pub use cron::{
    CronError, CronExpr, CronTriggerPatch, CronTriggerRecord, CronTriggerSpec, CronTriggerStore,
    MAX_CATCHUP_FIRINGS, MAX_CRON_EXPR_LEN, MAX_CRON_TARGET_LEN, MAX_CRON_TRIGGERS_PER_TENANT,
    MAX_TRIGGER_NAME_LEN, PlannedCronFiring,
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
pub use functions::{
    FunctionPoolError, FunctionPoolRecord, FunctionPoolStore, FunctionPoolUpdate, FunctionRevision,
    MAX_FUNCTION_NAME_LEN, MAX_FUNCTION_REVISIONS, MAX_SCALE_WINDOW_MS, QueueSample,
    validate_function_name,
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
pub use service_auth::{
    DEFAULT_SERVICE_AUTH_REQUIRED, IssuedServiceToken, MAX_SERVICE_TOKENS_PER_TENANT,
    SERVICE_AUTH_SNAPSHOT_MAX_AGE_MS, SERVICE_TOKEN_HASH_DOMAIN, ServiceAuthDecision,
    ServiceAuthError, ServiceAuthMode, ServiceAuthSnapshot, ServiceTokenHash, ServiceTokenMetadata,
    ServiceTokenScope, ServiceTokenStore, authorize_service_request, service_auth_snapshot,
    service_token_hash,
};
pub use spec::{
    MAX_IMAGE_ALIAS_LEN, MAX_INLINE_SPEC_BYTES, MAX_INLINE_SPEC_STRINGS, SpecStore,
    parse_blob_id_hex, parse_image_alias,
};
pub use tenancy::{
    ApiKeyMetadata, AuthIdentity, IssuedApiKey, QuotaDenial, QuotaReservation, ShardUsage,
    TenancyError, TenantQuotaSnapshot, TenantRecord, TenantRegistry, TierQuota, TierQuotaUsage,
};
pub use tunnels::{
    DEFAULT_TUNNEL_WATCH_BUDGET, MIN_TUNNEL_TOKEN_KEY_LEN, TUNNEL_TOKEN_DOMAIN,
    TUNNEL_WATCH_INTERVAL,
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
use routes::{AdminKeyHash, ApiState, DEFAULT_WAIT_TIMEOUT_MS, dispatch_request};

/// Default maximum number of concurrently handled HTTP/1.1 client connections.
pub const DEFAULT_MAX_CONNECTIONS: usize = 256;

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
}

impl fmt::Debug for ApiConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ApiConfig")
            .field("listen_addr", &self.listen_addr)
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
            .field(
                "spec_store",
                &self.spec_store.as_ref().map(SpecStore::image_alias_count),
            )
            .field("max_connections", &self.max_connections)
            .field("request_read_timeout", &self.request_read_timeout)
            .field("log_rpc_timeout", &self.log_rpc_timeout)
            .field("worker_rpc_timeout", &self.worker_rpc_timeout)
            .field("terminate_wait_timeout", &self.terminate_wait_timeout)
            .field("default_wait_timeout_ms", &self.default_wait_timeout_ms)
            .field("peer_key", &self.peer_key.as_ref().map(|_| "<redacted>"))
            .field("enable_batch_tier", &self.enable_batch_tier)
            .field(
                "attach_ticket_issuer",
                &self.attach_ticket_issuer.as_ref().map(|_| "<configured>"),
            )
            .field("attach_ticket_ttl_ms", &self.attach_ticket_ttl_ms)
            .field("max_version_waiters", &self.max_version_waiters)
            .field("attach_ticket_edge_addr", &self.attach_ticket_edge_addr)
            .field("tunnel_watch_interval", &self.tunnel_watch_interval)
            .field("tunnel_watch_budget", &self.tunnel_watch_budget)
            .field(
                "tunnel_token_key",
                &self.tunnel_token_key.as_ref().map(|_| "<redacted>"),
            )
            .finish()
    }
}

impl ApiConfig {
    /// Construct a configuration with sensible production and test defaults.
    pub fn new(listen_addr: SocketAddr, backend: ApiBackend) -> Self {
        Self {
            listen_addr,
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
            terminate_wait_timeout: DEFAULT_TERMINATE_WAIT_TIMEOUT,
            default_wait_timeout_ms: DEFAULT_WAIT_TIMEOUT_MS,
            peer_key: None,
            enable_batch_tier: false,
            attach_ticket_issuer: None,
            attach_ticket_ttl_ms: rvisor_protocol::DEFAULT_ATTACH_TICKET_TTL_MS,
            attach_ticket_edge_addr: None,
            tunnel_watch_interval: TUNNEL_WATCH_INTERVAL,
            tunnel_watch_budget: DEFAULT_TUNNEL_WATCH_BUDGET,
            tunnel_token_key: None,
        }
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
    stop: Arc<AtomicBool>,
    state: Arc<ApiState>,
    accept_thread: Option<JoinHandle<()>>,
    tunnel_watch_wake: Arc<(Mutex<bool>, Condvar)>,
    tunnel_watch_thread: Option<JoinHandle<()>>,
    active_clients: Arc<(Mutex<usize>, Condvar)>,
    rpc_server: Option<rvisor_rpc::RvrpServer>,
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
        let admin_key = match normalize_api_key(config.api_key)
            .map(|k| AdminKeyHash::from_plaintext(&k))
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
            functions: Arc::new(FunctionPoolStore::default()),
            workflows: config.workflows,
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
            terminate_wait_timeout: config.terminate_wait_timeout,
            default_wait_timeout_ms: config.default_wait_timeout_ms,
            enable_batch_tier: config.enable_batch_tier,
            stop: Arc::clone(&stop),
            attaches: console::AttachSlots::new((max_connections / 2).max(1)),
            peer_key: config
                .peer_key
                .as_deref()
                .map(|k| ring::hmac::Key::new(ring::hmac::HMAC_SHA256, k)),
            tunnel_token_key,
            tunnel_watch_rounds: AtomicU64::new(0),
            attach_ticket_issuer: config.attach_ticket_issuer,
            attach_ticket_ttl_ms: config.attach_ticket_ttl_ms,
            attach_ticket_edge_addr: config.attach_ticket_edge_addr,
        });

        let rpc_server = if let Some(rpc_addr) = config.rpc_listen_addr {
            let tls = match config.rpc_tls_pem {
                Some((cert_pem, key_pem)) => {
                    match rvisor_rpc::build_server_tls_config(&cert_pem, &key_pem) {
                        Ok(cfg) => Some(cfg),
                        Err(err) => {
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
                    state.backend.shutdown();
                    return Err(io::Error::other(msg));
                }
            }
        } else {
            None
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
                drop(rpc_server);
                state.backend.shutdown();
                return Err(err);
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
                                    if let Some((upgrade, stream, buffered)) =
                                        http::serve_connection(
                                            stream,
                                            &client_stop,
                                            request_read_timeout,
                                            |req| dispatch_request(req, &client_state),
                                        )
                                    {
                                        console::relay(*upgrade, stream, buffered, &client_state);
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
                {
                    let (lock, cv) = &*tunnel_watch_wake;
                    let mut stopped = lock.lock().unwrap_or_else(|e| e.into_inner());
                    *stopped = true;
                    cv.notify_all();
                }
                let _ = tunnel_watch_thread.join();
                drop(rpc_server);
                state.backend.shutdown();
                return Err(err);
            }
        };

        Ok(Self {
            addr: local_addr,
            stop,
            state,
            accept_thread: Some(accept_thread),
            tunnel_watch_wake,
            tunnel_watch_thread: Some(tunnel_watch_thread),
            active_clients,
            rpc_server,
        })
    }

    /// Return the actual bound HTTP/1.1 socket address (useful when binding port `0`).
    pub fn local_addr(&self) -> SocketAddr {
        self.addr
    }

    /// Return the actual bound `RVRP` binary SDK edge socket address, if enabled.
    pub fn rpc_addr(&self) -> Option<SocketAddr> {
        self.rpc_server.as_ref().map(rvisor_rpc::RvrpServer::addr)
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
        self.state.ingress.notify_waiters();
        if let Some(handle) = self.tunnel_watch_thread.take() {
            let _ = handle.join();
        }
        if let Some(mut rpc) = self.rpc_server.take() {
            rpc.shutdown();
        }
        if let Some(handle) = self.accept_thread.take()
            && wake_accept(self.addr)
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
        self.state.backend.shutdown();
    }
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
mod tests {
    use super::*;
    use rvisor_infra_log::{ShardLog, SharedShardLog};
    use rvisor_protocol::LeaderTerm;

    #[test]
    fn shutdown_wakes_blocking_accept_on_unspecified_bind() {
        let log = SharedShardLog::new(ShardLog::in_memory(0, LeaderTerm(1)));
        let mut srv = ApiServer::start(ApiConfig::new(
            "0.0.0.0:0".parse().unwrap(),
            ApiBackend::EmbeddedLog(log),
        ))
        .expect("start api");
        let port = srv.local_addr().port();
        let started = Instant::now();
        srv.shutdown();
        assert!(started.elapsed() < Duration::from_secs(2), "shutdown hung");
        assert!(
            TcpStream::connect(("127.0.0.1", port)).is_err(),
            "listener still open"
        );
    }

    #[test]
    fn start_rejects_rpc_tls_pem_without_rpc_listen_addr() {
        let log = SharedShardLog::new(ShardLog::in_memory(0, LeaderTerm(1)));
        let cfg = ApiConfig::new("127.0.0.1:0".parse().unwrap(), ApiBackend::EmbeddedLog(log))
            .with_rpc_tls_pem(b"cert".to_vec(), b"key".to_vec());
        let err = match ApiServer::start(cfg) {
            Ok(_) => panic!("expected InvalidInput error when rpc_tls_pem set without rpc_listen"),
            Err(e) => e,
        };
        assert_eq!(err.kind(), ErrorKind::InvalidInput);
        assert!(
            err.to_string().contains("rpc_listen_addr"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn effective_max_version_waiters_clamps_to_quarter_and_leaves_room_for_requests() {
        let cases = [
            (1usize, 0usize),
            (2, 0),
            (8, 2),
            (128, 32),
            (256, 64),
            (1024, 64),
        ];
        for (max_conn, expected_waiters) in cases {
            let waiters = effective_max_version_waiters(DEFAULT_MAX_VERSION_WAITERS, max_conn);
            assert_eq!(
                waiters, expected_waiters,
                "max_connections={max_conn} default cap"
            );
            let attaches = (max_conn / 2).max(1);
            if max_conn >= 2 {
                assert!(
                    attaches + waiters < max_conn,
                    "max_connections={max_conn}: attaches={attaches} + waiters={waiters} must leave room"
                );
            }
        }
        // Explicit higher configured cap is still bounded by max_connections / 4.
        assert_eq!(effective_max_version_waiters(500, 1024), 256);
        assert_eq!(effective_max_version_waiters(500, 1), 0);
    }
}
