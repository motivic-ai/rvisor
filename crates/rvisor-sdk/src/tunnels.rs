use std::fmt;
use std::sync::atomic::{AtomicBool, Ordering};

use rvisor_protocol::JobId;

use crate::client::{Client, ensure_success};
use crate::error::{Error, Result};
use crate::json::{JsonObject, JsonValue, parse_json};

/// Maximum active tunnels permitted per sandbox.
pub const MAX_TUNNELS_PER_SANDBOX: usize = 16;

/// Validate a sandbox tunnel port (`1..=65535`).
pub fn validate_tunnel_port(port: u16) -> Result<u16> {
    if port == 0 {
        return Err(Error::InvalidInput(
            "`port` must be between 1 and 65535".into(),
        ));
    }
    Ok(port)
}

/// Validate a tunnel identifier: strictly 32 lowercase hexadecimal characters.
pub fn validate_tunnel_id(tunnel_id: &str) -> Result<String> {
    let bytes = tunnel_id.as_bytes();
    if bytes.len() != 32 || !bytes.iter().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
        return Err(Error::InvalidInput(format!(
            "`tunnel_id` must be 32 lowercase hex characters, got `{tunnel_id}`"
        )));
    }
    Ok(tunnel_id.to_owned())
}

fn has_ascii_ctrl_or_ws(s: &str) -> bool {
    s.chars()
        .any(|c| (c as u32) < 0x21 || c == '\x7f' || c.is_whitespace())
}

fn has_ascii_ctrl(s: &str) -> bool {
    s.bytes().any(|b| b < 0x20 || b == 0x7f)
}

/// Authentication mode for a sandbox tunnel (`"token"` or `"public"`).
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
pub enum TunnelAuth {
    Token,
    Public,
}

impl TunnelAuth {
    /// Canonical wire spelling (`"token"` or `"public"`).
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Token => "token",
            Self::Public => "public",
        }
    }

    /// Strict wire parser (`"token"` or `"public"`, no trimming or case folding).
    pub fn parse(raw: &str) -> Result<Self> {
        match raw {
            "token" => Ok(Self::Token),
            "public" => Ok(Self::Public),
            other => Err(Error::InvalidInput(format!(
                "invalid tunnel auth `{other}` (expected `token` or `public`)"
            ))),
        }
    }
}

impl fmt::Display for TunnelAuth {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Secret bearer token protecting a token-authenticated tunnel.
///
/// Neither [`fmt::Debug`] nor [`fmt::Display`] prints the secret; call [`Self::expose`]
/// when the raw token string is explicitly required.
#[derive(Clone, Eq, PartialEq)]
pub struct TunnelToken(String);

impl TunnelToken {
    /// Construct a validated non-empty token without control characters.
    pub fn new(token: impl Into<String>) -> Result<Self> {
        let s = token.into();
        if s.is_empty() || has_ascii_ctrl(&s) {
            return Err(Error::InvalidInput(
                "tunnel token must be a non-empty string without control characters".into(),
            ));
        }
        Ok(Self(s))
    }

    /// Explicitly expose the raw secret token string.
    pub fn expose(&self) -> &str {
        &self.0
    }

    /// Alias for [`Self::expose`].
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Consume this wrapper and return the underlying secret string.
    pub fn into_inner(self) -> String {
        self.0
    }
}

impl fmt::Debug for TunnelToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("TunnelToken(<redacted>)")
    }
}

impl fmt::Display for TunnelToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("<redacted>")
    }
}

/// Existing tunnel summary attached to `HTTP 409 tunnel_conflict`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TunnelCurrent {
    pub tunnel_id: String,
    pub auth: TunnelAuth,
}

impl TunnelCurrent {
    /// Serialize this value to a JSON string.
    pub fn to_json_string(&self) -> String {
        self.to_json_value().to_json_string()
    }

    pub(crate) fn to_json_value(&self) -> JsonValue {
        let mut obj = JsonObject::new();
        obj.insert("tunnel_id".into(), JsonValue::from(self.tunnel_id.as_str()));
        obj.insert("auth".into(), JsonValue::from(self.auth.as_str()));
        JsonValue::Object(obj)
    }

