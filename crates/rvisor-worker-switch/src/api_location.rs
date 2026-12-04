//! HTTP/1.1 [`LocationFetch`] client for `GET /internal/v1/locations/<job_id>`.
//!
//! Pure-std, `#![forbid(unsafe_code)]`, zero external crate dependencies.
//!
//! [`ApiLocationFetch`] implements [`LocationFetch`] against `rvisor-infra-api`'s internal
//! locations endpoint, enforcing strict response size bounds, a total per-request I/O deadline
//! across read/write loops, prompt cancellation of in-flight sockets, and strict HTTP/1.1 +
//! RFC 8259 JSON validation.

use std::fmt;
use std::net::SocketAddr;
use std::time::Duration;

use rvisor_protocol::{JobId, PlacementEpoch};

use crate::api_http::{
    ActiveStreams, json, validate_concrete_socket_addr, validate_http_client_config,
};
use crate::location::{LocationEntry, MESH_ID_BIT, MeshSet};
use crate::location_resolver::{LocationFetch, LocationFetchError};

/// Default TCP connect timeout for [`ApiLocationFetch`].
pub const DEFAULT_API_LOCATION_CONNECT_TIMEOUT: Duration = Duration::from_secs(2);

/// Default total I/O timeout for one HTTP request/response exchange in [`ApiLocationFetch`].
pub const DEFAULT_API_LOCATION_IO_TIMEOUT: Duration = Duration::from_secs(5);

/// Default maximum HTTP response size (headers + body, 64 KiB) accepted by [`ApiLocationFetch`].
pub const DEFAULT_API_LOCATION_MAX_RESPONSE_BYTES: usize = 65_536;

/// Configuration for [`ApiLocationFetch`].
///
/// `bearer_token` is redacted in [`fmt::Debug`].
#[derive(Clone, Eq, PartialEq)]
pub struct ApiLocationClientConfig {
    /// Socket address of the `rvisor-infra-api` server (e.g. `127.0.0.1:8080`).
    pub base_addr: SocketAddr,
    /// Optional bearer token sent in `Authorization: Bearer <token>`.
    pub bearer_token: Option<String>,
    /// Maximum time to establish the TCP connection.
    pub connect_timeout: Duration,
    /// Total deadline for writing the request and reading the full response.
    pub io_timeout: Duration,
    /// Maximum HTTP response size in bytes (header block and body).
    pub max_response_bytes: usize,
}

impl ApiLocationClientConfig {
    /// Construct a default configuration targeting `base_addr`.
    pub fn new(base_addr: SocketAddr) -> Self {
        Self {
            base_addr,
            bearer_token: None,
            connect_timeout: DEFAULT_API_LOCATION_CONNECT_TIMEOUT,
            io_timeout: DEFAULT_API_LOCATION_IO_TIMEOUT,
            max_response_bytes: DEFAULT_API_LOCATION_MAX_RESPONSE_BYTES,
        }
    }

    /// Set the `Authorization: Bearer <token>` credential.
    pub fn with_bearer_token(mut self, token: impl Into<String>) -> Self {
        self.bearer_token = Some(token.into());
        self
    }

    /// Override `connect_timeout` and `io_timeout`.
    pub fn with_timeouts(mut self, connect_timeout: Duration, io_timeout: Duration) -> Self {
        self.connect_timeout = connect_timeout;
        self.io_timeout = io_timeout;
        self
    }

    /// Override `max_response_bytes`.
    pub fn with_max_response_bytes(mut self, max_response_bytes: usize) -> Self {
        self.max_response_bytes = max_response_bytes;
        self
    }

    /// Validate all configuration fields before constructing [`ApiLocationFetch`].
    pub fn validate(&self) -> Result<(), LocationFetchError> {
        validate_http_client_config(
            self.base_addr,
            self.bearer_token.as_deref(),
            self.connect_timeout,
            self.io_timeout,
            self.max_response_bytes,
        )
        .map_err(LocationFetchError::new)
    }
}

impl fmt::Debug for ApiLocationClientConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ApiLocationClientConfig")
            .field("base_addr", &self.base_addr)
            .field(
                "bearer_token",
                &self.bearer_token.as_ref().map(|_| "<redacted>"),
            )
            .field("connect_timeout", &self.connect_timeout)
            .field("io_timeout", &self.io_timeout)
            .field("max_response_bytes", &self.max_response_bytes)
            .finish()
    }
}

/// Blocking HTTP/1.1 [`LocationFetch`] client for `GET /internal/v1/locations/<job_id>`.
pub struct ApiLocationFetch {
    config: ApiLocationClientConfig,
    streams: ActiveStreams,
}

impl fmt::Debug for ApiLocationFetch {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ApiLocationFetch")
            .field("config", &self.config)
            .field("cancelled", &self.is_cancelled())
            .finish()
    }
}

