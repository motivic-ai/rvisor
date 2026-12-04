//! Service bearer tokens (issue #210): a server takes a token unless its declaration opts out.
//!
//! A token is scoped to one service or to the whole workspace (tenant). Only a salted SHA-256
//! of it is kept. The per-service router either pulls [`ServiceAuthSnapshot`] and checks
//! locally with [`service_token_hash`], or asks `POST /v1/internal/ingress/service-auth/verify`.

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::sync::{Arc, RwLock};

use ring::digest;
use rvisor_protocol::TenantId;

use crate::directory::IngressDirectory;
use crate::http::{HttpRequest, HttpResponse};
use crate::json::{JsonObject, JsonValue};
use crate::router_tokens::{RouterTokenScope, router_scope_forbidden};
use crate::routes::{ApiState, get_non_null, now_unix_ms};
use crate::routes_m5::{parse_json_body_object, require_authenticated};
use crate::tenancy::{AuthIdentity, constant_time_eq, encode_hex, fill_random_bytes};

/// Whether a server without an explicit `auth_mode` requires a bearer token. Flip here only.
pub const DEFAULT_SERVICE_AUTH_REQUIRED: bool = true;
/// Live tokens one tenant may hold across all of its services and its workspace.
pub const MAX_SERVICE_TOKENS_PER_TENANT: usize = 1024;
pub const MAX_SERVICE_TOKEN_LABEL_LEN: usize = 128;
/// Domain prefix of [`service_token_hash`]: `SHA-256(domain || salt || token)`.
pub const SERVICE_TOKEN_HASH_DOMAIN: &[u8] = b"rvisor-service-token-v1\0";
const SERVICE_TOKEN_PREFIX: &str = "rvst_";
/// A router must deny every request once its snapshot is older than this; it bounds how long a
/// revoked token keeps working at a router.
pub const SERVICE_AUTH_SNAPSHOT_MAX_AGE_MS: u64 = 5_000;

#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
pub enum ServiceAuthMode {
    Public,
    BearerToken,
}

impl Default for ServiceAuthMode {
    fn default() -> Self {
        if DEFAULT_SERVICE_AUTH_REQUIRED {
            Self::BearerToken
        } else {
            Self::Public
        }
    }
}

impl ServiceAuthMode {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Public => "public",
            Self::BearerToken => "bearer_token",
        }
    }

    pub fn parse(s: &str) -> Result<Self, String> {
        match s.trim() {
            "public" => Ok(Self::Public),
            "bearer_token" => Ok(Self::BearerToken),
            other => Err(format!(
                "invalid auth_mode `{other}`: expected `public` or `bearer_token`"
            )),
        }
    }

    pub const fn requires_token(self) -> bool {
        matches!(self, Self::BearerToken)
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Hash)]
pub enum ServiceTokenScope {
    /// Valid on every service the tenant owns.
    Workspace,
    /// Valid on one service of the tenant.
    Service(String),
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ServiceTokenMetadata {
    pub token_id: String,
    pub tenant_id: TenantId,
    pub scope: ServiceTokenScope,
    pub label: String,
    pub created_at_unix_ms: u64,
}

/// Returned once at issue; the plaintext is never stored. `Debug` redacts it.
#[derive(Clone, Eq, PartialEq)]
pub struct IssuedServiceToken {
    pub metadata: ServiceTokenMetadata,
    pub token: String,
}

impl fmt::Debug for IssuedServiceToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("IssuedServiceToken")
            .field("metadata", &self.metadata)
            .field("token", &"<redacted>")
            .finish()
    }
}

/// What a router needs to check a token without the plaintext.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ServiceTokenHash {
    pub token_id: String,
    pub salt: [u8; 16],
    pub hash: [u8; 32],
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ServiceAuthSnapshot {
    pub service_id: String,
    pub tenant_id: TenantId,
    pub auth_mode: ServiceAuthMode,
    pub tokens: Vec<ServiceTokenHash>,
    pub token_version: u64,
    pub directory_version: u64,
}

