#![forbid(unsafe_code)]

//! Router credentials scoped to one `(tenant_id, service_id)` (issue #433).
//!
//! A `ServiceRouter` serves one tenant's service. With one scoped credential presented as
//! `Authorization: Bearer <token>`, it may call — and only for its `(tenant_id, service_id)`:
//!
//! 1. `GET /v1/internal/ingress/service-auth?service_id=<S>`
//! 2. `GET /v1/ingress/lookup?host=<H>`
//! 3. `POST /v1/internal/ingress/sign`
//! 4. `POST /v1/internal/ingress/wakeup`
//!
//! Any other service, tenant, hostname, certificate, or API route answers `403 Forbidden`.
//! Only a salted SHA-256 hash of each token is kept; plaintext is returned once on issuance.
//!
//! Admin issuance/revocation routes:
//! - `POST /v1/internal/services/<service_id>/router-tokens`
//! - `GET /v1/internal/services/<service_id>/router-tokens`
//! - `DELETE /v1/internal/services/<service_id>/router-tokens/<token_id>`

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::sync::{Arc, RwLock};

use ring::digest;
use rvisor_protocol::TenantId;

use crate::directory::{IngressLookupRecord, IngressTarget};
use crate::http::{HttpRequest, HttpResponse};
use crate::json::{JsonObject, JsonValue};
use crate::routes::{ApiState, get_non_null, now_unix_ms};
use crate::routes_m5::{parse_json_body_object, require_admin};
use crate::tenancy::{AuthIdentity, constant_time_eq, encode_hex, fill_random_bytes};

/// Live scoped router tokens allowed per `(tenant_id, service_id)`.
pub const MAX_ROUTER_TOKENS_PER_SERVICE: usize = 64;
/// Global cap on live scoped router tokens held in memory by one API instance.
pub const MAX_ROUTER_TOKENS_TOTAL: usize = 65_536;
/// Maximum byte length of an optional operator label on a router token.
pub const MAX_ROUTER_TOKEN_LABEL_LEN: usize = 128;
/// Domain prefix of [`router_token_hash`]: `SHA-256(domain || salt || token)`.
pub const ROUTER_TOKEN_HASH_DOMAIN: &[u8] = b"rvisor-router-token-v1\0";
const ROUTER_TOKEN_PREFIX: &str = "rvrt_";

/// Verified scope carried by a scoped router credential.
#[derive(Clone, Debug, Eq, PartialEq, Hash)]
pub struct RouterTokenScope {
    pub tenant_id: TenantId,
    pub service_id: String,
}

impl RouterTokenScope {
    /// Returns `true` iff `rec` is a `ReplicaPool` route owned by this exact `(tenant_id, service_id)`.
    pub fn allows_lookup(&self, rec: &IngressLookupRecord) -> bool {
        rec.tenant_id == self.tenant_id
            && matches!(
                &rec.target,
                IngressTarget::ReplicaPool { service_id, .. } if service_id == &self.service_id
            )
    }
}

/// Public metadata of an issued router credential (never holds plaintext or hash).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RouterTokenMetadata {
    pub token_id: String,
    pub tenant_id: TenantId,
    pub service_id: String,
    pub label: String,
    pub created_at_unix_ms: u64,
}

/// Returned once on issuance; the plaintext is never stored and `Debug` redacts it.
#[derive(Clone, Eq, PartialEq)]
pub struct IssuedRouterToken {
    pub metadata: RouterTokenMetadata,
    pub token: String,
}

impl fmt::Debug for IssuedRouterToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("IssuedRouterToken")
            .field("metadata", &self.metadata)
            .field("token", &"<redacted>")
            .finish()
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum RouterTokenError {
    InvalidInput(String),
    TooManyTokens(String),
    RngFailed(String),
}

impl fmt::Display for RouterTokenError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidInput(msg) | Self::TooManyTokens(msg) | Self::RngFailed(msg) => {
                f.write_str(msg)
            }
        }
    }
}

impl std::error::Error for RouterTokenError {}

struct StoredRouterToken {
    metadata: RouterTokenMetadata,
    salt: [u8; 16],
    hash: [u8; 32],
}

#[derive(Default)]
struct StoreInner {
    tokens: HashMap<String, StoredRouterToken>,
    by_scope: HashMap<(TenantId, String), HashSet<String>>,
}

