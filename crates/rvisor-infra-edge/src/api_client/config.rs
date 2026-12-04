use std::fmt;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use crate::blackout::DEFAULT_DATA_PREFIX_48;
use crate::svid_mtls::{DEFAULT_INTERNAL_SNI, SvidMtlsClient};

// ===========================================================================
// 1. Client Configuration & Error Types
// ===========================================================================

/// Configuration for talking to `rvisor-infra-api` over HTTP/1.1.
///
/// Secrets (`bearer_token`, `signer_token`) are redacted in [`fmt::Debug`].
#[derive(Clone)]
pub struct ApiClientConfig {
    pub base_addr: SocketAddr,
    pub bearer_token: Option<String>,
    pub signer_token: Option<String>,
    pub connect_timeout: Duration,
    pub io_timeout: Duration,
    /// Optional per-connection mTLS 1.3 X.509-SVID client configuration (`rvisor-infra-svid`).
    ///
    /// When `None`, connects over plaintext TCP (backward-compatible default).
    pub svid_mtls: Option<SvidMtlsClient>,
}

impl ApiClientConfig {
    /// Construct a default configuration pointing at `base_addr`.
    pub fn new(base_addr: SocketAddr) -> Self {
        Self {
            base_addr,
            bearer_token: None,
            signer_token: None,
            connect_timeout: Duration::from_secs(2),
            io_timeout: Duration::from_secs(5),
            svid_mtls: None,
        }
    }

    pub fn with_bearer_token(mut self, token: impl Into<String>) -> Self {
        self.bearer_token = Some(token.into());
        self
    }

    pub fn with_signer_token(mut self, token: impl Into<String>) -> Self {
        self.signer_token = Some(token.into());
        self
    }

    /// Alias for [`Self::with_signer_token`] matching `rvisor-infra-api`'s `--ingress-signer-token`.
    pub fn with_ingress_signer_token(self, token: impl Into<String>) -> Self {
        self.with_signer_token(token)
    }

    pub fn with_timeouts(mut self, connect_timeout: Duration, io_timeout: Duration) -> Self {
        self.connect_timeout = connect_timeout;
        self.io_timeout = io_timeout;
        self
    }

    /// Enable per-connection mTLS 1.3 X.509-SVID authentication for requests to `rvisor-infra-api`.
    pub fn with_svid_mtls(mut self, client: SvidMtlsClient) -> Self {
        self.svid_mtls = Some(client);
        self
    }

    /// Enable per-connection mTLS 1.3 X.509-SVID authentication using a pre-built
    /// `rustls::ClientConfig` (for example from `rvisor_infra_svid::build_mtls_client_config`).
    pub fn with_svid_client_config(mut self, client_config: Arc<rustls::ClientConfig>) -> Self {
        self.svid_mtls = Some(SvidMtlsClient::from_config(
            client_config,
            DEFAULT_INTERNAL_SNI,
        ));
        self
    }
}

impl fmt::Debug for ApiClientConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ApiClientConfig")
            .field("base_addr", &self.base_addr)
            .field(
                "bearer_token",
                &self.bearer_token.as_ref().map(|_| "[REDACTED]"),
            )
            .field(
                "signer_token",
                &self.signer_token.as_ref().map(|_| "[REDACTED]"),
            )
            .field("connect_timeout", &self.connect_timeout)
            .field("io_timeout", &self.io_timeout)
            .field("svid_mtls", &self.svid_mtls.is_some())
            .finish()
    }
}

/// Configuration for [`ApiIngressDirectory`].
#[derive(Clone, Debug)]
pub struct ApiIngressDirectoryConfig {
    pub client: ApiClientConfig,
    /// TTL for positive lookup cache entries (default: 5 seconds).
    pub positive_ttl: Duration,
    /// TTL for negative / fail-closed (`400`/`403`/`404`) cache entries (default: 2 seconds).
    pub negative_ttl: Duration,
    /// Fallback `max_staleness_ms` for `LeastLoadedReported` when omitted on the wire (default: 30s).
    pub default_reported_load_max_staleness_ms: u64,
    /// Fallback `drain_timeout_ms` when omitted on the wire (default: 30s).
    pub default_drain_timeout_ms: u64,
    /// `/48` IPv6 data-plane prefix used to derive a sandbox member's address from its `job_id`
    /// when a `replica_pool` lookup member carries `"port"` instead of `"endpoint"` (default:
    /// [`DEFAULT_DATA_PREFIX_48`], `fd00:7276:0000::/48`).
    ///
    /// The L7 proxy connects to the derived `[<sandbox address>]:<port>` with plain kernel
    /// `TcpStream::connect`. The edge host must route this prefix into the edge's TUN device
    /// with the edge-ingress address as source:
    /// `ip -6 route add fd00:7276::/48 dev <tun> src <edge-ingress-addr>`.
    pub data_prefix_48: [u8; 6],
}

impl ApiIngressDirectoryConfig {
    pub fn new(client: ApiClientConfig) -> Self {
        Self {
            client,
            positive_ttl: Duration::from_secs(5),
            negative_ttl: Duration::from_secs(2),
            default_reported_load_max_staleness_ms: 30_000,
            default_drain_timeout_ms: 30_000,
            data_prefix_48: DEFAULT_DATA_PREFIX_48,
        }
    }

    pub fn with_ttls(mut self, positive_ttl: Duration, negative_ttl: Duration) -> Self {
        self.positive_ttl = positive_ttl;
        self.negative_ttl = negative_ttl;
        self
    }

    /// Override the `/48` IPv6 prefix used to derive addresses for `{"job_id", "port"}` members.
    pub fn with_data_prefix_48(mut self, data_prefix_48: [u8; 6]) -> Self {
        self.data_prefix_48 = data_prefix_48;
        self
    }

    /// Enable per-connection mTLS 1.3 X.509-SVID authentication for API directory queries.
    pub fn with_svid_mtls(mut self, client: SvidMtlsClient) -> Self {
        self.client = self.client.with_svid_mtls(client);
        self
    }
}