impl ServiceAuthSnapshot {
    /// The router-side check: same answer as [`authorize_service_request`] for this snapshot.
    pub fn verify(&self, presented: Option<&str>) -> bool {
        if !self.auth_mode.requires_token() {
            return true;
        }
        let Some(token) = presented else {
            return false;
        };
        let Some(token_id) = parse_service_token_id(token) else {
            return false;
        };
        self.tokens.iter().any(|t| {
            t.token_id == token_id && constant_time_eq(&service_token_hash(&t.salt, token), &t.hash)
        })
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ServiceAuthDecision {
    Allowed {
        tenant_id: TenantId,
        token_id: Option<String>,
    },
    Denied(&'static str),
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ServiceAuthError {
    InvalidInput(String),
    TooManyTokens(TenantId),
    RngFailed(String),
}

impl fmt::Display for ServiceAuthError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidInput(msg) | Self::RngFailed(msg) => f.write_str(msg),
            Self::TooManyTokens(tid) => write!(
                f,
                "tenant {tid} already holds {MAX_SERVICE_TOKENS_PER_TENANT} service tokens"
            ),
        }
    }
}

impl std::error::Error for ServiceAuthError {}

struct StoredToken {
    metadata: ServiceTokenMetadata,
    salt: [u8; 16],
    hash: [u8; 32],
    /// Set by [`ServiceTokenStore::set_derived_service_token`]: bounded by what derives it,
    /// not counted against [`MAX_SERVICE_TOKENS_PER_TENANT`].
    derived: bool,
}

#[derive(Default)]
struct TenantTokens {
    ids: HashSet<String>,
    /// How many of `ids` are derived tokens.
    derived: usize,
    /// Store-wide sequence number of this tenant's last change; never repeats while non-empty.
    version: u64,
}

#[derive(Default)]
struct StoreInner {
    tokens: HashMap<String, StoredToken>,
    tenants: HashMap<TenantId, TenantTokens>,
    seq: u64,
}

impl StoreInner {
    fn insert(&mut self, token_id: String, stored: StoredToken) {
        self.seq += 1;
        let t = self.tenants.entry(stored.metadata.tenant_id).or_default();
        if t.ids.insert(token_id.clone()) && stored.derived {
            t.derived += 1;
        }
        t.version = self.seq;
        self.tokens.insert(token_id, stored);
    }

    fn remove(&mut self, token_id: &str) {
        let Some(stored) = self.tokens.remove(token_id) else {
            return;
        };
        self.seq += 1;
        let tid = stored.metadata.tenant_id;
        if let Some(t) = self.tenants.get_mut(&tid) {
            if t.ids.remove(token_id) && stored.derived {
                t.derived -= 1;
            }
            t.version = self.seq;
            if t.ids.is_empty() {
                self.tenants.remove(&tid);
            }
        }
    }

    fn of_tenant(&self, tenant_id: TenantId) -> impl Iterator<Item = &StoredToken> {
        self.tenants
            .get(&tenant_id)
            .into_iter()
            .flat_map(|t| t.ids.iter())
            .filter_map(|id| self.tokens.get(id))
    }
}

/// Revocable service tokens. Revoking deletes the record, and ids are random, so a revoked
/// token can never come back.
#[derive(Clone, Default)]
pub struct ServiceTokenStore {
    inner: Arc<RwLock<StoreInner>>,
}

impl fmt::Debug for ServiceTokenStore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let n = self.inner.read().map(|g| g.tokens.len()).unwrap_or(0);
        f.debug_struct("ServiceTokenStore")
            .field("tokens", &n)
            .finish()
    }
}

impl ServiceTokenStore {
    pub fn new() -> Self {
        Self::default()
    }

    /// Changes on every issue and revoke of `tenant_id`'s tokens and on nobody else's, so one
    /// tenant's churn never makes another tenant's routers refetch. `0` when it holds none.
    pub fn version(&self, tenant_id: TenantId) -> u64 {
        let guard = self.inner.read().unwrap_or_else(|e| e.into_inner());
        guard.tenants.get(&tenant_id).map_or(0, |t| t.version)
    }

    pub fn issue(
        &self,
        tenant_id: TenantId,
        scope: ServiceTokenScope,
        label: &str,
    ) -> Result<IssuedServiceToken, ServiceAuthError> {
        let label = label.trim();
        if label.len() > MAX_SERVICE_TOKEN_LABEL_LEN || label.bytes().any(|b| b.is_ascii_control())
        {
            return Err(ServiceAuthError::InvalidInput(format!(
                "label must be at most {MAX_SERVICE_TOKEN_LABEL_LEN} bytes without control characters"
            )));
        }
        let mut rand = [0u8; 12 + 32 + 16];
        fill_random_bytes(&mut rand).map_err(ServiceAuthError::RngFailed)?;
        let token_id = encode_hex(&rand[..12]);
        let token = format_service_token(&token_id, &encode_hex(&rand[12..44]));
        let mut salt = [0u8; 16];
        salt.copy_from_slice(&rand[44..]);
        let metadata = ServiceTokenMetadata {
            token_id: token_id.clone(),
            tenant_id,
            scope,
            label: label.to_owned(),
            created_at_unix_ms: now_unix_ms(),
        };
        let stored = StoredToken {
            metadata: metadata.clone(),
            salt,
            hash: service_token_hash(&salt, &token),
            derived: false,
        };

        let mut guard = self.inner.write().unwrap_or_else(|e| e.into_inner());
        let count = guard
            .tenants
            .get(&tenant_id)
            .map_or(0, |t| t.ids.len() - t.derived);
        if count >= MAX_SERVICE_TOKENS_PER_TENANT {
            return Err(ServiceAuthError::TooManyTokens(tenant_id));
        }
        if guard.tokens.contains_key(&token_id) {
            return Err(ServiceAuthError::RngFailed(
                "service token id collision".to_owned(),
            ));
        }
        guard.insert(token_id, stored);
        Ok(IssuedServiceToken { metadata, token })
    }