    /// Parse this value from a JSON string.
    pub fn from_json_str(s: &str) -> Result<Self> {
        let val = crate::json::parse_json(s.trim())?;
        Self::from_json_value(&val)
    }

    pub(crate) fn from_json_value(val: &JsonValue) -> Result<Self> {
        let obj = val.as_object().ok_or_else(|| {
            Error::Protocol("expected JSON object for tunnel conflict `current`".into())
        })?;
        let raw_id = obj
            .get("tunnel_id")
            .and_then(JsonValue::as_str)
            .ok_or_else(|| Error::Protocol("missing `tunnel_id` in tunnel `current`".into()))?;
        let tunnel_id = validate_tunnel_id(raw_id).map_err(|e| {
            Error::Protocol(format!("invalid `tunnel_id` in tunnel `current`: {e}"))
        })?;
        let raw_auth = obj
            .get("auth")
            .and_then(JsonValue::as_str)
            .ok_or_else(|| Error::Protocol("missing `auth` in tunnel `current`".into()))?;
        let auth = TunnelAuth::parse(raw_auth)
            .map_err(|e| Error::Protocol(format!("invalid `auth` in tunnel `current`: {e}")))?;
        Ok(Self { tunnel_id, auth })
    }
}

/// Current tunnel generation summary attached to `HTTP 409 tunnel_generation_conflict`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TunnelGenerationCurrent {
    pub tunnel_id: String,
    pub generation: u64,
}

impl TunnelGenerationCurrent {
    /// Serialize this value to a JSON string.
    pub fn to_json_string(&self) -> String {
        self.to_json_value().to_json_string()
    }

    pub(crate) fn to_json_value(&self) -> JsonValue {
        let mut obj = JsonObject::new();
        obj.insert("tunnel_id".into(), JsonValue::from(self.tunnel_id.as_str()));
        obj.insert("generation".into(), JsonValue::from(self.generation));
        JsonValue::Object(obj)
    }

    /// Parse this value from a JSON string.
    pub fn from_json_str(s: &str) -> Result<Self> {
        let val = crate::json::parse_json(s.trim())?;
        Self::from_json_value(&val)
    }

    pub(crate) fn from_json_value(val: &JsonValue) -> Result<Self> {
        let obj = val.as_object().ok_or_else(|| {
            Error::Protocol("expected JSON object for tunnel generation conflict `current`".into())
        })?;
        let raw_id = obj
            .get("tunnel_id")
            .and_then(JsonValue::as_str)
            .ok_or_else(|| {
                Error::Protocol(
                    "missing `tunnel_id` in tunnel generation conflict `current`".into(),
                )
            })?;
        let tunnel_id = validate_tunnel_id(raw_id).map_err(|e| {
            Error::Protocol(format!(
                "invalid `tunnel_id` in tunnel generation conflict `current`: {e}"
            ))
        })?;
        let generation = obj
            .get("generation")
            .and_then(JsonValue::as_u64)
            .filter(|&g| g >= 1)
            .ok_or_else(|| {
                Error::Protocol(
                    "missing or invalid `generation` (>= 1) in tunnel generation conflict `current`"
                        .into(),
                )
            })?;
        Ok(Self {
            tunnel_id,
            generation,
        })
    }
}

/// Wire tunnel record returned by `/v1/sandboxes/<id>/tunnels*`.
///
/// [`fmt::Debug`] uses [`TunnelToken`]'s redacted implementation and never prints the secret.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TunnelInfo {
    pub tunnel_id: String,
    pub port: u16,
    pub url: String,
    pub hostname: String,
    pub auth: TunnelAuth,
    pub token: Option<TunnelToken>,
    pub generation: u64,
    pub created_at_unix_ms: u64,
}

impl TunnelInfo {
    /// Serialize to JSON including `"token"` (or `null` for public tunnels).
    /// Serialize this value to a JSON string.
    pub fn to_json_string(&self) -> String {
        self.to_json_value().to_json_string()
    }

