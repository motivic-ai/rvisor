//! Per-worker zero-trust MITM egress secret-injection proxy.
//!
//! Sandboxes receive opaque placeholder strings (`rvsec_ph_...`) in place of
//! real upstream credentials, along with a per-sandbox ephemeral ECDSA P-256
//! root CA and a per-sandbox `Proxy-Authorization` token.
//!
//! For HTTPS `CONNECT` tunnels:
//! - Non-allowlisted destinations are relayed verbatim at TCP level with zero
//!   TLS termination and zero certificate minting.
//! - Allowlisted destinations are selectively MITM'd using a leaf certificate
//!   minted on demand by that sandbox's ephemeral CA, substituting placeholders
//!   only for rules whose `allow_hosts` match the destination host.

pub mod admin;
pub mod cert;
pub mod server;
pub mod substitute;
pub mod types;
pub mod upstream;

pub use admin::{
    AdminHealth, AdminRegisteredSandbox, AdminRuleSpec, DEFAULT_CA_BUNDLE_PATH,
    DEFAULT_EGRESS_PROXY_GATEWAY_IP, EgressProxyAdminClient, EgressProxyAdminError,
    EgressProxyAdminServer, egress_proxy_uplink_redirect, sandbox_proxy_gateway_addr,
};
pub use cert::{EphemeralCa, MintedLeafCert};
pub use server::EgressProxyServer;
pub use substitute::{SubstitutionError, substitute_body, substitute_headers};
pub use types::{
    AllowHostPattern, DEFAULT_CONNECT_TIMEOUT, DEFAULT_HANDSHAKE_TIMEOUT, DEFAULT_MAX_BODY_BYTES,
    DEFAULT_MAX_CONNECTIONS, DEFAULT_WORKER_THREADS, EgressProxyConfig, EgressProxyError,
    EgressProxyStats, EgressSecretRule, MIN_PLACEHOLDER_SUFFIX_LEN, PLACEHOLDER_PREFIX,
    PROXY_AUTH_USERNAME, SandboxProxyHandle, SecretInjectionScope, generate_placeholder,
};