    pub fn list(
        &self,
        tenant_id: TenantId,
        scope: &ServiceTokenScope,
    ) -> Vec<ServiceTokenMetadata> {
        let guard = self.inner.read().unwrap_or_else(|e| e.into_inner());
        let mut out: Vec<_> = guard
            .of_tenant(tenant_id)
            .filter(|t| &t.metadata.scope == scope)
            .map(|t| t.metadata.clone())
            .collect();
        out.sort_by(|a, b| {
            (a.created_at_unix_ms, &a.token_id).cmp(&(b.created_at_unix_ms, &b.token_id))
        });
        out
    }

    /// Returns `false` when no such token exists for this tenant and scope.
    pub fn revoke(&self, tenant_id: TenantId, scope: &ServiceTokenScope, token_id: &str) -> bool {
        let mut guard = self.inner.write().unwrap_or_else(|e| e.into_inner());
        let owned = guard
            .tokens
            .get(token_id)
            .is_some_and(|t| t.metadata.tenant_id == tenant_id && &t.metadata.scope == scope);
        if owned {
            guard.remove(token_id);
        }
        owned
    }

    /// Atomically replace every token scoped to `service_id` for `tenant_id` with one
    /// caller-derived token (storing only a fresh random salt and its salted SHA-256). The
    /// caller bounds how many it derives; they do not use the tenant's issued-token limit.
    pub(crate) fn set_derived_service_token(
        &self,
        tenant_id: TenantId,
        service_id: &str,
        token_id: &str,
        token: &str,
        label: &str,
    ) -> Result<(), ServiceAuthError> {
        let label = label.trim();
        if label.len() > MAX_SERVICE_TOKEN_LABEL_LEN || label.bytes().any(|b| b.is_ascii_control())
        {
            return Err(ServiceAuthError::InvalidInput(format!(
                "label must be at most {MAX_SERVICE_TOKEN_LABEL_LEN} bytes without control characters"
            )));
        }
        if parse_service_token_id(token) != Some(token_id) {
            return Err(ServiceAuthError::InvalidInput(
                "derived service token does not match its token_id".to_owned(),
            ));
        }
        let mut salt = [0u8; 16];
        fill_random_bytes(&mut salt).map_err(ServiceAuthError::RngFailed)?;
        let metadata = ServiceTokenMetadata {
            token_id: token_id.to_owned(),
            tenant_id,
            scope: ServiceTokenScope::Service(service_id.to_owned()),
            label: label.to_owned(),
            created_at_unix_ms: now_unix_ms(),
        };
        let stored = StoredToken {
            metadata,
            salt,
            hash: service_token_hash(&salt, token),
            derived: true,
        };

        let mut guard = self.inner.write().unwrap_or_else(|e| e.into_inner());
        let doomed: Vec<String> = guard
            .of_tenant(tenant_id)
            .filter(
                |t| matches!(&t.metadata.scope, ServiceTokenScope::Service(s) if s == service_id),
            )
            .map(|t| t.metadata.token_id.clone())
            .collect();
        if guard.tokens.contains_key(token_id) && !doomed.iter().any(|id| id == token_id) {
            return Err(ServiceAuthError::RngFailed(
                "service token id collision".to_owned(),
            ));
        }
        for id in &doomed {
            guard.remove(id);
        }
        guard.insert(token_id.to_owned(), stored);
        Ok(())
    }

    /// Drop every token scoped to a service that no longer exists.
    pub fn revoke_service(&self, tenant_id: TenantId, service_id: &str) -> usize {
        let mut guard = self.inner.write().unwrap_or_else(|e| e.into_inner());
        let doomed: Vec<String> = guard
            .of_tenant(tenant_id)
            .filter(
                |t| matches!(&t.metadata.scope, ServiceTokenScope::Service(s) if s == service_id),
            )
            .map(|t| t.metadata.token_id.clone())
            .collect();
        for id in &doomed {
            guard.remove(id);
        }
        doomed.len()
    }

    /// Check `token` for `service_id` owned by `tenant_id`. Every mismatch is `None`.
    pub fn verify(
        &self,
        tenant_id: TenantId,
        service_id: &str,
        token: &str,
    ) -> Option<ServiceTokenMetadata> {
        let token_id = parse_service_token_id(token)?;
        let guard = self.inner.read().unwrap_or_else(|e| e.into_inner());
        let stored = guard.tokens.get(token_id)?;
        let computed = service_token_hash(&stored.salt, token);
        let hash_ok = constant_time_eq(&computed, &stored.hash);
        (hash_ok
            && stored.metadata.tenant_id == tenant_id
            && scope_covers(&stored.metadata.scope, service_id))
        .then(|| stored.metadata.clone())
    }

