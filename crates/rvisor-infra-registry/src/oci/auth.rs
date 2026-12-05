//! OCI Distribution v2 Bearer token authentication and workspace-token exchange.

use std::fmt;
use std::sync::{Arc, RwLock};

use rvisor_common::base64::{decode_std, decode_url_nopad, encode_url_nopad};
use rvisor_common::json::{
    Value as JsonValue, parse_slice as parse_json_slice, to_string as json_to_string,
};
use rvisor_protocol::ProjectId;
use sha2::{Digest, Sha256};

use crate::clock::{Clock, SystemClock};

#[cfg(test)]
#[path = "auth_test.rs"]
mod tests;

const MAX_JWT_PAYLOAD_BYTES: usize = 16 * 1024;
const JWT_HEADER_JSON: &[u8] = br#"{"alg":"HS256","typ":"JWT"}"#;

/// Action requested against an OCI repository.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum OciAction {
    Pull,
    Push,
    Delete,
}

impl OciAction {
    /// Scope action token used in `WWW-Authenticate` and `/v2/token?scope=...`.
    pub const fn as_scope_str(self) -> &'static str {
        match self {
            Self::Pull => "pull",
            Self::Push => "push",
            Self::Delete => "delete",
        }
    }
}

/// Authenticated OCI principal derived from a workspace token or signed Bearer token.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct OciPrincipal {
    pub tenant_id: ProjectId,
    pub workspace_id: String,
    pub allowed_repo_prefixes: Vec<String>,
    pub can_pull: bool,
    pub can_push: bool,
}

impl OciPrincipal {
    /// Returns `true` if this principal is permitted to perform `action` on `repo`.
    pub fn allows(&self, repo: &str, action: OciAction) -> bool {
        let action_ok = match action {
            OciAction::Pull => self.can_pull,
            OciAction::Push | OciAction::Delete => self.can_push,
        };
        if !action_ok {
            return false;
        }
        if self.allowed_repo_prefixes.is_empty() {
            return true;
        }
        self.allowed_repo_prefixes.iter().any(|prefix| {
            let trimmed = prefix.trim_end_matches('/');
            repo == trimmed
                || (repo.len() > trimmed.len()
                    && repo.starts_with(trimmed)
                    && repo.as_bytes()[trimmed.len()] == b'/')
        })
    }
}

/// Short-lived Bearer token returned by `GET /v2/token`.
#[derive(Clone, Eq, PartialEq)]
pub struct IssuedBearerToken {
    pub token: String,
    pub expires_in_secs: u64,
    pub issued_at_unix_secs: u64,
}

impl fmt::Debug for IssuedBearerToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("IssuedBearerToken")
            .field("token", &"<redacted>")
            .field("expires_in_secs", &self.expires_in_secs)
            .field("issued_at_unix_secs", &self.issued_at_unix_secs)
            .finish()
    }
}

/// Authentication / authorization failure on the OCI v2 surface.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum OciAuthError {
    Unauthorized(String),
    Denied(String),
}

impl fmt::Display for OciAuthError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unauthorized(msg) => write!(f, "unauthorized: {msg}"),
            Self::Denied(msg) => write!(f, "denied: {msg}"),
        }
    }
}

impl std::error::Error for OciAuthError {}

/// Authenticator backing `/v2/` Bearer token checks and `/v2/token` exchanges.
pub trait OciTokenAuthenticator: Send + Sync {
    /// Validate a `Bearer` token and return the authenticated [`OciPrincipal`].
    fn authenticate_bearer(&self, token: &str) -> Result<OciPrincipal, OciAuthError>;

    /// Exchange a workspace token (presented via Basic or Bearer auth at `/v2/token`) for a
    /// short-lived signed Bearer token.
    fn exchange_workspace_token(
        &self,
        workspace_token: &str,
        scope: Option<&str>,
    ) -> Result<IssuedBearerToken, OciAuthError>;
}

/// Grant attached to a registered rvisor workspace token.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct WorkspaceTokenGrant {
    pub tenant_id: ProjectId,
    pub workspace_id: String,
    pub allowed_repo_prefixes: Vec<String>,
    pub can_pull: bool,
    pub can_push: bool,
}

impl WorkspaceTokenGrant {
    fn into_principal(self) -> OciPrincipal {
        OciPrincipal {
            tenant_id: self.tenant_id,
            workspace_id: self.workspace_id,
            allowed_repo_prefixes: self.allowed_repo_prefixes,
            can_pull: self.can_pull,
            can_push: self.can_push,
        }
    }
}

