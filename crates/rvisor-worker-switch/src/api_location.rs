//! HTTP/1.1 [`LocationFetch`] client for `GET /v1/internal/locations/<job_id>`.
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

/// Blocking HTTP/1.1 [`LocationFetch`] client for `GET /v1/internal/locations/<job_id>`.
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
        let target = format!("/v1/internal/locations/{job_id}");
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
mod tests {
    use super::*;
    use crate::api_http::{MAX_JSON_DEPTH, parse_http_status_line};

    fn valid_json_body() -> String {
        let m1 = MESH_ID_BIT | 11;
        let m2 = MESH_ID_BIT | 22;
        format!(
            r#"{{"job_id":"1-5","worker_id":42,"tunnel_addr":"127.0.0.1:9001","region_id":7,"epoch":9,"tenant_id":100,"environment_id":200,"network_id":300,"mesh_ids":[{m1},{m2}]}}"#
        )
    }

    #[test]
    fn config_validation_and_debug_redaction() {
        let loopback: SocketAddr = "127.0.0.1:8080".parse().unwrap();
        let secret = "super-secret-token-xyz-987654";
        let cfg = ApiLocationClientConfig::new(loopback).with_bearer_token(secret);
        assert!(cfg.validate().is_ok());

        let dbg = format!("{cfg:?}");
        assert!(!dbg.contains(secret), "bearer token leaked in Debug: {dbg}");
        assert!(
            dbg.contains("<redacted>"),
            "expected redaction marker: {dbg}"
        );

        let client = ApiLocationFetch::new(cfg.clone()).unwrap();
        let client_dbg = format!("{client:?}");
        assert!(
            !client_dbg.contains(secret),
            "bearer token leaked in client Debug: {client_dbg}"
        );

        // IPv6 loopback is allowed.
        let v6_loopback: SocketAddr = "[::1]:8080".parse().unwrap();
        assert!(ApiLocationClientConfig::new(v6_loopback).validate().is_ok());

        // Zero timeouts and max_response_bytes rejected.
        let mut bad = ApiLocationClientConfig::new(loopback);
        bad.connect_timeout = Duration::ZERO;
        assert!(bad.validate().is_err());

        let mut bad = ApiLocationClientConfig::new(loopback);
        bad.io_timeout = Duration::ZERO;
        assert!(bad.validate().is_err());

        let mut bad = ApiLocationClientConfig::new(loopback);
        bad.max_response_bytes = 0;
        assert!(bad.validate().is_err());

        // Invalid base_addr rejected.
        for addr_str in [
            "127.0.0.1:0",
            "0.0.0.0:8080",
            "[::]:8080",
            "[::ffff:0.0.0.0]:8080",
            "224.0.0.1:8080",
            "[ff02::1]:8080",
            "[::ffff:224.0.0.1]:8080",
            "255.255.255.255:8080",
            "[::ffff:255.255.255.255]:8080",
        ] {
            let addr: SocketAddr = addr_str.parse().unwrap();
            assert!(
                ApiLocationClientConfig::new(addr).validate().is_err(),
                "expected invalid base_addr: {addr_str}"
            );
        }

        // Empty and ASCII control-character bearer tokens rejected without leaking the token.
        for bad_tok in [
            "",
            "tok\r\nX-Inject: 1",
            "tok\nline",
            "tok\0nul",
            "tok\r",
            "tok\ttab",
            "tok\x7fdel",
        ] {
            let err = ApiLocationClientConfig::new(loopback)
                .with_bearer_token(bad_tok)
                .validate()
                .unwrap_err();
            if !bad_tok.is_empty() {
                assert!(
                    !err.message().contains(bad_tok),
                    "error leaked token: {}",
                    err.message()
                );
            }
        }
    }