    /// Check `token` strictly scoped to `Service(service_id)` (excluding workspace tokens).
    pub(crate) fn verify_service_only(
        &self,
        tenant_id: TenantId,
        service_id: &str,
        token: &str,
    ) -> Option<ServiceTokenMetadata> {
        let token_id = parse_service_token_id(token)?;
        let guard = self.inner.read().unwrap_or_else(|e| e.into_inner());
        let stored = guard.tokens.get(token_id)?;
        let computed = service_token_hash(&stored.salt, token);
        let hash_ok = constant_time_eq(&computed, &stored.hash);
        (hash_ok
            && stored.metadata.tenant_id == tenant_id
            && matches!(&stored.metadata.scope, ServiceTokenScope::Service(s) if s == service_id))
        .then(|| stored.metadata.clone())
    }

    pub fn hashes_for(&self, tenant_id: TenantId, service_id: &str) -> Vec<ServiceTokenHash> {
        let guard = self.inner.read().unwrap_or_else(|e| e.into_inner());
        let mut out: Vec<_> = guard
            .of_tenant(tenant_id)
            .filter(|t| scope_covers(&t.metadata.scope, service_id))
            .map(|t| ServiceTokenHash {
                token_id: t.metadata.token_id.clone(),
                salt: t.salt,
                hash: t.hash,
            })
            .collect();
        out.sort_by(|a, b| a.token_id.cmp(&b.token_id));
        out
    }

    /// Return hashes strictly scoped to `Service(service_id)` (excluding workspace tokens).
    pub(crate) fn service_only_hashes_for(
        &self,
        tenant_id: TenantId,
        service_id: &str,
    ) -> Vec<ServiceTokenHash> {
        let guard = self.inner.read().unwrap_or_else(|e| e.into_inner());
        let mut out: Vec<_> = guard
            .of_tenant(tenant_id)
            .filter(
                |t| matches!(&t.metadata.scope, ServiceTokenScope::Service(s) if s == service_id),
            )
            .map(|t| ServiceTokenHash {
                token_id: t.metadata.token_id.clone(),
                salt: t.salt,
                hash: t.hash,
            })
            .collect();
        out.sort_by(|a, b| a.token_id.cmp(&b.token_id));
        out
    }
}

/// Format a service token in the wire shape `rvst_<token_id>.<secret_hex>`.
pub(crate) fn format_service_token(token_id: &str, secret_hex: &str) -> String {
    format!("{SERVICE_TOKEN_PREFIX}{token_id}.{secret_hex}")
}

fn scope_covers(scope: &ServiceTokenScope, service_id: &str) -> bool {
    match scope {
        ServiceTokenScope::Workspace => true,
        ServiceTokenScope::Service(s) => s == service_id,
    }
}

fn parse_service_token_id(token: &str) -> Option<&str> {
    let (id, secret) = token.strip_prefix(SERVICE_TOKEN_PREFIX)?.split_once('.')?;
    (!id.is_empty() && !secret.is_empty()).then_some(id)
}

/// `SHA-256(SERVICE_TOKEN_HASH_DOMAIN || salt || token)` over the whole presented token.
pub fn service_token_hash(salt: &[u8; 16], token: &str) -> [u8; 32] {
    let mut ctx = digest::Context::new(&digest::SHA256);
    ctx.update(SERVICE_TOKEN_HASH_DOMAIN);
    ctx.update(salt);
    ctx.update(token.as_bytes());
    let mut out = [0u8; 32];
    out.copy_from_slice(ctx.finish().as_ref());
    out
}

/// The full decision for one request to `service_id`: owner from the directory, mode from its
/// routes, token from the store. Unknown services and every error are denials.
pub fn authorize_service_request(
    directory: &IngressDirectory,
    tokens: &ServiceTokenStore,
    service_id: &str,
    presented: Option<&str>,
) -> ServiceAuthDecision {
    let service_id = service_id.trim();
    let Some((tenant_id, mode, _, is_job_owned)) = directory.service_auth_details(service_id)
    else {
        return ServiceAuthDecision::Denied("service_not_found");
    };
    if !mode.requires_token() {
        return ServiceAuthDecision::Allowed {
            tenant_id,
            token_id: None,
        };
    }
    let Some(token) = presented else {
        return ServiceAuthDecision::Denied("missing_token");
    };
    let verified = if is_job_owned {
        tokens.verify_service_only(tenant_id, service_id, token)
    } else {
        tokens.verify(tenant_id, service_id, token)
    };
    match verified {
        Some(meta) => ServiceAuthDecision::Allowed {
            tenant_id,
            token_id: Some(meta.token_id),
        },
        None => ServiceAuthDecision::Denied("invalid_token"),
    }
}