impl StoreInner {
    fn insert(&mut self, token_id: String, stored: StoredRouterToken) {
        let key = (
            stored.metadata.tenant_id,
            stored.metadata.service_id.clone(),
        );
        self.by_scope
            .entry(key)
            .or_default()
            .insert(token_id.clone());
        self.tokens.insert(token_id, stored);
    }

    fn remove(&mut self, token_id: &str) -> bool {
        let Some(stored) = self.tokens.remove(token_id) else {
            return false;
        };
        let key = (stored.metadata.tenant_id, stored.metadata.service_id);
        if let Some(ids) = self.by_scope.get_mut(&key) {
            ids.remove(token_id);
            if ids.is_empty() {
                self.by_scope.remove(&key);
            }
        }
        true
    }
}

/// Revocable, salted SHA-256 router credentials scoped to `(tenant_id, service_id)`.
#[derive(Clone, Default)]
pub struct RouterTokenStore {
    inner: Arc<RwLock<StoreInner>>,
}

impl fmt::Debug for RouterTokenStore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let n = self.inner.read().map(|g| g.tokens.len()).unwrap_or(0);
        f.debug_struct("RouterTokenStore")
            .field("tokens", &n)
            .finish()
    }
}

impl RouterTokenStore {
    pub fn new() -> Self {
        Self::default()
    }

    /// Number of active router tokens currently stored.
    pub fn len(&self) -> usize {
        self.inner
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .tokens
            .len()
    }

    /// Returns `true` when no router tokens are stored.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Mint a new router credential bound to `(tenant_id, service_id)`.
    pub fn issue(
        &self,
        tenant_id: TenantId,
        service_id: &str,
        label: impl Into<String>,
        now_unix_ms: u64,
    ) -> Result<IssuedRouterToken, RouterTokenError> {
        let service_id = service_id.trim();
        if service_id.is_empty() || service_id.contains('/') || service_id.len() > 256 {
            return Err(RouterTokenError::InvalidInput(
                "`service_id` must be non-empty, <= 256 bytes, and contain no `/`".to_owned(),
            ));
        }
        let label = label.into();
        if label.len() > MAX_ROUTER_TOKEN_LABEL_LEN {
            return Err(RouterTokenError::InvalidInput(format!(
                "`label` exceeds {MAX_ROUTER_TOKEN_LABEL_LEN} bytes"
            )));
        }

        let mut rand = [0u8; 8 + 32 + 16];
        fill_random_bytes(&mut rand).map_err(RouterTokenError::RngFailed)?;
        let token_id = format!("rt_{}", encode_hex(&rand[..8]));
        let secret = encode_hex(&rand[8..40]);
        let mut salt = [0u8; 16];
        salt.copy_from_slice(&rand[40..56]);
        let token = format!("{ROUTER_TOKEN_PREFIX}{token_id}.{secret}");
        let hash = router_token_hash(&salt, &token);

        let metadata = RouterTokenMetadata {
            token_id: token_id.clone(),
            tenant_id,
            service_id: service_id.to_owned(),
            label,
            created_at_unix_ms: now_unix_ms,
        };
        let stored = StoredRouterToken {
            metadata: metadata.clone(),
            salt,
            hash,
        };

        let mut guard = self.inner.write().unwrap_or_else(|e| e.into_inner());
        if guard.tokens.len() >= MAX_ROUTER_TOKENS_TOTAL {
            return Err(RouterTokenError::TooManyTokens(format!(
                "global router token limit ({MAX_ROUTER_TOKENS_TOTAL}) reached"
            )));
        }
        let scope_key = (tenant_id, service_id.to_owned());
        if guard
            .by_scope
            .get(&scope_key)
            .is_some_and(|ids| ids.len() >= MAX_ROUTER_TOKENS_PER_SERVICE)
        {
            return Err(RouterTokenError::TooManyTokens(format!(
                "service `{service_id}` for tenant {tenant_id} already holds {MAX_ROUTER_TOKENS_PER_SERVICE} router tokens"
            )));
        }
        if guard.tokens.contains_key(&token_id) {
            return Err(RouterTokenError::RngFailed(
                "random router token id collision".to_owned(),
            ));
        }
        guard.insert(token_id, stored);
        Ok(IssuedRouterToken { metadata, token })
    }

