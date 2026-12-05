//! HTTP/1.1 client for `rvisor-infra-edge` <-> `rvisor-infra-api` ingress integration (Issue #105).
//!
//! Pure-Rust, `#![forbid(unsafe_code)]`, zero external workspace dependencies.
//!
//! Provides:
//! 1. [`ApiIngressDirectory`]: TTL-cached [`IngressDirectory`] + [`AcmeChallengeLookup`] client
//!    for `GET /v1/ingress/lookup?host=<sni>`, `GET /v1/ingress/acme/{host}/{token}`, and
//!    `GET /v1/internal/aliases?network_id=<u64>&alias=<name>`, with monotonic `directory_version`
//!    tracking, negative fail-closed caching, and in-place live [`ServicePool`] reconciliation
//!    that preserves active [`crate::proxy_tier::InFlightLease`] counters.
//! 2. [`DirectoryVersionWatcher`] & [`ApiReplicaWakeup`]: non-blocking [`ReplicaWakeup`] client
//!    posting `POST /v1/internal/ingress/wakeup` (`"wait": false`) and a single per-process
//!    long-poller on `GET /v1/internal/ingress/version` that invalidates and refreshes the paired
//!    [`ApiIngressDirectory`] when the directory version rises.
//! 3. [`AsyncRemoteSignerPool`] & [`HttpRemoteSignBackend`]: dedicated bounded worker-thread
//!    remote signing pool enforcing RFC 8446 §4.4.3 98-byte server `CertificateVerify` prefix
//!    validation before queueing, per-tenant token-bucket rate limiting (Hazard B:F4.3),
//!    non-blocking reactor submission (`SignTicket::try_recv` / `recv_timeout`), and clean RAII
//!    shutdown — fixing the `-35%` single-thread sync-sign reactor stall measured in Issue #101.
//! 4. [`HttpCertFetchClient`]: internal certificate fetch client for
//!    `POST /v1/internal/ingress/certs/fetch` with private key material redacted in [`fmt::Debug`].

mod auto_resume;
mod cert_fetch;
mod codec;
mod config;
mod directory;
mod http;
mod parsers;
mod push_activate;
mod remote_signer;
mod service_auth;
mod types;
mod variants;
mod watcher;

#[cfg(test)]
mod auto_resume_test;
#[cfg(test)]
mod push_activate_test;
#[cfg(test)]
mod tests;

pub use auto_resume::{ReadyMemberActivation, ReadyMemberEndpoint, sandbox_resume_path};
pub use push_activate::{
    INGRESS_ACTIVATE_PATH, INGRESS_ROLLBACK_PATH, MemberPushReceiver, MemberPushReceiverConfig,
};

pub use cert_fetch::{FetchedCertMaterial, HttpCertFetchClient};
pub(crate) use codec::json;
pub use codec::{base64_decode, base64_encode};
pub use config::{ApiClientConfig, ApiIngressDirectoryConfig};
pub use directory::{ApiIngressDirectory, MAX_CACHED_HOSTS};
pub(crate) use http::HttpApiClient;
pub use parsers::parse_job_id;
pub use remote_signer::{
    AsyncRemoteSignerConfig, AsyncRemoteSignerPool, HttpRemoteSignBackend, RemoteSignBackend,
    RemoteSignScheme, SignPoolError, SignPoolStats, SignRequest, SignTicket,
    TLS13_CERT_VERIFY_SPACES, TLS13_SERVER_CERT_VERIFY_CONTEXT,
    TLS13_SERVER_CERT_VERIFY_PREFIX_LEN, TLS13_SERVER_CERT_VERIFY_SHA256_LEN,
    TLS13_SERVER_CERT_VERIFY_SHA384_LEN, build_tls13_server_cert_verify_payload,
    validate_tls13_server_cert_verify_payload,
};
pub(crate) use service_auth::decode_hex_array;
pub use service_auth::{
    MIN_SERVICE_AUTH_MAX_AGE, MIN_SERVICE_AUTH_POLL, SERVICE_AUTH_SNAPSHOT_PATH,
    SERVICE_TOKEN_HASH_SCHEME, ServiceAuthFeed, ServiceAuthFeedConfig, fetch_service_auth_snapshot,
};
pub use types::{
    ApiClientError, ApiDomainKind, ApiIngressLookup, ApiIngressTarget, ApiOwnershipState,
    ApiReplicaEntry, ApiReplicaPoolTarget, ApiReplicaState, ApiSingleJobTarget, ApiTlsMode,
    AutoResumeTarget,
};
pub use variants::{
    ApiVariantPoolEntry, ApiVariantRouting, ApiVariantRule, to_service_router_rule,
};
pub use watcher::{
    ApiReplicaWakeup, DirectoryRefreshCallback, DirectoryVersionWatcher, INGRESS_VERSION_PATH,
    MAX_VERSION_POLL_TIMEOUT, MAX_WAKE_DEMAND_TTL,
};
pub(crate) use watcher::{
    INGRESS_WAKEUP_PATH, build_wakeup_body, duration_to_ms_ceil, parse_wakeup_response,
};
