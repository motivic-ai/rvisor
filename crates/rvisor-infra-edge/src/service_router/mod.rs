//! Production Per-Service Tenant-Boundary L7 Router (`ServiceRouter`).
//!
//! Promotes the Issue #101 Candidate (c) tenant-boundary L7 router from evaluation into
//! first-party production code:
//! - Strictly declarative configuration (`ServiceRouterConfig`) — ZERO tenant code executes inside
//!   the router process.
//! - TLS 1.3 (+ TLS 1.2 for local keys) termination via `rustls` (`ring` crypto provider),
//!   supporting both local DER private keys and out-of-process remote signing via
//!   [`crate::api_client::AsyncRemoteSignerPool`] (so tenant private keys never reside inside the
//!   router process).
//! - Optional inbound HAProxy PROXY protocol v2 decoding (`expect_proxy_v2`) to recover the real
//!   external client IP:port and authority from [`crate::proxy_tier::ProxyTierServer`], paired
//!   with anti-spoofing `X-Forwarded-For` + RFC 7239 `Forwarded` injection and optional upstream
//!   PROXY v2.
//! - Constant-time bearer-token authentication (`crate::crypto::ct_eq`)
//!   evaluated BEFORE touching [`crate::proxy_tier::ServicePool`] or triggering scale-from-zero so
//!   unauthenticated probes can never wake replicas from zero.
//! - Full protocol support: multiplexed HTTP/2 (including gRPC headers, trailers, and streaming
//!   bodies), HTTP/1.1 keep-alive, chunked SSE (`text/event-stream`), and bidirectional WebSocket
//!   (`101 Switching Protocols`) upgrades.
//! - All four named [`crate::proxy_tier::BalancingPolicy`] strategies via
//!   [`crate::proxy_tier::ServicePool`], with RAII [`crate::proxy_tier::InFlightLease`] held
//!   across the full lifetime of streaming responses and WebSockets.
//! - Per-request/per-stream scale-from-zero hold via [`crate::proxy_tier::ScaleFromZeroCoordinator`]
//!   + [`crate::proxy_tier::ReplicaWakeup`], returning `503 Service Unavailable` + `Retry-After` on
//!     timeout/cap.
//! - Bounded graceful draining for both departing replicas (`begin_replica_drain`) and router
//!   self-upgrades (`drain_and_shutdown` sending HTTP/2 `GOAWAY(NO_ERROR)`).
//! - Live lock-free autoscaler metrics snapshot (`ServiceAutoscalerSignals`).

mod async_util;
mod auth;
mod config;
mod dispatch;
mod http_helpers;
mod server;
#[cfg(test)]
mod tests;
mod tls;
mod tracking;
mod upstream_pool;
pub(crate) mod variant;

pub use auth::{
    DEFAULT_SERVICE_AUTH_REQUIRED, HashedServiceAuth, HashedServiceToken,
    SERVICE_TOKEN_HASH_DOMAIN, SERVICE_TOKEN_PREFIX, ServiceAuthConfig, ServiceAuthSnapshot,
    service_token_hash,
};
pub use config::{
    RouterDrainReport, RouterError, ServiceAutoscalerSignals, ServiceRouterConfig,
    ServiceTlsConfig, TlsKeySource,
};
pub use server::{DEFAULT_MAX_CONNECTIONS, ServiceRouter};
pub use variant::{VariantRoutingConfig, VariantRoutingSource, VariantRule, VariantSignals};