    pub(crate) fn to_json_value(&self) -> JsonValue {
        self.to_json_value_with_token(true)
    }

    /// Serialize to JSON omitting `"token"` for token-authenticated tunnels
    /// (used by CLI `tunnels --json` without `--show-tokens`).
    /// Serialize to JSON with any bearer token redacted.
    pub fn to_json_string_redacted(&self) -> String {
        self.to_json_value_redacted().to_json_string()
    }

    pub(crate) fn to_json_value_redacted(&self) -> JsonValue {
        self.to_json_value_with_token(false)
    }

    fn to_json_value_with_token(&self, include_token: bool) -> JsonValue {
        let mut obj = JsonObject::new();
        obj.insert("tunnel_id".into(), JsonValue::from(self.tunnel_id.as_str()));
        obj.insert("port".into(), JsonValue::from(u64::from(self.port)));
        obj.insert("url".into(), JsonValue::from(self.url.as_str()));
        obj.insert("hostname".into(), JsonValue::from(self.hostname.as_str()));
        obj.insert("auth".into(), JsonValue::from(self.auth.as_str()));
        if include_token {
            let tok_val = match self.token {
                Some(ref tok) => JsonValue::from(tok.expose()),
                None => JsonValue::Null,
            };
            obj.insert("token".into(), tok_val);
        } else if self.token.is_none() {
            obj.insert("token".into(), JsonValue::Null);
        }
        obj.insert("generation".into(), JsonValue::from(self.generation));
        obj.insert(
            "created_at_unix_ms".into(),
            JsonValue::from(self.created_at_unix_ms),
        );
        JsonValue::Object(obj)
    }

    /// Strict parser for tunnel JSON objects.
    /// Parse this value from a JSON string.
    pub fn from_json_str(s: &str) -> Result<Self> {
        let val = crate::json::parse_json(s.trim())?;
        Self::from_json_value(&val)
    }

    pub(crate) fn from_json_value(val: &JsonValue) -> Result<Self> {
        let obj = val
            .as_object()
            .ok_or_else(|| Error::Protocol("expected JSON object for tunnel".into()))?;

        let raw_id = obj
            .get("tunnel_id")
            .and_then(JsonValue::as_str)
            .ok_or_else(|| Error::Protocol("missing `tunnel_id` in tunnel".into()))?;
        let tunnel_id = validate_tunnel_id(raw_id)
            .map_err(|e| Error::Protocol(format!("invalid `tunnel_id` in tunnel: {e}")))?;

        let raw_port = obj
            .get("port")
            .and_then(JsonValue::as_u64)
            .ok_or_else(|| Error::Protocol("missing or invalid `port` in tunnel".into()))?;
        let port = u16::try_from(raw_port)
            .ok()
            .filter(|&p| p >= 1)
            .ok_or_else(|| {
                Error::Protocol(format!(
                    "`port` {raw_port} out of range 1..=65535 in tunnel"
                ))
            })?;

        let url = obj
            .get("url")
            .and_then(JsonValue::as_str)
            .ok_or_else(|| Error::Protocol("missing `url` in tunnel".into()))?;
        if url.is_empty()
            || has_ascii_ctrl_or_ws(url)
            || !(url.starts_with("http://") || url.starts_with("https://"))
            || url.find("://").is_none_or(|i| i + 3 >= url.len())
        {
            return Err(Error::Protocol(
                "invalid `url` in tunnel (expected http:// or https:// URL)".into(),
            ));
        }

        let hostname = obj
            .get("hostname")
            .and_then(JsonValue::as_str)
            .ok_or_else(|| Error::Protocol("missing `hostname` in tunnel".into()))?;
        if hostname.is_empty() || has_ascii_ctrl_or_ws(hostname) {
            return Err(Error::Protocol("invalid `hostname` in tunnel".into()));
        }

        let raw_auth = obj
            .get("auth")
            .and_then(JsonValue::as_str)
            .ok_or_else(|| Error::Protocol("missing `auth` in tunnel".into()))?;
        let auth = TunnelAuth::parse(raw_auth)
            .map_err(|e| Error::Protocol(format!("invalid `auth` in tunnel: {e}")))?;

        let token = match auth {
            TunnelAuth::Public => match obj.get("token") {
                None | Some(JsonValue::Null) => None,
                Some(_) => {
                    return Err(Error::Protocol(
                        "public tunnel must not include `token`".into(),
                    ));
                }
            },
            TunnelAuth::Token => {
                let raw_tok = obj
                    .get("token")
                    .and_then(JsonValue::as_str)
                    .ok_or_else(|| {
                        Error::Protocol("token tunnel requires non-empty string `token`".into())
                    })?;
                if raw_tok.is_empty() || has_ascii_ctrl(raw_tok) {
                    return Err(Error::Protocol(
                        "token tunnel requires non-empty string `token`".into(),
                    ));
                }
                Some(TunnelToken(raw_tok.to_owned()))
            }
        };

        let generation = obj
            .get("generation")
            .and_then(JsonValue::as_u64)
            .ok_or_else(|| Error::Protocol("missing or invalid `generation` in tunnel".into()))?;
        if generation == 0 {
            return Err(Error::Protocol(
                "`generation` must be >= 1 in tunnel".into(),
            ));
        }

        let created_at_unix_ms = obj
            .get("created_at_unix_ms")
            .and_then(JsonValue::as_u64)
            .ok_or_else(|| {
                Error::Protocol("missing or invalid `created_at_unix_ms` in tunnel".into())
            })?;

        Ok(Self {
            tunnel_id,
            port,
            url: url.to_owned(),
            hostname: hostname.to_owned(),
            auth,
            token,
            generation,
            created_at_unix_ms,
        })
    }
}