pub fn service_auth_snapshot(
    directory: &IngressDirectory,
    tokens: &ServiceTokenStore,
    service_id: &str,
) -> Option<ServiceAuthSnapshot> {
    let service_id = service_id.trim();
    let (tenant_id, auth_mode, directory_version, is_job_owned) =
        directory.service_auth_details(service_id)?;
    let token_version = tokens.version(tenant_id);
    let hashes = if is_job_owned {
        tokens.service_only_hashes_for(tenant_id, service_id)
    } else {
        tokens.hashes_for(tenant_id, service_id)
    };
    Some(ServiceAuthSnapshot {
        service_id: service_id.to_owned(),
        tenant_id,
        auth_mode,
        tokens: hashes,
        token_version,
        directory_version,
    })
}

// ============================================================================
// HTTP: `/v1/services/<id>/tokens[/<token_id>]` and `/v1/service-tokens[/<token_id>]`
// ============================================================================

pub(crate) fn dispatch_services(
    req: &HttpRequest,
    auth: AuthIdentity,
    state: &ApiState,
) -> HttpResponse {
    if let Err(resp) = require_authenticated(auth, true) {
        return resp;
    }
    let TokenTarget {
        tenant_id,
        scope,
        token_id,
        may_issue,
        owned_by_sandbox,
    } = match resolve_token_target(req, auth, state) {
        Ok(t) => t,
        Err(resp) => return resp,
    };
    match (req.method.as_str(), token_id) {
        ("POST", None) if owned_by_sandbox => route_owned_by_sandbox_error(&scope),
        ("POST", None) if !may_issue => not_found("service not found"),
        ("POST", None) => handle_issue(req, state, tenant_id, scope),
        ("GET" | "HEAD", None) => {
            let items: Vec<JsonValue> = state
                .service_tokens
                .list(tenant_id, &scope)
                .iter()
                .map(token_metadata_to_json)
                .collect();
            let mut obj = JsonObject::new();
            obj.insert("tenant_id".into(), JsonValue::from(tenant_id));
            obj.insert("tokens".into(), JsonValue::Array(items));
            HttpResponse::json(200, "OK", &JsonValue::Object(obj))
        }
        ("DELETE", Some(_)) if owned_by_sandbox => route_owned_by_sandbox_error(&scope),
        ("DELETE", Some(id)) => {
            if !state.service_tokens.revoke(tenant_id, &scope, id) {
                return not_found("service token not found");
            }
            let mut obj = JsonObject::new();
            obj.insert("revoked".into(), JsonValue::from(true));
            obj.insert("token_id".into(), JsonValue::from(id));
            HttpResponse::json(200, "OK", &JsonValue::Object(obj))
        }
        _ => HttpResponse::error(
            true,
            405,
            "Method Not Allowed",
            "method_not_allowed",
            "tokens: POST, GET; a token: DELETE",
        ),
    }
}

fn route_owned_by_sandbox_error(scope: &ServiceTokenScope) -> HttpResponse {
    let msg = match scope {
        ServiceTokenScope::Service(sid) => {
            format!("service `{sid}` is owned by a sandbox tunnel")
        }
        ServiceTokenScope::Workspace => "route is owned by a sandbox tunnel".to_owned(),
    };
    HttpResponse::error(true, 409, "Conflict", "route_owned_by_sandbox", &msg)
}

struct TokenTarget<'a> {
    tenant_id: TenantId,
    scope: ServiceTokenScope,
    token_id: Option<&'a str>,
    /// Whether `tenant_id` may mint here: it owns the service now (always true for workspace).
    may_issue: bool,
    /// True when the targeted service is owned by a sandbox tunnel and the caller is its owner
    /// or admin (so mutating token operations are refused with `409 route_owned_by_sandbox`
    /// without revealing the service to unrelated tenants).
    owned_by_sandbox: bool,
}