struct HashedGrant {
    token_hash: [u8; 32],
    grant: WorkspaceTokenGrant,
}

/// Workspace-token authenticator that stores only SHA-256 hashes of workspace tokens and issues
/// short-lived HMAC-SHA256 signed Bearer tokens.
pub struct WorkspaceTokenAuthenticator {
    signing_key: [u8; 32],
    token_ttl_secs: u64,
    clock: Arc<dyn Clock>,
    grants: RwLock<Vec<HashedGrant>>,
}

impl fmt::Debug for WorkspaceTokenAuthenticator {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let count = self.grants.read().map(|g| g.len()).unwrap_or(0);
        f.debug_struct("WorkspaceTokenAuthenticator")
            .field("signing_key", &"<redacted>")
            .field("token_ttl_secs", &self.token_ttl_secs)
            .field("registered_tokens", &count)
            .finish()
    }
}

impl WorkspaceTokenAuthenticator {
    /// Create a new authenticator with an explicit [`Clock`].
    pub fn new(signing_key: [u8; 32], token_ttl_secs: u64, clock: Arc<dyn Clock>) -> Self {
        Self {
            signing_key,
            token_ttl_secs: token_ttl_secs.max(1),
            clock,
            grants: RwLock::new(Vec::new()),
        }
    }

    /// Create a new authenticator backed by [`SystemClock`].
    pub fn with_system_clock(signing_key: [u8; 32], token_ttl_secs: u64) -> Self {
        Self::new(signing_key, token_ttl_secs, Arc::new(SystemClock))
    }

    /// Register or replace a workspace token grant. Only the SHA-256 digest of `plaintext_token`
    /// is retained in memory.
    pub fn register_workspace_token(&self, plaintext_token: &str, grant: WorkspaceTokenGrant) {
        let token_hash = sha256_bytes(plaintext_token.as_bytes());
        let mut guard = self.grants.write().unwrap_or_else(|e| e.into_inner());
        if let Some(existing) = guard
            .iter_mut()
            .find(|entry| constant_time_eq(&entry.token_hash, &token_hash))
        {
            existing.grant = grant;
        } else {
            guard.push(HashedGrant { token_hash, grant });
        }
    }

    /// Revoke a previously registered workspace token. Returns `true` if removed.
    pub fn revoke_workspace_token(&self, plaintext_token: &str) -> bool {
        let token_hash = sha256_bytes(plaintext_token.as_bytes());
        let mut guard = self.grants.write().unwrap_or_else(|e| e.into_inner());
        let before = guard.len();
        guard.retain(|entry| !constant_time_eq(&entry.token_hash, &token_hash));
        guard.len() != before
    }

    fn lookup_workspace_token(&self, plaintext_token: &str) -> Option<OciPrincipal> {
        if plaintext_token.is_empty() {
            return None;
        }
        let candidate = sha256_bytes(plaintext_token.as_bytes());
        let guard = self.grants.read().unwrap_or_else(|e| e.into_inner());
        let mut matched: Option<WorkspaceTokenGrant> = None;
        for entry in guard.iter() {
            if constant_time_eq(&entry.token_hash, &candidate) {
                matched = Some(entry.grant.clone());
            }
        }
        matched.map(WorkspaceTokenGrant::into_principal)
    }

    fn mint_signed_token(&self, principal: &OciPrincipal) -> IssuedBearerToken {
        let now_secs = self.clock.now_unix_ms() / 1000;
        let exp_secs = now_secs.saturating_add(self.token_ttl_secs);
        let header_b64 = encode_url_nopad(JWT_HEADER_JSON);

        let ws_json = json_to_string(&JsonValue::String(principal.workspace_id.clone()));
        let mut prefixes_json = String::from("[");
        for (idx, p) in principal.allowed_repo_prefixes.iter().enumerate() {
            if idx > 0 {
                prefixes_json.push(',');
            }
            prefixes_json.push_str(&json_to_string(&JsonValue::String(p.clone())));
        }
        prefixes_json.push(']');

        let payload_json = format!(
            "{{\"tenant_id\":{},\"workspace_id\":{ws_json},\"prefixes\":{prefixes_json},\"can_pull\":{},\"can_push\":{},\"iat\":{now_secs},\"exp\":{exp_secs}}}",
            principal.tenant_id, principal.can_pull, principal.can_push,
        );
        let payload_b64 = encode_url_nopad(payload_json.as_bytes());
        let signing_input = format!("{header_b64}.{payload_b64}");
        let sig = hmac_sha256(&self.signing_key, signing_input.as_bytes());
        let sig_b64 = encode_url_nopad(&sig);

        IssuedBearerToken {
            token: format!("{signing_input}.{sig_b64}"),
            expires_in_secs: self.token_ttl_secs,
            issued_at_unix_secs: now_secs,
        }
    }

