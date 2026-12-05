use std::borrow::Cow;
use std::fmt;
use std::net::SocketAddr;

use rvisor_protocol::{JobId, ProjectId};

use crate::proxy_tier::{BalancingPolicy, ExposureMode};

use super::variants::ApiVariantRouting;

/// Errors returned by HTTP API client operations.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ApiClientError {
    /// Local input failed validation (e.g., invalid hostname, token, or header injection).
    InvalidInput(String),
    /// TCP connection, timeout, or socket I/O error.
    Io(String),
    /// Server returned a malformed HTTP, JSON, or base64 payload.
    InvalidResponse(String),
    /// Server returned a non-success HTTP status code (carrying parsed `error`,
    /// `directory_epoch`, and `directory_version` when present in the JSON body).
    ApiError {
        status: u16,
        code: String,
        directory_epoch: Option<u64>,
        directory_version: Option<u64>,
    },
}

impl fmt::Display for ApiClientError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidInput(msg) => write!(f, "invalid api client input: {msg}"),
            Self::Io(msg) => write!(f, "api client io error: {msg}"),
            Self::InvalidResponse(msg) => write!(f, "invalid api response: {msg}"),
            Self::ApiError {
                status,
                code,
                directory_epoch,
                directory_version,
            } => {
                write!(f, "api error status={status} code={code}")?;
                if let Some(epoch) = directory_epoch {
                    write!(f, " directory_epoch={epoch:016x}")?;
                }
                if let Some(ver) = directory_version {
                    write!(f, " directory_version={ver}")?;
                }
                Ok(())
            }
        }
    }
}

impl std::error::Error for ApiClientError {}

// ===========================================================================
// 2. Wire Contract Types (`rvisor-infra-api` routes_m5.rs)
// ===========================================================================

/// Domain classification returned by `GET /v1/ingress/lookup`.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
pub enum ApiDomainKind {
    PlatformWildcard,
    Custom,
}

/// Ownership state returned by `GET /v1/ingress/lookup`.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
pub enum ApiOwnershipState {
    PlatformWildcard,
    Verified,
    PendingOwnership,
    Revoked,
}

/// TLS handling mode for a single-job ingress target.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
pub enum ApiTlsMode {
    Terminate,
    Passthrough,
}

/// Replica health/drain state returned inside a `replica_pool` lookup target.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
pub enum ApiReplicaState {
    Healthy,
    Draining,
    Unhealthy,
}

/// One replica descriptor inside [`ApiReplicaPoolTarget`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ApiReplicaEntry {
    pub job_id: JobId,
    pub endpoint: SocketAddr,
    pub state: ApiReplicaState,
    pub reported_load_score: Option<u32>,
}

/// Target payload when `"target": { "kind": "single_job", ... }`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ApiSingleJobTarget {
    pub job_id: JobId,
    pub port: u16,
    pub tls_mode: ApiTlsMode,
    /// Optional direct backend `SocketAddr` when supplied by the API or test fixture.
    pub endpoint: Option<SocketAddr>,
}

/// Target sandbox for transparent edge-side `auto_resume` wake-up on a paused job tunnel.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
pub struct AutoResumeTarget {
    pub job_id: JobId,
    pub tenant_id: ProjectId,
}

/// Target payload when `"target": { "kind": "replica_pool", ... }`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ApiReplicaPoolTarget {
    pub service_id: String,
    pub tenant_id: ProjectId,
    pub balancing_policy: BalancingPolicy,
    pub scale_from_zero: bool,
    pub drain_timeout_ms: u64,
    pub hold_timeout_ms: Option<u64>,
    pub max_held: Option<u32>,
    /// Optional owning sandbox [`JobId`] for single-sandbox job tunnels (used with `auto_resume`).
    pub owner_job_id: Option<JobId>,
    /// Whether the edge should transparently wake a paused owning sandbox via
    /// `POST /v1/sandboxes/<owner_job_id>/resume` when zero ready replicas are present.
    pub auto_resume: bool,
    pub replicas: Vec<ApiReplicaEntry>,
    /// Optional declarative multi-variant pool routing (`variants` / `variant_rules` /
    /// `default_variant` on `GET /v1/ingress/lookup`). `None` for standard single-pool services.
    pub variant_routing: Option<ApiVariantRouting>,
}

/// Target variant returned by `GET /v1/ingress/lookup`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ApiIngressTarget {
    SingleJob(ApiSingleJobTarget),
    ReplicaPool(ApiReplicaPoolTarget),
}

impl ApiIngressTarget {
    pub(super) fn service_id(&self) -> Cow<'_, str> {
        match self {
            Self::ReplicaPool(target) => Cow::Borrowed(&target.service_id),
            Self::SingleJob(target) => Cow::Owned(format!("job:{}", target.job_id)),
        }
    }
}

/// Parsed `200 OK` response from `GET /v1/ingress/lookup?host=<normalized_sni>`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ApiIngressLookup {
    pub routable: bool,
    pub hostname: String,
    pub directory_epoch: u64,
    pub directory_version: u64,
    pub tenant_id: ProjectId,
    pub domain_kind: ApiDomainKind,
    pub exposure_mode: ExposureMode,
    pub cert_id: Option<u64>,
    pub cert_tenant_id: Option<ProjectId>,
    pub ownership_state: ApiOwnershipState,
    pub target: ApiIngressTarget,
}