    /// Authenticate a presented bearer token in constant time and return its `(tenant_id, service_id)` scope.
    pub fn authenticate(&self, presented: &str) -> Option<RouterTokenScope> {
        let token_id = parse_router_token_id(presented)?;
        let guard = self.inner.read().unwrap_or_else(|e| e.into_inner());
        let stored = guard.tokens.get(token_id)?;
        let computed = router_token_hash(&stored.salt, presented);
        if constant_time_eq(&computed, &stored.hash) {
            Some(RouterTokenScope {
                tenant_id: stored.metadata.tenant_id,
                service_id: stored.metadata.service_id.clone(),
            })
        } else {
            None
        }
    }

    /// Revoke one router token by `(service_id, token_id)`. Returns `true` if it existed.
    pub fn revoke(&self, service_id: &str, token_id: &str) -> bool {
        let mut guard = self.inner.write().unwrap_or_else(|e| e.into_inner());
        let matches_service = guard
            .tokens
            .get(token_id)
            .is_some_and(|t| t.metadata.service_id == service_id);
        if !matches_service {
            return false;
        }
        guard.remove(token_id)
    }

    /// Revoke all router tokens bound to `(tenant_id, service_id)`. Returns count revoked.
    pub fn revoke_all_for_service(&self, tenant_id: TenantId, service_id: &str) -> usize {
        let mut guard = self.inner.write().unwrap_or_else(|e| e.into_inner());
        let key = (tenant_id, service_id.to_owned());
        let Some(ids) = guard.by_scope.remove(&key) else {
            return 0;
        };
        let mut removed = 0;
        for id in ids {
            if guard.tokens.remove(&id).is_some() {
                removed += 1;
            }
        }
        removed
    }

    /// List active router token metadata for `service_id`, optionally filtered by `tenant_id`.
    pub fn list_for_service(
        &self,
        service_id: &str,
        tenant_id: Option<TenantId>,
    ) -> Vec<RouterTokenMetadata> {
        let guard = self.inner.read().unwrap_or_else(|e| e.into_inner());
        let mut out: Vec<RouterTokenMetadata> = guard
            .tokens
            .values()
            .filter(|t| {
                t.metadata.service_id == service_id
                    && tenant_id.is_none_or(|tid| t.metadata.tenant_id == tid)
            })
            .map(|t| t.metadata.clone())
            .collect();
        out.sort_by(|a, b| {
            a.created_at_unix_ms
                .cmp(&b.created_at_unix_ms)
                .then_with(|| a.token_id.cmp(&b.token_id))
        });
        out
    }
}

/// Domain-separated salted SHA-256 over a router token: `SHA-256(domain || salt || token)`.
pub fn router_token_hash(salt: &[u8; 16], token: &str) -> [u8; 32] {
    let mut ctx = digest::Context::new(&digest::SHA256);
    ctx.update(ROUTER_TOKEN_HASH_DOMAIN);
    ctx.update(salt);
    ctx.update(token.as_bytes());
    let mut out = [0u8; 32];
    out.copy_from_slice(ctx.finish().as_ref());
    out
}

fn parse_router_token_id(token: &str) -> Option<&str> {
    let rest = token.strip_prefix(ROUTER_TOKEN_PREFIX)?;
    let (id, secret) = rest.split_once('.')?;
    if id.is_empty() || secret.is_empty() {
        return None;
    }
    Some(id)
}

/// Uniform `403 Forbidden` response for out-of-scope router credential calls.
pub(crate) fn router_scope_forbidden(directory_state: Option<(u64, &str)>) -> HttpResponse {
    let mut obj = JsonObject::new();
    obj.insert("error".into(), JsonValue::from("forbidden"));
    obj.insert(
        "message".into(),
        JsonValue::from("router credential is not authorized for this resource"),
    );
    if let Some((ver, epoch)) = directory_state {
        obj.insert("directory_version".into(), JsonValue::from(ver));
        obj.insert("directory_epoch".into(), JsonValue::from(epoch));
    }
    HttpResponse::json(403, "Forbidden", &JsonValue::Object(obj))
}

// ============================================================================
// Admin HTTP routes: `/v1/internal/services/<service_id>/router-tokens[/{id}]`
// ============================================================================