    fn verify_signed_token(&self, token: &str) -> Result<OciPrincipal, OciAuthError> {
        let mut parts = token.split('.');
        let (Some(header_b64), Some(payload_b64), Some(sig_b64), None) =
            (parts.next(), parts.next(), parts.next(), parts.next())
        else {
            return Err(OciAuthError::Unauthorized("malformed bearer token".into()));
        };

        let expected_sig = hmac_sha256(
            &self.signing_key,
            format!("{header_b64}.{payload_b64}").as_bytes(),
        );
        let provided_sig = decode_url_nopad(sig_b64)
            .map_err(|_| OciAuthError::Unauthorized("invalid bearer token signature".into()))?;
        if !constant_time_eq(&expected_sig, &provided_sig) {
            return Err(OciAuthError::Unauthorized(
                "bearer token signature verification failed".into(),
            ));
        }

        let payload_bytes = decode_url_nopad(payload_b64)
            .map_err(|_| OciAuthError::Unauthorized("invalid bearer token payload".into()))?;
        let val = parse_json_slice(&payload_bytes, MAX_JWT_PAYLOAD_BYTES)
            .map_err(|_| OciAuthError::Unauthorized("malformed bearer token JSON".into()))?;
        let JsonValue::Object(obj) = val else {
            return Err(OciAuthError::Unauthorized(
                "bearer token payload must be an object".into(),
            ));
        };

        let exp = obj
            .get("exp")
            .and_then(|v| match v {
                JsonValue::Number(n) => n.as_u64(),
                _ => None,
            })
            .ok_or_else(|| OciAuthError::Unauthorized("bearer token missing exp".into()))?;
        let now_secs = self.clock.now_unix_ms() / 1000;
        if now_secs >= exp {
            return Err(OciAuthError::Unauthorized("bearer token expired".into()));
        }

        let tenant_id = obj
            .get("tenant_id")
            .and_then(|v| match v {
                JsonValue::Number(n) => n.as_u64(),
                _ => None,
            })
            .ok_or_else(|| OciAuthError::Unauthorized("bearer token missing tenant_id".into()))?;
        let workspace_id = obj
            .get("workspace_id")
            .and_then(|v| match v {
                JsonValue::String(s) => Some(s.clone()),
                _ => None,
            })
            .ok_or_else(|| {
                OciAuthError::Unauthorized("bearer token missing workspace_id".into())
            })?;
        let can_pull = matches!(obj.get("can_pull"), Some(JsonValue::Bool(true)));
        let can_push = matches!(obj.get("can_push"), Some(JsonValue::Bool(true)));
        let mut allowed_repo_prefixes = Vec::new();
        if let Some(JsonValue::Array(arr)) = obj.get("prefixes") {
            for item in arr {
                if let JsonValue::String(s) = item {
                    allowed_repo_prefixes.push(s.clone());
                }
            }
        }

        Ok(OciPrincipal {
            tenant_id,
            workspace_id,
            allowed_repo_prefixes,
            can_pull,
            can_push,
        })
    }
}

impl OciTokenAuthenticator for WorkspaceTokenAuthenticator {
    fn authenticate_bearer(&self, token: &str) -> Result<OciPrincipal, OciAuthError> {
        if token.is_empty() {
            return Err(OciAuthError::Unauthorized("empty bearer token".into()));
        }
        if token.bytes().filter(|&b| b == b'.').count() == 2 {
            return self.verify_signed_token(token);
        }
        self.lookup_workspace_token(token)
            .ok_or_else(|| OciAuthError::Unauthorized("invalid workspace token".into()))
    }