    #[test]
    fn parse_valid_location_ipv4_ipv6_and_extra_fields() {
        let job_id = JobId::new(1, 5);
        let entry = parse_location_entry(job_id, valid_json_body().as_bytes()).unwrap();
        assert_eq!(entry.job_id, job_id);
        assert_eq!(entry.worker_id, 42);
        assert_eq!(entry.worker_addr, "127.0.0.1:9001".parse().unwrap());
        assert_eq!(entry.region_id, 7);
        assert_eq!(entry.epoch, PlacementEpoch(9));
        assert_eq!(entry.tenant_id, 100);
        assert_eq!(entry.environment_id, 200);
        assert_eq!(entry.network_id, 300);
        assert_eq!(
            entry.mesh_ids,
            MeshSet::new(&[MESH_ID_BIT | 11, MESH_ID_BIT | 22]).unwrap()
        );

        // IPv6 tunnel_addr, empty mesh_ids, and extra unknown fields including nested/floats/negatives.
        let body = r#"{
            "job_id": "ignored-mismatched-id",
            "worker_id": 1,
            "tunnel_addr": "[2001:db8::1]:4500",
            "region_id": 65535,
            "epoch": 0,
            "tenant_id": 18446744073709551615,
            "environment_id": 4294967295,
            "network_id": 0,
            "mesh_ids": [],
            "extra_nested": {"a": [1, -2, 3.14, 1e-5, true, false, null, "hi\n\u0041\uD83D\uDE00"]}
        }"#;
        let entry = parse_location_entry(job_id, body.as_bytes()).unwrap();
        assert_eq!(entry.job_id, job_id);
        assert_eq!(entry.worker_addr, "[2001:db8::1]:4500".parse().unwrap());
        assert_eq!(entry.region_id, u16::MAX);
        assert_eq!(entry.tenant_id, u64::MAX);
        assert_eq!(entry.environment_id, u32::MAX);
        assert_eq!(entry.mesh_ids, MeshSet::EMPTY);
    }

    #[test]
    fn parse_rejects_malformed_and_invalid_fields() {
        let job_id = JobId::new(2, 9);

        // Non-object top-level and trailing garbage.
        for bad in [
            "[]",
            "null",
            "42",
            r#""str""#,
            &format!("{} trailing", valid_json_body()),
        ] {
            assert!(
                parse_location_entry(job_id, bad.as_bytes()).is_err(),
                "expected error for: {bad}"
            );
        }

        // Duplicate key on an otherwise complete, valid location object.
        let dup_body = format!(
            "{},\"worker_id\":99}}",
            valid_json_body().trim_end_matches('}')
        );
        let dup_err = parse_location_entry(job_id, dup_body.as_bytes()).unwrap_err();
        assert!(
            dup_err.message().contains("duplicate key"),
            "expected duplicate key error, got: {}",
            dup_err.message()
        );

        // Unescaped control character in an otherwise complete, valid location object.
        let ctrl_body = format!(
            "{},\"extra\":\"line1\nline2\"}}",
            valid_json_body().trim_end_matches('}')
        );
        let ctrl_err = parse_location_entry(job_id, ctrl_body.as_bytes()).unwrap_err();
        assert!(
            ctrl_err.message().contains("control character"),
            "expected control character error, got: {}",
            ctrl_err.message()
        );

        // Deeply nested JSON rejected cleanly without stack overflow.
        let deep = format!(
            "{}1{}",
            "[".repeat(MAX_JSON_DEPTH + 10),
            "]".repeat(MAX_JSON_DEPTH + 10)
        );
        assert!(parse_location_entry(job_id, deep.as_bytes()).is_err());

        // Tunnel address validation.
        for bad_addr in [
            "",
            "not-a-socket-addr",
            "127.0.0.1:0",
            "0.0.0.0:9000",
            "[::]:9000",
            "[::ffff:0.0.0.0]:9000",
            "224.0.0.1:9000",
            "[ff02::1]:9000",
            "[::ffff:224.0.0.1]:9000",
            "255.255.255.255:9000",
            "[::ffff:255.255.255.255]:9000",
        ] {
            let body = format!(
                r#"{{"worker_id":1,"tunnel_addr":"{bad_addr}","region_id":1,"epoch":1,"tenant_id":1,"environment_id":1,"network_id":1,"mesh_ids":[]}}"#
            );
            assert!(
                parse_location_entry(job_id, body.as_bytes()).is_err(),
                "expected invalid tunnel_addr: {bad_addr}"
            );
        }

        // Overflow, negative, float, string, MESH_ID_BIT in network_id, invalid mesh_ids.
        let m1 = MESH_ID_BIT | 1;
        let m2 = MESH_ID_BIT | 2;
        let m3 = MESH_ID_BIT | 3;
        let m4 = MESH_ID_BIT | 4;
        let m5 = MESH_ID_BIT | 5;
        for bad in [
            // region_id > u16::MAX
            r#"{"worker_id":1,"tunnel_addr":"127.0.0.1:9000","region_id":65536,"epoch":1,"tenant_id":1,"environment_id":1,"network_id":1,"mesh_ids":[]}"#.to_owned(),
            // environment_id > u32::MAX
            r#"{"worker_id":1,"tunnel_addr":"127.0.0.1:9000","region_id":1,"epoch":1,"tenant_id":1,"environment_id":4294967296,"network_id":1,"mesh_ids":[]}"#.to_owned(),
            // float for integer
            r#"{"worker_id":1.0,"tunnel_addr":"127.0.0.1:9000","region_id":1,"epoch":1,"tenant_id":1,"environment_id":1,"network_id":1,"mesh_ids":[]}"#.to_owned(),
            // negative for integer
            r#"{"worker_id":-1,"tunnel_addr":"127.0.0.1:9000","region_id":1,"epoch":1,"tenant_id":1,"environment_id":1,"network_id":1,"mesh_ids":[]}"#.to_owned(),
            // string for integer
            r#"{"worker_id":"1","tunnel_addr":"127.0.0.1:9000","region_id":1,"epoch":1,"tenant_id":1,"environment_id":1,"network_id":1,"mesh_ids":[]}"#.to_owned(),
            // network_id with MESH_ID_BIT set
            format!(r#"{{"worker_id":1,"tunnel_addr":"127.0.0.1:9000","region_id":1,"epoch":1,"tenant_id":1,"environment_id":1,"network_id":{m1},"mesh_ids":[]}}"#),
            // mesh_ids missing MESH_ID_BIT
            r#"{"worker_id":1,"tunnel_addr":"127.0.0.1:9000","region_id":1,"epoch":1,"tenant_id":1,"environment_id":1,"network_id":1,"mesh_ids":[42]}"#.to_owned(),
            // mesh_ids duplicate
            format!(r#"{{"worker_id":1,"tunnel_addr":"127.0.0.1:9000","region_id":1,"epoch":1,"tenant_id":1,"environment_id":1,"network_id":1,"mesh_ids":[{m1},{m1}]}}"#),
            // mesh_ids > 4
            format!(r#"{{"worker_id":1,"tunnel_addr":"127.0.0.1:9000","region_id":1,"epoch":1,"tenant_id":1,"environment_id":1,"network_id":1,"mesh_ids":[{m1},{m2},{m3},{m4},{m5}]}}"#),
        ] {
            assert!(
                parse_location_entry(job_id, bad.as_bytes()).is_err(),
                "expected error for: {bad}"
            );
        }
    }

    #[test]
    fn parse_http_status_line_validation() {
        assert_eq!(parse_http_status_line("HTTP/1.1 200 OK").unwrap(), 200);
        assert_eq!(
            parse_http_status_line("HTTP/1.0 404 Not Found").unwrap(),
            404
        );
        assert_eq!(parse_http_status_line("HTTP/1.1 503").unwrap(), 503);

        for bad in [
            "",
            "HTTP/2 200 OK",
            "HTTP/1.9 200 OK",
            "HTTP/1.1 99 Low",
            "HTTP/1.1 600 High",
            "HTTP/1.1 20 OK",
            "HTTP/1.1 +200 OK",
            "HTTP/1.1 abc OK",
            " HTTP/1.1 200 OK",
        ] {
            assert!(
                parse_http_status_line(bad).is_err(),
                "expected invalid status line: {bad:?}"
            );
        }
    }
}