/// Response from `GET /v1/sandboxes/<id>/tunnels`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TunnelList {
    pub tunnels: Vec<TunnelInfo>,
}

impl TunnelList {
    /// Serialize this value to a JSON string.
    pub fn to_json_string(&self) -> String {
        self.to_json_value().to_json_string()
    }

    pub(crate) fn to_json_value(&self) -> JsonValue {
        let mut obj = JsonObject::new();
        obj.insert(
            "tunnels".into(),
            JsonValue::Array(self.tunnels.iter().map(TunnelInfo::to_json_value).collect()),
        );
        JsonValue::Object(obj)
    }

    /// Serialize to JSON with any bearer token redacted.
    pub fn to_json_string_redacted(&self) -> String {
        self.to_json_value_redacted().to_json_string()
    }

    pub(crate) fn to_json_value_redacted(&self) -> JsonValue {
        let mut obj = JsonObject::new();
        obj.insert(
            "tunnels".into(),
            JsonValue::Array(
                self.tunnels
                    .iter()
                    .map(TunnelInfo::to_json_value_redacted)
                    .collect(),
            ),
        );
        JsonValue::Object(obj)
    }

    /// Parse this value from a JSON string.
    pub fn from_json_str(s: &str) -> Result<Self> {
        let val = crate::json::parse_json(s.trim())?;
        Self::from_json_value(&val)
    }

    pub(crate) fn from_json_value(val: &JsonValue) -> Result<Self> {
        let obj = val
            .as_object()
            .ok_or_else(|| Error::Protocol("expected JSON object for tunnel list".into()))?;
        let raw_items = obj
            .get("tunnels")
            .and_then(JsonValue::as_array)
            .ok_or_else(|| {
                Error::Protocol("tunnel list response missing `tunnels` array".into())
            })?;
        let mut tunnels = Vec::with_capacity(raw_items.len());
        for item in raw_items {
            tunnels.push(TunnelInfo::from_json_value(item)?);
        }
        Ok(Self { tunnels })
    }
}

/// Response from `DELETE /v1/sandboxes/<id>/tunnels/<port>`.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct DeleteTunnelResponse {
    pub removed: bool,
}