    fn exchange_workspace_token(
        &self,
        workspace_token: &str,
        scope: Option<&str>,
    ) -> Result<IssuedBearerToken, OciAuthError> {
        let principal = self
            .lookup_workspace_token(workspace_token)
            .ok_or_else(|| OciAuthError::Unauthorized("invalid workspace credentials".into()))?;

        if let Some(scope_str) = scope.filter(|s| !s.is_empty())
            && let Some((repo, actions)) = parse_repository_scope(scope_str)
        {
            for action in actions {
                if !principal.allows(repo, action) {
                    return Err(OciAuthError::Denied(format!(
                        "workspace '{}' is not permitted to {} repository '{repo}'",
                        principal.workspace_id,
                        action.as_scope_str()
                    )));
                }
            }
        }

        Ok(self.mint_signed_token(&principal))
    }
}

/// Parse an OCI `scope` parameter of the form `repository:<name>:<act1>[,<act2>...]`.
pub(crate) fn parse_repository_scope(scope: &str) -> Option<(&str, Vec<OciAction>)> {
    let mut parts = scope.split(':');
    let kind = parts.next()?;
    if kind != "repository" {
        return None;
    }
    let repo = parts.next()?;
    let actions_raw = parts.next()?;
    if parts.next().is_some() || repo.is_empty() {
        return None;
    }
    let mut actions = Vec::new();
    for tok in actions_raw.split(',') {
        match tok.trim() {
            "pull" => actions.push(OciAction::Pull),
            "push" => actions.push(OciAction::Push),
            "delete" => actions.push(OciAction::Delete),
            "*" => {
                actions.push(OciAction::Pull);
                actions.push(OciAction::Push);
                actions.push(OciAction::Delete);
            }
            "" => {}
            _ => return None,
        }
    }
    Some((repo, actions))
}

/// Extract a workspace token from `Authorization: Basic <base64(user:token)>` or
/// `Authorization: Bearer <token>`.
pub(crate) fn extract_exchange_credential(auth_header: &str) -> Option<String> {
    let trimmed = auth_header.trim();
    if let Some(rest) = strip_prefix_ignore_ascii_case(trimmed, "Bearer ") {
        let tok = rest.trim();
        return (!tok.is_empty()).then(|| tok.to_owned());
    }
    if let Some(rest) = strip_prefix_ignore_ascii_case(trimmed, "Basic ") {
        let decoded = decode_std(rest.trim()).ok()?;
        let creds = String::from_utf8(decoded).ok()?;
        let (user, pass) = creds.split_once(':')?;
        if !pass.is_empty() {
            return Some(pass.to_owned());
        }
        if !user.is_empty() {
            return Some(user.to_owned());
        }
    }
    None
}

/// Extract a Bearer token from `Authorization: Bearer <token>`.
pub(crate) fn extract_bearer_token(auth_header: &str) -> Option<&str> {
    let rest = strip_prefix_ignore_ascii_case(auth_header.trim(), "Bearer ")?;
    let tok = rest.trim();
    (!tok.is_empty()).then_some(tok)
}

fn strip_prefix_ignore_ascii_case<'a>(s: &'a str, prefix: &str) -> Option<&'a str> {
    if s.len() < prefix.len() {
        return None;
    }
    if s[..prefix.len()].eq_ignore_ascii_case(prefix) {
        Some(&s[prefix.len()..])
    } else {
        None
    }
}

fn sha256_bytes(data: &[u8]) -> [u8; 32] {
    let mut h = Sha256::new();
    h.update(data);
    h.finalize().into()
}

/// Constant-time byte-slice equality check.
pub(crate) fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

/// RFC 2104 HMAC-SHA256.
fn hmac_sha256(key: &[u8], message: &[u8]) -> [u8; 32] {
    const BLOCK_SIZE: usize = 64;
    let mut key_block = [0u8; BLOCK_SIZE];
    if key.len() > BLOCK_SIZE {
        let hashed = sha256_bytes(key);
        key_block[..32].copy_from_slice(&hashed);
    } else {
        key_block[..key.len()].copy_from_slice(key);
    }

    let mut ipad = [0x36u8; BLOCK_SIZE];
    let mut opad = [0x5cu8; BLOCK_SIZE];
    for i in 0..BLOCK_SIZE {
        ipad[i] ^= key_block[i];
        opad[i] ^= key_block[i];
    }

    let mut inner = Sha256::new();
    inner.update(ipad);
    inner.update(message);
    let inner_digest = inner.finalize();

    let mut outer = Sha256::new();
    outer.update(opad);
    outer.update(inner_digest);
    outer.finalize().into()
}