/// Map the path to the tenant whose tokens are addressed. A tenant always addresses its own
/// tokens, so it can list and revoke service tokens even after the service is gone; it can only
/// mint on a service it owns. An admin acts for the owner, or the `tenant_id` query.
fn resolve_token_target<'a>(
    req: &'a HttpRequest,
    auth: AuthIdentity,
    state: &ApiState,
) -> Result<TokenTarget<'a>, HttpResponse> {
    let bad_route = || HttpResponse::error(true, 404, "Not Found", "not_found", "unknown route");
    let token_id_of = |rest: Option<&'a str>| match rest {
        None => Ok(None),
        Some(id) if !id.is_empty() && !id.contains('/') => Ok(Some(id)),
        Some(_) => Err(bad_route()),
    };

    if let Some(rest) = req.path.strip_prefix("/v1/services/") {
        let (service_id, tail) = rest.split_once('/').ok_or_else(bad_route)?;
        let tail = tail.strip_prefix("tokens").ok_or_else(bad_route)?;
        let token_id = match tail {
            "" => None,
            t => token_id_of(Some(t.strip_prefix('/').ok_or_else(bad_route)?))?,
        };
        let service_id = service_id.trim();
        let details = state.ingress.service_auth_details(service_id);
        let owner = details.map(|(tid, _, _, _)| tid);
        let is_job_owned = details.is_some_and(|(_, _, _, job_owned)| job_owned);
        let tenant_id = match auth {
            AuthIdentity::Tenant(caller) => caller,
            AuthIdentity::Admin => match owner {
                Some(tid) => tid,
                None => admin_tenant(req).map_err(|_| not_found("service not found"))?,
            },
            AuthIdentity::Unauthenticated => return Err(bad_route()),
        };
        let caller_owns = owner == Some(tenant_id);
        return Ok(TokenTarget {
            tenant_id,
            scope: ServiceTokenScope::Service(service_id.to_owned()),
            token_id,
            may_issue: caller_owns,
            owned_by_sandbox: is_job_owned && caller_owns,
        });
    }

    let rest = req
        .path
        .strip_prefix("/v1/service-tokens")
        .ok_or_else(bad_route)?;
    let token_id = match rest {
        "" => None,
        t => token_id_of(Some(t.strip_prefix('/').ok_or_else(bad_route)?))?,
    };
    let tenant_id = match auth {
        AuthIdentity::Tenant(tid) => tid,
        AuthIdentity::Admin => admin_tenant(req)?,
        AuthIdentity::Unauthenticated => return Err(bad_route()),
    };
    Ok(TokenTarget {
        tenant_id,
        scope: ServiceTokenScope::Workspace,
        token_id,
        may_issue: true,
        owned_by_sandbox: false,
    })
}

fn admin_tenant(req: &HttpRequest) -> Result<TenantId, HttpResponse> {
    req.query_param("tenant_id")
        .and_then(|s| s.trim().parse::<TenantId>().ok())
        .filter(|tid| *tid != 0)
        .ok_or_else(|| bad_request("admin must pass `tenant_id`"))
}

fn handle_issue(
    req: &HttpRequest,
    state: &ApiState,
    tenant_id: TenantId,
    scope: ServiceTokenScope,
) -> HttpResponse {
    let label = if req.body.iter().all(u8::is_ascii_whitespace) {
        String::new()
    } else {
        match parse_json_body_object(req) {
            Ok(obj) => match get_non_null(&obj, "label") {
                None => String::new(),
                Some(v) => match v.as_str() {
                    Some(s) => s.to_owned(),
                    None => return bad_request("`label` must be a string"),
                },
            },
            Err(msg) => return bad_request(&msg),
        }
    };
    match state.service_tokens.issue(tenant_id, scope, &label) {
        Ok(issued) => {
            let JsonValue::Object(mut obj) = token_metadata_to_json(&issued.metadata) else {
                unreachable!("token metadata is an object");
            };
            obj.insert("token".into(), JsonValue::from(issued.token));
            HttpResponse::json(201, "Created", &JsonValue::Object(obj))
                .with_header("Cache-Control", "no-store")
        }
        Err(ServiceAuthError::InvalidInput(msg)) => bad_request(&msg),
        Err(err @ ServiceAuthError::TooManyTokens(_)) => {
            HttpResponse::error(true, 409, "Conflict", "too_many_tokens", &err.to_string())
        }
        Err(ServiceAuthError::RngFailed(msg)) => {
            HttpResponse::error(true, 500, "Internal Server Error", "rng_failed", &msg)
        }
    }
}

fn token_metadata_to_json(meta: &ServiceTokenMetadata) -> JsonValue {
    let mut obj = JsonObject::new();
    obj.insert("token_id".into(), JsonValue::from(meta.token_id.as_str()));
    obj.insert("tenant_id".into(), JsonValue::from(meta.tenant_id));
    match &meta.scope {
        ServiceTokenScope::Workspace => {
            obj.insert("scope".into(), JsonValue::from("workspace"));
        }
        ServiceTokenScope::Service(sid) => {
            obj.insert("scope".into(), JsonValue::from("service"));
            obj.insert("service_id".into(), JsonValue::from(sid.as_str()));
        }
    }
    obj.insert("label".into(), JsonValue::from(meta.label.as_str()));
    obj.insert(
        "created_at_unix_ms".into(),
        JsonValue::from(meta.created_at_unix_ms),
    );
    JsonValue::Object(obj)
}

// ============================================================================
// Internal: `GET /v1/internal/ingress/service-auth?service_id=<id>` and
// `POST /v1/internal/ingress/service-auth/verify` (admin or ingress signer token).
// ============================================================================

pub(crate) const SERVICE_AUTH_SNAPSHOT_PATH: &str = "/v1/internal/ingress/service-auth";
pub(crate) const SERVICE_AUTH_VERIFY_PATH: &str = "/v1/internal/ingress/service-auth/verify";