impl DeleteTunnelResponse {
    /// Serialize this value to a JSON string.
    pub fn to_json_string(&self) -> String {
        self.to_json_value().to_json_string()
    }

    pub(crate) fn to_json_value(&self) -> JsonValue {
        let mut obj = JsonObject::new();
        obj.insert("removed".into(), JsonValue::from(self.removed));
        JsonValue::Object(obj)
    }

    /// Parse this value from a JSON string.
    pub fn from_json_str(s: &str) -> Result<Self> {
        let val = crate::json::parse_json(s.trim())?;
        Self::from_json_value(&val)
    }

    pub(crate) fn from_json_value(val: &JsonValue) -> Result<Self> {
        let obj = val.as_object().ok_or_else(|| {
            Error::Protocol("expected JSON object for delete tunnel response".into())
        })?;
        let removed = obj
            .get("removed")
            .and_then(JsonValue::as_bool)
            .ok_or_else(|| {
                Error::Protocol(
                    "missing or invalid `removed` bool in delete tunnel response".into(),
                )
            })?;
        Ok(Self { removed })
    }
}

/// Live handle to a sandbox port tunnel bound to a [`Client`] and [`JobId`].
///
/// [`fmt::Debug`] never prints the secret token.
pub struct Tunnel<'a> {
    client: &'a Client,
    job_id: JobId,
    info: TunnelInfo,
    stopped: AtomicBool,
}

impl fmt::Debug for Tunnel<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Tunnel")
            .field("job_id", &self.job_id.to_string())
            .field("info", &self.info)
            .finish()
    }
}

impl<'a> Tunnel<'a> {
    /// Construct a handle from a client, job ID, and fetched [`TunnelInfo`].
    pub fn new(client: &'a Client, job_id: JobId, info: TunnelInfo) -> Self {
        Self {
            client,
            job_id,
            info,
            stopped: AtomicBool::new(false),
        }
    }

    pub fn job_id(&self) -> JobId {
        self.job_id
    }

    pub fn info(&self) -> &TunnelInfo {
        &self.info
    }

    pub fn url(&self) -> &str {
        &self.info.url
    }

    pub fn hostname(&self) -> &str {
        &self.info.hostname
    }

    pub fn token(&self) -> Option<&TunnelToken> {
        self.info.token.as_ref()
    }

    pub fn port(&self) -> u16 {
        self.info.port
    }

    pub fn tunnel_id(&self) -> &str {
        &self.info.tunnel_id
    }

    pub fn auth(&self) -> TunnelAuth {
        self.info.auth
    }

    pub fn generation(&self) -> u64 {
        self.info.generation
    }

    pub fn created_at_unix_ms(&self) -> u64 {
        self.info.created_at_unix_ms
    }

    fn gone_error(&self, replaced_by: Option<String>) -> Error {
        let message = match &replaced_by {
            Some(replaced) => format!(
                "tunnel {} on {}:{} was replaced by {replaced}",
                self.info.tunnel_id, self.job_id, self.info.port
            ),
            None => format!(
                "tunnel {} on {}:{} is no longer live",
                self.info.tunnel_id, self.job_id, self.info.port
            ),
        };
        Error::TunnelGone {
            job_id: self.job_id,
            port: self.info.port,
            tunnel_id: self.info.tunnel_id.clone(),
            replaced_by,
            message,
        }
    }

    /// Stop this specific tunnel by its own `tunnel_id`.
    ///
    /// Succeeds quietly and returns `Ok(false)` when this tunnel is no longer live.
    pub fn stop(&self) -> Result<bool> {
        let removed =
            match self
                .client
                .delete_tunnel(self.job_id, self.info.port, Some(&self.info.tunnel_id))
            {
                Ok(resp) => resp.removed,
                Err(Error::NotFound { .. }) => false,
                Err(err) => return Err(err),
            };
        self.stopped.store(true, Ordering::Release);
        Ok(removed)
    }