pub(crate) fn dispatch_internal_router_tokens(
    req: &HttpRequest,
    auth: AuthIdentity,
    state: &ApiState,
) -> HttpResponse {
    if let Err(resp) = require_admin(
        auth,
        true,
        "only admin can manage scoped service router credentials",
    ) {
        return resp;
    }

    let Some(rest) = req.path.strip_prefix("/v1/internal/services/") else {
        return HttpResponse::error(
            true,
            404,
            "Not Found",
            "not_found",
            "unknown internal route",
        );
    };
    let Some((service_id, tail)) = rest.split_once('/') else {
        return HttpResponse::error(
            true,
            404,
            "Not Found",
            "not_found",
            "unknown internal route",
        );
    };
    if service_id.is_empty() {
        return HttpResponse::error(
            true,
            404,
            "Not Found",
            "not_found",
            "unknown internal route",
        );
    }

    if tail == "router-tokens" {
        return match req.method.as_str() {
            "POST" => handle_issue_router_token(service_id, req, state),
            "GET" | "HEAD" => handle_list_router_tokens(service_id, req, state),
            _ => HttpResponse::error(
                true,
                405,
                "Method Not Allowed",
                "method_not_allowed",
                "supported methods: GET, POST",
            )
            .with_header("Allow", "GET, HEAD, POST"),
        };
    }

    if let Some(token_id) = tail.strip_prefix("router-tokens/")
        && !token_id.is_empty()
        && !token_id.contains('/')
    {
        return match req.method.as_str() {
            "DELETE" => handle_revoke_router_token(service_id, token_id, state),
            _ => HttpResponse::error(
                true,
                405,
                "Method Not Allowed",
                "method_not_allowed",
                "supported method: DELETE",
            )
            .with_header("Allow", "DELETE"),
        };
    }

    HttpResponse::error(
        true,
        404,
        "Not Found",
        "not_found",
        "unknown internal route",
    )
}

fn handle_issue_router_token(
    service_id: &str,
    req: &HttpRequest,
    state: &ApiState,
) -> HttpResponse {
    if state.ingress.is_job_owned_service(service_id) {
        return HttpResponse::error(
            true,
            409,
            "Conflict",
            "route_owned_by_sandbox",
            &format!("service `{service_id}` is owned by a sandbox tunnel"),
        );
    }
    let obj = if req.body.is_empty() {
        JsonObject::new()
    } else {
        match parse_json_body_object(req) {
            Ok(o) => o,
            Err(msg) => {
                return HttpResponse::error(true, 400, "Bad Request", "invalid_request", &msg);
            }
        }
    };

    let body_tid = match get_non_null(&obj, "tenant_id") {
        None => None,
        Some(v) => match v.as_u64() {
            Some(tid) => Some(tid),
            None => {
                return HttpResponse::error(
                    true,
                    400,
                    "Bad Request",
                    "invalid_request",
                    "`tenant_id` must be an unsigned integer",
                );
            }
        },
    };
    let label = match get_non_null(&obj, "label") {
        None => String::new(),
        Some(v) => match v.as_str() {
            Some(s) => s.to_owned(),
            None => {
                return HttpResponse::error(
                    true,
                    400,
                    "Bad Request",
                    "invalid_request",
                    "`label` must be a string",
                );
            }
        },
    };

    let tenant_id = match (state.ingress.service_auth(service_id), body_tid) {
        (Some((owner_tid, _, _)), Some(req_tid)) if owner_tid != req_tid => {
            return HttpResponse::error(
                true,
                409,
                "Conflict",
                "tenant_mismatch",
                &format!(
                    "service `{service_id}` belongs to tenant {owner_tid}, not tenant {req_tid}"
                ),
            );
        }
        (Some((owner_tid, _, _)), _) => owner_tid,
        (None, Some(req_tid)) => req_tid,
        (None, None) => {
            return HttpResponse::error(
                true,
                404,
                "Not Found",
                "service_not_found",
                &format!("service `{service_id}` not found; supply `tenant_id` to pre-issue"),
            );
        }
    };

    match state
        .router_tokens
        .issue(tenant_id, service_id, label, now_unix_ms())
    {
        Ok(issued) => {
            let mut out = metadata_to_json_obj(&issued.metadata);
            out.insert("token".into(), JsonValue::from(issued.token));
            HttpResponse::json(201, "Created", &JsonValue::Object(out))
                .with_header("Cache-Control", "no-store")
        }
        Err(RouterTokenError::InvalidInput(msg)) => {
            HttpResponse::error(true, 400, "Bad Request", "invalid_request", &msg)
        }
        Err(RouterTokenError::TooManyTokens(msg)) => {
            HttpResponse::error(true, 429, "Too Many Requests", "too_many_tokens", &msg)
        }
        Err(RouterTokenError::RngFailed(msg)) => {
            HttpResponse::error(true, 500, "Internal Server Error", "internal_error", &msg)
        }
    }
}