pub(crate) fn handle_internal_service_auth_snapshot(
    req: &HttpRequest,
    state: &ApiState,
    scope: Option<&RouterTokenScope>,
) -> HttpResponse {
    let dir_epoch = state.ingress.directory_epoch_hex();
    let Some(service_id) = req
        .query_param("service_id")
        .filter(|s| !s.trim().is_empty())
    else {
        return bad_request("missing `service_id` query parameter");
    };
    if let Some(scope) = scope
        && service_id != scope.service_id
    {
        return router_scope_forbidden(Some((state.ingress.directory_version(), &dir_epoch)));
    }
    let Some(snap) = service_auth_snapshot(&state.ingress, &state.service_tokens, service_id)
    else {
        if scope.is_some() {
            return router_scope_forbidden(Some((state.ingress.directory_version(), &dir_epoch)));
        }
        return service_not_found(state);
    };
    if let Some(scope) = scope
        && snap.tenant_id != scope.tenant_id
    {
        return router_scope_forbidden(Some((snap.directory_version, &dir_epoch)));
    }
    let tokens: Vec<JsonValue> = snap
        .tokens
        .iter()
        .map(|t| {
            let mut o = JsonObject::new();
            o.insert("token_id".into(), JsonValue::from(t.token_id.as_str()));
            o.insert("salt_hex".into(), JsonValue::from(encode_hex(&t.salt)));
            o.insert("hash_hex".into(), JsonValue::from(encode_hex(&t.hash)));
            JsonValue::Object(o)
        })
        .collect();
    let mut obj = JsonObject::new();
    obj.insert("service_id".into(), JsonValue::from(snap.service_id));
    obj.insert("tenant_id".into(), JsonValue::from(snap.tenant_id));
    obj.insert("auth_mode".into(), JsonValue::from(snap.auth_mode.as_str()));
    obj.insert(
        "auth_required".into(),
        JsonValue::from(snap.auth_mode.requires_token()),
    );
    obj.insert(
        "token_hash".into(),
        JsonValue::from("rvisor-service-token-v1"),
    );
    obj.insert("tokens".into(), JsonValue::Array(tokens));
    obj.insert("token_version".into(), JsonValue::from(snap.token_version));
    obj.insert(
        "max_age_ms".into(),
        JsonValue::from(SERVICE_AUTH_SNAPSHOT_MAX_AGE_MS),
    );
    obj.insert(
        "directory_version".into(),
        JsonValue::from(snap.directory_version),
    );
    obj.insert("directory_epoch".into(), JsonValue::from(dir_epoch));
    HttpResponse::json(200, "OK", &JsonValue::Object(obj)).with_header("Cache-Control", "no-store")
}

pub(crate) fn handle_internal_service_auth_verify(
    req: &HttpRequest,
    state: &ApiState,
) -> HttpResponse {
    if req.query.is_some() {
        return HttpResponse::error(
            true,
            400,
            "Bad Request",
            "query_not_allowed",
            "service tokens are never accepted in a URL; send them in the JSON body",
        );
    }
    let obj = match parse_json_body_object(req) {
        Ok(o) => o,
        Err(msg) => return bad_request(&msg),
    };
    let Some(service_id) = get_non_null(&obj, "service_id")
        .and_then(JsonValue::as_str)
        .filter(|s| !s.trim().is_empty())
    else {
        return bad_request("`service_id` must be a non-empty string");
    };
    let token = match get_non_null(&obj, "token") {
        None => None,
        Some(v) => match v.as_str() {
            Some(s) => Some(s),
            None => return bad_request("`token` must be a string"),
        },
    };
    let decision =
        authorize_service_request(&state.ingress, &state.service_tokens, service_id, token);
    let mut out = JsonObject::new();
    match decision {
        ServiceAuthDecision::Denied("service_not_found") => return service_not_found(state),
        ServiceAuthDecision::Allowed {
            tenant_id,
            token_id,
        } => {
            out.insert("allowed".into(), JsonValue::from(true));
            out.insert("tenant_id".into(), JsonValue::from(tenant_id));
            if let Some(id) = token_id {
                out.insert("token_id".into(), JsonValue::from(id));
            }
        }
        ServiceAuthDecision::Denied(reason) => {
            out.insert("allowed".into(), JsonValue::from(false));
            out.insert("reason".into(), JsonValue::from(reason));
        }
    }
    out.insert(
        "directory_version".into(),
        JsonValue::from(state.ingress.directory_version()),
    );
    out.insert(
        "directory_epoch".into(),
        JsonValue::from(state.ingress.directory_epoch_hex()),
    );
    HttpResponse::json(200, "OK", &JsonValue::Object(out))
}

fn service_not_found(state: &ApiState) -> HttpResponse {
    let mut obj = JsonObject::new();
    obj.insert("error".into(), JsonValue::from("service_not_found"));
    obj.insert("message".into(), JsonValue::from("service not found"));
    obj.insert(
        "directory_version".into(),
        JsonValue::from(state.ingress.directory_version()),
    );
    obj.insert(
        "directory_epoch".into(),
        JsonValue::from(state.ingress.directory_epoch_hex()),
    );
    HttpResponse::json(404, "Not Found", &JsonValue::Object(obj))
}