    /// Rotate this tunnel's token using its own `tunnel_id` and `generation`,
    /// updating this handle in place.
    ///
    /// Returns [`Error::TunnelGone`] when this handle was already stopped or the tunnel
    /// is no longer live on the server.
    pub fn rotate(&mut self) -> Result<&TunnelInfo> {
        if self.stopped.load(Ordering::Acquire) {
            return Err(self.gone_error(None));
        }
        let updated = match self.client.rotate_tunnel(
            self.job_id,
            self.info.port,
            &self.info.tunnel_id,
            self.info.generation,
        ) {
            Ok(info) => info,
            Err(Error::NotFound { .. }) => return Err(self.gone_error(None)),
            Err(err) => return Err(err),
        };
        self.info = updated;
        Ok(&self.info)
    }

    /// Re-read this port from the API and update this handle in place.
    ///
    /// Returns [`Error::TunnelGone`] when this handle was stopped, the port has no tunnel,
    /// or the port holds a tunnel with a different `tunnel_id`.
    pub fn refresh(&mut self) -> Result<&TunnelInfo> {
        if self.stopped.load(Ordering::Acquire) {
            return Err(self.gone_error(None));
        }
        let updated = match self.client.get_tunnel(self.job_id, self.info.port) {
            Ok(info) => info,
            Err(Error::NotFound { .. }) => return Err(self.gone_error(None)),
            Err(err) => return Err(err),
        };
        if updated.tunnel_id != self.info.tunnel_id {
            return Err(self.gone_error(Some(updated.tunnel_id)));
        }
        self.info = updated;
        Ok(&self.info)
    }
}

impl Client {
    /// `PUT /v1/sandboxes/<id>/tunnels/<port>` — get or create a tunnel on `<id>:<port>`.
    ///
    /// Does not wait for the guest to listen on `port`.
    pub fn create_tunnel(&self, id: JobId, port: u16, auth: TunnelAuth) -> Result<TunnelInfo> {
        let port = validate_tunnel_port(port)?;
        let path = format!("/v1/sandboxes/{id}/tunnels/{port}");
        let mut req_obj = JsonObject::new();
        req_obj.insert("auth".into(), JsonValue::from(auth.as_str()));
        let payload = JsonValue::Object(req_obj).to_json_string();
        let headers = [("Content-Type", "application/json")];
        let resp = self.http()?.request_retry_lost_response(
            "PUT",
            &path,
            &headers,
            Some(payload.as_bytes()),
        )?;
        ensure_success(&path, &resp, &[200, 201])?;
        let val = parse_json(resp.body_str()?.trim())?;
        let info = TunnelInfo::from_json_value(&val)?;
        if info.port != port {
            return Err(Error::Protocol(format!(
                "tunnel response port {} does not match requested port {port}",
                info.port
            )));
        }
        if info.auth != auth {
            return Err(Error::Protocol(format!(
                "tunnel response auth `{}` does not match requested auth `{}`",
                info.auth, auth
            )));
        }
        Ok(info)
    }

    /// `GET /v1/sandboxes/<id>/tunnels` — list active tunnels for a sandbox.
    pub fn list_tunnels(&self, id: JobId) -> Result<TunnelList> {
        let path = format!("/v1/sandboxes/{id}/tunnels");
        let resp = self
            .http()?
            .request_retry_lost_response("GET", &path, &[], None)?;
        ensure_success(&path, &resp, &[200])?;
        let val = parse_json(resp.body_str()?.trim())?;
        TunnelList::from_json_value(&val)
    }

    /// `GET /v1/sandboxes/<id>/tunnels/<port>` — fetch one active tunnel.
    pub fn get_tunnel(&self, id: JobId, port: u16) -> Result<TunnelInfo> {
        let port = validate_tunnel_port(port)?;
        let path = format!("/v1/sandboxes/{id}/tunnels/{port}");
        let resp = self
            .http()?
            .request_retry_lost_response("GET", &path, &[], None)?;
        ensure_success(&path, &resp, &[200])?;
        let val = parse_json(resp.body_str()?.trim())?;
        let info = TunnelInfo::from_json_value(&val)?;
        if info.port != port {
            return Err(Error::Protocol(format!(
                "tunnel response port {} does not match requested port {port}",
                info.port
            )));
        }
        Ok(info)
    }