fn handle_list_router_tokens(
    service_id: &str,
    req: &HttpRequest,
    state: &ApiState,
) -> HttpResponse {
    let filter_tid = match req.query_param("tenant_id") {
        None => None,
        Some(raw) => match raw.trim().parse::<u64>() {
            Ok(tid) => Some(tid),
            Err(_) => {
                return HttpResponse::error(
                    true,
                    400,
                    "Bad Request",
                    "invalid_request",
                    "`tenant_id` must be an unsigned integer",
                );
            }
        },
    };
    let items: Vec<JsonValue> = state
        .router_tokens
        .list_for_service(service_id, filter_tid)
        .iter()
        .map(|m| JsonValue::Object(metadata_to_json_obj(m)))
        .collect();
    let mut out = JsonObject::new();
    out.insert("service_id".into(), JsonValue::from(service_id));
    out.insert("tokens".into(), JsonValue::Array(items));
    HttpResponse::json(200, "OK", &JsonValue::Object(out))
}

fn handle_revoke_router_token(service_id: &str, token_id: &str, state: &ApiState) -> HttpResponse {
    if state.ingress.is_job_owned_service(service_id) {
        return HttpResponse::error(
            true,
            409,
            "Conflict",
            "route_owned_by_sandbox",
            &format!("service `{service_id}` is owned by a sandbox tunnel"),
        );
    }
    if !state.router_tokens.revoke(service_id, token_id) {
        return HttpResponse::error(
            true,
            404,
            "Not Found",
            "not_found",
            &format!("router token `{token_id}` not found for service `{service_id}`"),
        );
    }
    let mut out = JsonObject::new();
    out.insert("revoked".into(), JsonValue::from(true));
    out.insert("token_id".into(), JsonValue::from(token_id));
    out.insert("service_id".into(), JsonValue::from(service_id));
    HttpResponse::json(200, "OK", &JsonValue::Object(out))
}

fn metadata_to_json_obj(meta: &RouterTokenMetadata) -> JsonObject {
    let mut obj = JsonObject::new();
    obj.insert("token_id".into(), JsonValue::from(meta.token_id.as_str()));
    obj.insert("tenant_id".into(), JsonValue::from(meta.tenant_id));
    obj.insert(
        "service_id".into(),
        JsonValue::from(meta.service_id.as_str()),
    );
    obj.insert("label".into(), JsonValue::from(meta.label.as_str()));
    obj.insert(
        "created_at_unix_ms".into(),
        JsonValue::from(meta.created_at_unix_ms),
    );
    obj
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn issue_authenticate_and_revoke_roundtrip() {
        let store = RouterTokenStore::new();
        let issued = store
            .issue(10, "web", "router-1", 1_700_000_000_000)
            .expect("issue");
        assert!(issued.token.starts_with(ROUTER_TOKEN_PREFIX));
        assert!(format!("{issued:?}").contains("<redacted>"));
        assert!(!format!("{issued:?}").contains(&issued.token));

        let scope = store
            .authenticate(&issued.token)
            .expect("valid token authenticates");
        assert_eq!(
            scope,
            RouterTokenScope {
                tenant_id: 10,
                service_id: "web".to_owned(),
            }
        );

        let mut tampered = issued.token.clone();
        tampered.push('0');
        assert!(store.authenticate(&tampered).is_none());
        assert!(store.authenticate("rvst_wrong_prefix.abc").is_none());
        assert!(store.authenticate("").is_none());

        assert!(!store.revoke("other-svc", &issued.metadata.token_id));
        assert!(store.revoke("web", &issued.metadata.token_id));
        assert!(store.authenticate(&issued.token).is_none());
        assert!(store.is_empty());
    }

    #[test]
    fn per_service_cap_is_enforced_and_isolated() {
        let store = RouterTokenStore::new();
        for i in 0..MAX_ROUTER_TOKENS_PER_SERVICE {
            store.issue(1, "svc-a", format!("k{i}"), i as u64).unwrap();
        }
        assert!(matches!(
            store.issue(1, "svc-a", "overflow", 999),
            Err(RouterTokenError::TooManyTokens(_))
        ));
        // Another service or tenant is unaffected.
        assert!(store.issue(1, "svc-b", "ok", 999).is_ok());
        assert!(store.issue(2, "svc-a", "ok", 999).is_ok());

        let removed = store.revoke_all_for_service(1, "svc-a");
        assert_eq!(removed, MAX_ROUTER_TOKENS_PER_SERVICE);
        assert!(store.issue(1, "svc-a", "reissued", 1000).is_ok());
    }
}