fn bad_request(msg: &str) -> HttpResponse {
    HttpResponse::error(true, 400, "Bad Request", "invalid_request", msg)
}

fn not_found(msg: &str) -> HttpResponse {
    HttpResponse::error(true, 404, "Not Found", "not_found", msg)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn verify_binds_tenant_scope_and_hash() {
        let store = ServiceTokenStore::new();
        let a_svc = store
            .issue(1, ServiceTokenScope::Service("web".into()), "ci")
            .unwrap();
        let a_ws = store.issue(1, ServiceTokenScope::Workspace, "").unwrap();
        assert!(store.verify(1, "web", &a_svc.token).is_some());
        assert!(store.verify(1, "api", &a_svc.token).is_none());
        assert!(store.verify(1, "api", &a_ws.token).is_some());
        assert!(store.verify(2, "web", &a_svc.token).is_none());
        assert!(store.verify(2, "web", &a_ws.token).is_none());

        let mut forged = a_svc.token.clone();
        forged.pop();
        forged.push('x');
        assert!(store.verify(1, "web", &forged).is_none());
        assert!(store.verify(1, "web", "").is_none());
        assert!(store.verify(1, "web", "rvst_.x").is_none());
        assert!(!format!("{a_svc:?}").contains(&a_svc.token));

        let v = store.version(1);
        let other = store.issue(9, ServiceTokenScope::Workspace, "").unwrap();
        assert_eq!(
            store.version(1),
            v,
            "another tenant's churn leaves tenant 1 alone"
        );
        assert!(store.revoke(
            1,
            &ServiceTokenScope::Service("web".into()),
            &a_svc.metadata.token_id
        ));
        assert!(store.version(1) > v);
        assert!(store.revoke(9, &ServiceTokenScope::Workspace, &other.metadata.token_id));
        assert_eq!(store.version(9), 0);
        assert!(store.verify(1, "web", &a_svc.token).is_none());
        assert!(!store.revoke(
            1,
            &ServiceTokenScope::Service("web".into()),
            &a_svc.metadata.token_id
        ));
        assert!(!store.revoke(2, &ServiceTokenScope::Workspace, &a_ws.metadata.token_id));
        assert!(store.verify(1, "web", &a_ws.token).is_some());
    }

    #[test]
    fn per_tenant_cap_is_enforced_and_freed_by_revoke() {
        let store = ServiceTokenStore::new();
        let mut last = None;
        for _ in 0..MAX_SERVICE_TOKENS_PER_TENANT {
            last = Some(store.issue(7, ServiceTokenScope::Workspace, "").unwrap());
        }
        assert_eq!(
            store.issue(7, ServiceTokenScope::Workspace, ""),
            Err(ServiceAuthError::TooManyTokens(7))
        );
        assert!(store.issue(8, ServiceTokenScope::Workspace, "").is_ok());
        let last = last.unwrap();
        assert!(store.revoke(7, &ServiceTokenScope::Workspace, &last.metadata.token_id));
        let refilled = store.issue(7, ServiceTokenScope::Workspace, "").unwrap();

        // Derived tokens neither need room under the limit nor take any.
        let derived = format_service_token("tn_a_1", &"ab".repeat(32));
        store
            .set_derived_service_token(7, "tunnel-a", "tn_a_1", &derived, "tunnel")
            .unwrap();
        assert!(store.verify(7, "tunnel-a", &derived).is_some());
        assert!(store.revoke(
            7,
            &ServiceTokenScope::Workspace,
            &refilled.metadata.token_id
        ));
        assert!(store.issue(7, ServiceTokenScope::Workspace, "").is_ok());
        assert_eq!(
            store.issue(7, ServiceTokenScope::Workspace, ""),
            Err(ServiceAuthError::TooManyTokens(7))
        );
        assert_eq!(store.revoke_service(7, "tunnel-a"), 1);
        assert_eq!(
            store.issue(7, ServiceTokenScope::Workspace, ""),
            Err(ServiceAuthError::TooManyTokens(7))
        );
    }

    #[test]
    fn snapshot_hash_matches_store_and_default_mode_follows_constant() {
        assert_eq!(
            ServiceAuthMode::default().requires_token(),
            DEFAULT_SERVICE_AUTH_REQUIRED
        );
        let store = ServiceTokenStore::new();
        let t = store
            .issue(3, ServiceTokenScope::Service("s".into()), "")
            .unwrap();
        let snap = ServiceAuthSnapshot {
            service_id: "s".into(),
            tenant_id: 3,
            auth_mode: ServiceAuthMode::BearerToken,
            tokens: store.hashes_for(3, "s"),
            token_version: store.version(3),
            directory_version: 1,
        };
        assert!(snap.verify(Some(&t.token)));
        assert!(!snap.verify(None));
        assert!(!snap.verify(Some("rvst_00.00")));
        assert!(store.hashes_for(4, "s").is_empty());
    }
}