    /// `DELETE /v1/sandboxes/<id>/tunnels/<port>[?tunnel_id=<t>]` — remove a tunnel.
    pub fn delete_tunnel(
        &self,
        id: JobId,
        port: u16,
        tunnel_id: Option<&str>,
    ) -> Result<DeleteTunnelResponse> {
        let port = validate_tunnel_port(port)?;
        let mut path = format!("/v1/sandboxes/{id}/tunnels/{port}");
        if let Some(tid) = tunnel_id {
            let valid = validate_tunnel_id(tid)?;
            path.push_str("?tunnel_id=");
            path.push_str(&valid);
        }
        let resp = self
            .http()?
            .request_retry_lost_response("DELETE", &path, &[], None)?;
        ensure_success(&path, &resp, &[200])?;
        let val = parse_json(resp.body_str()?.trim())?;
        DeleteTunnelResponse::from_json_value(&val)
    }

    /// `POST /v1/sandboxes/<id>/tunnels/<port>/rotate` — rotate a tunnel token from `from_generation`.
    pub fn rotate_tunnel(
        &self,
        id: JobId,
        port: u16,
        tunnel_id: &str,
        from_generation: u64,
    ) -> Result<TunnelInfo> {
        let port = validate_tunnel_port(port)?;
        let valid_tid = validate_tunnel_id(tunnel_id)?;
        if from_generation == 0 || from_generation == u64::MAX {
            return Err(Error::InvalidInput(
                "`from_generation` must be between 1 and u64::MAX - 1".into(),
            ));
        }
        let path = format!("/v1/sandboxes/{id}/tunnels/{port}/rotate");
        let mut req_obj = JsonObject::new();
        req_obj.insert("tunnel_id".into(), JsonValue::from(valid_tid.as_str()));
        req_obj.insert("from_generation".into(), JsonValue::from(from_generation));
        let payload = JsonValue::Object(req_obj).to_json_string();
        let headers = [("Content-Type", "application/json")];
        let resp = self.http()?.request_retry_lost_response(
            "POST",
            &path,
            &headers,
            Some(payload.as_bytes()),
        )?;
        ensure_success(&path, &resp, &[200])?;
        let val = parse_json(resp.body_str()?.trim())?;
        let info = TunnelInfo::from_json_value(&val)?;
        if info.port != port {
            return Err(Error::Protocol(format!(
                "tunnel rotate response port {} does not match requested port {port}",
                info.port
            )));
        }
        if info.tunnel_id != valid_tid {
            return Err(Error::Protocol(format!(
                "tunnel rotate response tunnel_id `{}` does not match requested `{valid_tid}`",
                info.tunnel_id
            )));
        }
        if info.generation != from_generation + 1 {
            return Err(Error::Protocol(format!(
                "tunnel rotate response generation {} expected {}",
                info.generation,
                from_generation + 1
            )));
        }
        Ok(info)
    }

    /// High-level get-or-create returning a [`Tunnel`] handle bound to this client.
    pub fn tunnel(&self, id: JobId, port: u16, public: bool) -> Result<Tunnel<'_>> {
        let auth = if public {
            TunnelAuth::Public
        } else {
            TunnelAuth::Token
        };
        let info = self.create_tunnel(id, port, auth)?;
        Ok(Tunnel::new(self, id, info))
    }

    /// High-level list returning [`Tunnel`] handles bound to this client.
    pub fn tunnels(&self, id: JobId) -> Result<Vec<Tunnel<'_>>> {
        let list = self.list_tunnels(id)?;
        Ok(list
            .tunnels
            .into_iter()
            .map(|info| Tunnel::new(self, id, info))
            .collect())
    }

    /// High-level untunnel stopping whatever tunnel is currently on `port`.
    pub fn untunnel(&self, id: JobId, port: u16) -> Result<bool> {
        Ok(self.delete_tunnel(id, port, None)?.removed)
    }
}
