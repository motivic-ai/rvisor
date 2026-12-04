//! T7b Shared-IPv4 Port-443 SNI TCP Proxy Tier.
//!
//! Responsibilities:
//! - Streaming, bounded TLS ClientHello SNI extraction handling arbitrary 1-byte TCP splits,
//!   multi-record handshakes, and > 2 KiB post-quantum hybrid key shares (e.g. X25519MLKEM768).
//! - Compliant PROXY protocol v2 binary preamble carrying the real client IPv4/IPv6 + port
//!   to the warden's internal ingress leg.
//! - Verbatim raw encrypted byte splicing (the edge NEVER terminates TLS).
//! - Bounded graceful drain (`begin_drain(timeout)`) for rolling edge upgrades.
//! - GLB-style consistent-hash ring with `(primary, secondary)` selection and peer fallback.

mod client_hello;
mod hash_ring;
mod proxy_v2;
mod server;

#[cfg(test)]
mod tests;

pub use client_hello::{
    DEFAULT_HELLO_READ_TIMEOUT, DEFAULT_MAX_CLIENT_HELLO_BYTES, SniParseError, SniParseStatus,
    build_tls_client_hello, parse_client_hello_sni, read_client_hello_sni,
};
pub use hash_ring::{ConsistentHashRing, GlbDecision, ProxyNode};
pub use proxy_v2::{
    PP2_TYPE_AUTHORITY, PROXY_V2_SIGNATURE, ProxyV2Command, ProxyV2Error, ProxyV2Header,
};
pub use server::{
    DrainReport, InMemorySniDirectory, SniDirectory, SniProxyConfig, SniProxyMetrics,
    SniProxyServer, SniTarget, forward_raw_tcp_to_peer,
};