impl ApiLocationFetch {
    /// Validate `config` and construct a new [`ApiLocationFetch`] client.
    pub fn new(config: ApiLocationClientConfig) -> Result<Self, LocationFetchError> {
        config.validate()?;
        Ok(Self {
            config,
            streams: ActiveStreams::new("location"),
        })
    }

    /// Return a reference to the client's validated configuration.
    pub fn config(&self) -> &ApiLocationClientConfig {
        &self.config
    }

    /// Returns `true` if [`Self::cancel`] has been called.
    pub fn is_cancelled(&self) -> bool {
        self.streams.is_cancelled()
    }

    /// Mark the client cancelled and shut down every in-flight TCP stream so blocked
    /// [`LocationFetch::fetch`] calls unblock promptly.
    ///
    /// Subsequent [`LocationFetch::fetch`] calls fail immediately without opening a socket.
    pub fn cancel(&self) {
        self.streams.cancel();
    }
}

impl Drop for ApiLocationFetch {
    fn drop(&mut self) {
        self.cancel();
    }
}

impl LocationFetch for ApiLocationFetch {
    fn fetch(&self, job_id: JobId) -> Result<Option<LocationEntry>, LocationFetchError> {
        let target = format!("/internal/v1/locations/{job_id}");
        let resp = self
            .streams
            .get(
                self.config.base_addr,
                self.config.bearer_token.as_deref(),
                self.config.connect_timeout,
                self.config.io_timeout,
                self.config.max_response_bytes,
                &target,
            )
            .map_err(LocationFetchError::new)?;

        match resp.status {
            200 => parse_location_entry(job_id, &resp.body).map(Some),
            404 => Ok(None),
            status => Err(LocationFetchError::new(format!(
                "location API returned HTTP {status}"
            ))),
        }
    }
}

// ===========================================================================
// Location JSON Decoding & Validation
// ===========================================================================

fn validate_tunnel_addr(raw: &str) -> Result<SocketAddr, LocationFetchError> {
    let addr = raw
        .parse::<SocketAddr>()
        .map_err(|_| LocationFetchError::new("invalid tunnel_addr socket address"))?;
    validate_concrete_socket_addr(addr, "tunnel_addr").map_err(LocationFetchError::new)?;
    Ok(addr)
}

fn parse_location_entry(job_id: JobId, body: &[u8]) -> Result<LocationEntry, LocationFetchError> {
    let value = json::parse_bytes(body).map_err(LocationFetchError::new)?;
    let obj = value
        .as_object()
        .ok_or_else(|| LocationFetchError::new("location response must be a JSON object"))?;

    let worker_id = json::required_u64(obj, "worker_id").map_err(LocationFetchError::new)?;
    let tunnel_addr_str =
        json::required_str(obj, "tunnel_addr").map_err(LocationFetchError::new)?;
    let worker_addr = validate_tunnel_addr(tunnel_addr_str)?;

    let region_id_u64 = json::required_u64(obj, "region_id").map_err(LocationFetchError::new)?;
    let region_id = u16::try_from(region_id_u64)
        .map_err(|_| LocationFetchError::new("region_id exceeds u16"))?;

    let epoch = PlacementEpoch(json::required_u64(obj, "epoch").map_err(LocationFetchError::new)?);
    let tenant_id = json::required_u64(obj, "tenant_id").map_err(LocationFetchError::new)?;

    let env_id_u64 = json::required_u64(obj, "environment_id").map_err(LocationFetchError::new)?;
    let environment_id = u32::try_from(env_id_u64)
        .map_err(|_| LocationFetchError::new("environment_id exceeds u32"))?;

    let network_id = json::required_u64(obj, "network_id").map_err(LocationFetchError::new)?;
    if (network_id & MESH_ID_BIT) != 0 {
        return Err(LocationFetchError::new(
            "network_id must not have MESH_ID_BIT set",
        ));
    }

    let raw_mesh_ids = obj
        .get("mesh_ids")
        .and_then(json::JsonValue::as_array)
        .ok_or_else(|| LocationFetchError::new("missing array field `mesh_ids`"))?;
    let mut mesh_vec = Vec::with_capacity(raw_mesh_ids.len());
    for item in raw_mesh_ids {
        let id = item.as_u64().ok_or_else(|| {
            LocationFetchError::new("mesh_ids elements must be unsigned integers")
        })?;
        mesh_vec.push(id);
    }
    let mesh_ids = MeshSet::new(&mesh_vec)
        .map_err(|e| LocationFetchError::new(format!("invalid mesh_ids: {e}")))?;

    Ok(LocationEntry {
        job_id,
        worker_id,
        worker_addr,
        region_id,
        epoch,
        tenant_id,
        environment_id,
        network_id,
        mesh_ids,
    })
}

#[cfg(test)]
#[path = "api_location_test.rs"]
mod tests;
