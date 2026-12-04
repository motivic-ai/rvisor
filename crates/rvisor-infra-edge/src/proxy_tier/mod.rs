//! Shared-Address Port-443 Proxy Tier & Replica-Pool Ingress (Issue #101).
//!
//! Pure-Rust, `#![forbid(unsafe_code)]`, zero extra workspace dependencies.
//!
//! Covers all six Issue #101 production building blocks:
//! 1. **Exposure & Domain Directory** (`ExposureMode`, `DomainConfig`, `IngressDirectory`,
//!    `InMemoryIngressDirectory`): strict API/console vs platform apps domain separation,
//!    single-label wildcard DNS/cert validation with deterministic `> 63`-byte SHA-256
//!    truncation, fail-closed custom domain TXT ownership verification, dangling-CNAME
//!    quarantine/anti-takeover, and port-80 ACME HTTP-01 challenge responder.
//! 2. **Named Balancing Policies** (`BalancingPolicy`, `ServicePool`, `InFlightLease`):
//!    `RoundRobin`, `LeastInFlight`, Mirrokni/Google `BoundedConsistentHash` over
//!    `ClientAddr | Header | Cookie`, and `LeastLoadedReported` over guest-published scores.
//!    Zero tenant code runs in the proxy.
//! 3. **Scale-From-Zero First-Bytes Hold** (`ScaleFromZeroCoordinator`, `ReplicaWakeup`):
//!    bounded connection & byte buffers, coalesced wakeup, seamless ClientHello / request
//!    replay once a replica attaches, and explicit client-visible errors on timeout.
//! 4. **Graceful Draining (Hazard B:F4.1)**: departing replica drain (existing long-lived
//!    WebSocket/SSE/gRPC streams finish cleanly while new traffic avoids the draining replica)
//!    and departing proxy node drain (`StickyFrontBalancer` + `StickyTcpFrontBalancer`).
//! 5. **Client Address Preservation on Every Path**: PROXY v2 + authority TLV on pass-through,
//!    chained PROXY v2 through `PerServiceTenantRouter`, RFC 7239 `Forwarded` + anti-spoofing
//!    `X-Forwarded-For` on L7 HTTP legs, and native L3 source IP on `PublicIpv6`.

mod acme;
mod domains;
mod front_balancer;
mod pool;
mod scale_from_zero;
mod server;
mod tenant_router;

#[cfg(test)]
mod tests;

pub use acme::{AcmeChallengeLookup, AcmeHttp01Registry, AcmeHttp01Server, is_valid_acme_token};
pub use domains::{
    CustomDomainRecord, CustomDomainState, DomainConfig, DomainError, ExposureMode,
    InMemoryIngressDirectory, IngressDirectory, IngressResolveError, MAX_DNS_HOSTNAME_LEN,
    MAX_DNS_LABEL_LEN, ResolvedService, ServiceSpec, TLS_ALERT_FATAL_INTERNAL_ERROR,
    TLS_ALERT_FATAL_UNRECOGNIZED_NAME, derive_service_label, is_valid_dns_label,
    normalize_hostname,
};
pub use front_balancer::{
    FlowTuple, ProxyNodeInfo, ProxyNodeState, StickyFrontBalancer, StickyTcpFrontBalancer,
};
pub use pool::{
    BalancingPolicy, HashKeySource, InFlightLease, ReplicaHealth, ReplicaRuntime, ReplicaState,
    RequestContext, ServicePool,
};
pub use scale_from_zero::{
    DEFAULT_MAX_COLD_START_TIMEOUT, DEFAULT_MAX_COLD_START_TIMEOUT_WITH_REPORTER, HoldStats,
    NoopReplicaWakeup, ReplicaWakeup, ScaleFromZeroConfig, ScaleFromZeroCoordinator,
    ScaleFromZeroError, WakeDemand, WakeupError, format_http_503_retry_after,
};
pub use server::{ProxyTierConfig, ProxyTierMetrics, ProxyTierServer, ReplicaDrainReport};
pub use tenant_router::{
    ClientIpForwardingConfig, PerServiceTenantRouter, TenantRouterMode, format_rfc7239_for,
    inject_client_ip_headers,
};
