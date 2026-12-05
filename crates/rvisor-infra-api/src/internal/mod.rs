//! Internal control-plane endpoints for edge routers, schedulers, and autoscalers:
//! alias lookup, scale-from-zero wakeup, directory version long-poll, certificate fetch,
//! and remote TLS 1.3 signing.

pub(crate) mod codec;
mod dispatch;
mod handlers;
mod rate_limit;
mod signer;
mod wake_demand;

#[cfg(test)]
mod tests;

/// Default wakeup wait timeout in milliseconds when the caller omits `timeout_ms`.
pub const DEFAULT_WAKEUP_TIMEOUT_MS: u64 = 5_000;
/// Maximum allowed wakeup wait timeout in milliseconds.
pub const MAX_WAKEUP_TIMEOUT_MS: u64 = 60_000;
/// HTTP path for directory version reads and long-poll waits.
pub const INGRESS_VERSION_PATH: &str = "/v1/internal/ingress/version";
/// Maximum long-poll wait timeout for `GET /v1/internal/ingress/version`.
pub const MAX_VERSION_WAIT_TIMEOUT_MS: u64 = 30_000;
/// Default cap on concurrently parked `GET /v1/internal/ingress/version` waiters.
pub const DEFAULT_MAX_VERSION_WAITERS: usize = 64;
/// Default per-tenant sustained signing rate limit (requests/sec).
pub const DEFAULT_INGRESS_SIGN_RATE_PER_SEC: u32 = 100;
/// Default per-tenant signing burst capacity.
pub const DEFAULT_INGRESS_SIGN_BURST: u32 = 20;
/// Hard cap on tracked per-tenant signing rate-limiter buckets.
pub const MAX_SIGN_RATE_LIMITER_BUCKETS: usize = 16_384;
/// RFC 8446 section 4.4.3 leading 64 space bytes (`0x20`).
pub const TLS13_CERT_VERIFY_SPACES: [u8; 64] = [0x20; 64];
/// RFC 8446 section 4.4.3 server CertificateVerify context string (including NUL).
pub const TLS13_SERVER_CERT_VERIFY_CONTEXT: &[u8; 34] = b"TLS 1.3, server CertificateVerify\0";
/// Length of the fixed RFC 8446 server CertificateVerify prefix (`64 + 34 = 98`).
pub const TLS13_SERVER_CERT_VERIFY_PREFIX_LEN: usize = 98;
/// Total length of a SHA-256 server CertificateVerify payload (`98 + 32 = 130`).
pub const TLS13_SERVER_CERT_VERIFY_SHA256_LEN: usize = 130;
/// Total length of a SHA-384 server CertificateVerify payload (`98 + 48 = 146`).
pub const TLS13_SERVER_CERT_VERIFY_SHA384_LEN: usize = 146;

pub(crate) use dispatch::{
    dispatch_internal_admin, dispatch_internal_signer, dispatch_scoped_ingress_wakeup,
    dispatch_scoped_sandbox_resume, is_internal_signer_path,
};
pub use rate_limit::IngressSignRateLimit;
pub(crate) use rate_limit::SignRateLimiter;
pub use signer::{
    IngressRemoteSigner, IngressSignError, IngressSignRequest, IngressSignScheme,
    RingIngressRemoteSigner, build_tls13_server_cert_verify_payload,
    validate_tls13_server_cert_verify_payload,
};
pub use wake_demand::{
    DefaultIngressWakeupHandler, IngressWakeupError, IngressWakeupHandler, IngressWakeupRequest,
    IngressWakeupResult, ServiceWakeDemand,
};
pub(crate) use wake_demand::{VersionWaiterSlots, WakeDemandTracker};
