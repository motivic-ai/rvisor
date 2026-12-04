use std::collections::HashMap;
use std::fmt;
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

use tokio::sync::watch;

use super::async_util::{Either, race_biased};
use super::http_helpers::bearer_credential;

/// Whether a router started WITHOUT the API requires a bearer token by default (Issue #210).
///
/// Governs [`ServiceAuthConfig::default_for_service`], [`ServiceAuthConfig::for_service`],
/// [`super::ServiceRouterConfig::with_default_service_auth`] and the standalone `service-router` CLI.
/// An API-fed router ([`ServiceAuthConfig::HashedTokens`]) never reads it: it takes
/// `auth_required` from the API, which owns the default for every declared server.
pub const DEFAULT_SERVICE_AUTH_REQUIRED: bool = true;

/// Domain prefix of a service token hash: `SHA-256(prefix || salt || token)` (issue 278).
pub const SERVICE_TOKEN_HASH_DOMAIN: &[u8] = b"rvisor-service-token-v1\0";

/// Every API-issued service token reads `rvst_<token_id>.<secret>`.
pub const SERVICE_TOKEN_PREFIX: &[u8] = b"rvst_";

#[derive(Clone, Default)]
pub enum ServiceAuthConfig {
    /// No authentication required.
    #[default]
    Public,
    /// Require `Authorization: Bearer <token>` matching one of the configured secret tokens
    /// via constant-time comparison (`crate::crypto::ct_eq`).
    /// An empty token list fails closed (`401 Unauthorized` for every request).
    BearerTokens(Vec<Vec<u8>>),
    /// The API's hashed tokens and `auth_required`, swapped live by
    /// [`crate::api_client::ServiceAuthFeed`]. Denies everything until the first snapshot
    /// lands and once the current one is older than its `max_age`.
    HashedTokens(Arc<HashedServiceAuth>),
}

impl ServiceAuthConfig {
    /// Build the default authentication policy for a service according to
    /// [`DEFAULT_SERVICE_AUTH_REQUIRED`].
    ///
    /// - When [`DEFAULT_SERVICE_AUTH_REQUIRED`] is `true`, returns
    ///   [`ServiceAuthConfig::BearerTokens`]. If `tokens` is empty, every request fails
    ///   closed with `401 Unauthorized` before touching the pool or waking from zero.
    /// - When [`DEFAULT_SERVICE_AUTH_REQUIRED`] is `false`, returns
    ///   [`ServiceAuthConfig::Public`].
    pub fn default_for_service(tokens: Vec<Vec<u8>>) -> Self {
        Self::for_service(None, tokens)
    }

    /// Build the authentication policy for a service with an optional explicit override:
    /// - `None`: defer to [`DEFAULT_SERVICE_AUTH_REQUIRED`].
    /// - `Some(true)`: require bearer-token authentication (`BearerTokens(tokens)`).
    /// - `Some(false)`: allow unauthenticated public traffic (`Public`).
    pub fn for_service(auth_override: Option<bool>, tokens: Vec<Vec<u8>>) -> Self {
        let required = auth_override.unwrap_or(DEFAULT_SERVICE_AUTH_REQUIRED);
        if required {
            Self::BearerTokens(tokens)
        } else {
            Self::Public
        }
    }

    /// `false` only for [`Self::Public`]; the other modes may refuse a request.
    pub fn requires_auth(&self) -> bool {
        !matches!(self, Self::Public)
    }

    /// The check a request passes before it may touch the pool or wake a replica.
    pub fn allows(&self, headers: &http::HeaderMap) -> bool {
        match self {
            Self::Public => true,
            Self::BearerTokens(tokens) => {
                let Some(candidate) = bearer_credential(headers) else {
                    return false;
                };
                let mut matched = false;
                for expected in tokens {
                    if crate::crypto::ct_eq(candidate, expected) {
                        matched = true;
                    }
                }
                matched
            }
            Self::HashedTokens(auth) => auth.allows(bearer_credential(headers), Instant::now()),
        }
    }
}

impl fmt::Debug for ServiceAuthConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Public => write!(f, "Public"),
            Self::BearerTokens(tokens) => {
                write!(f, "BearerTokens([REDACTED; {} token(s)])", tokens.len())
            }
            Self::HashedTokens(_) => write!(f, "HashedTokens"),
        }
    }
}

/// One service token as the API publishes it: an id, a salt and a hash, never the token.
#[derive(Clone, Eq, PartialEq)]
pub struct HashedServiceToken {
    pub token_id: String,
    pub salt: [u8; 16],
    pub hash: [u8; 32],
}

impl fmt::Debug for HashedServiceToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HashedServiceToken")
            .field("token_id", &self.token_id)
            .finish_non_exhaustive()
    }
}

/// The API's auth answer for one service, valid for `max_age` after `fetched_at`.
#[derive(Clone, Debug)]
pub struct ServiceAuthSnapshot {
    pub auth_required: bool,
    pub tokens: Vec<HashedServiceToken>,
    /// When the fetch that produced this snapshot started, on this process's monotonic clock.
    pub fetched_at: Instant,
    pub max_age: Duration,
}

struct InstalledSnapshot {
    auth_required: bool,
    tokens: HashMap<String, ([u8; 16], [u8; 32])>,
    deny_after: Instant,
}

/// Live, swappable state behind [`ServiceAuthConfig::HashedTokens`]. Starts empty: deny all.
pub struct HashedServiceAuth {
    current: RwLock<Option<InstalledSnapshot>>,
    version: watch::Sender<u64>,
}

impl Default for HashedServiceAuth {
    fn default() -> Self {
        Self::new()
    }
}

impl fmt::Debug for HashedServiceAuth {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let guard = self.current.read().unwrap_or_else(|e| e.into_inner());
        f.debug_struct("HashedServiceAuth")
            .field("installed", &guard.is_some())
            .field("tokens", &guard.as_ref().map_or(0, |s| s.tokens.len()))
            .finish()
    }
}

impl HashedServiceAuth {
    pub fn new() -> Self {
        let (version, _) = watch::channel(0u64);
        Self {
            current: RwLock::new(None),
            version,
        }
    }

    /// Replace the current snapshot and notify any active WebSocket watchers.
    pub fn install(&self, snapshot: ServiceAuthSnapshot) {
        let installed = InstalledSnapshot {
            auth_required: snapshot.auth_required,
            tokens: snapshot
                .tokens
                .into_iter()
                .map(|t| (t.token_id, (t.salt, t.hash)))
                .collect(),
            deny_after: snapshot.fetched_at + snapshot.max_age,
        };
        *self.current.write().unwrap_or_else(|e| e.into_inner()) = Some(installed);
        self.version.send_modify(|v| *v = v.wrapping_add(1));
    }

    /// Drop the current snapshot: every request is denied until the next [`Self::install`].
    pub fn clear(&self) {
        *self.current.write().unwrap_or_else(|e| e.into_inner()) = None;
        self.version.send_modify(|v| *v = v.wrapping_add(1));
    }

    /// Issue 278: accept iff a fresh snapshot says the service is public, or `bearer` is
    /// `rvst_<token_id>.<secret>` and `SHA-256(domain || salt || bearer)` equals that id's hash.
    pub fn allows(&self, bearer: Option<&[u8]>, now: Instant) -> bool {
        let guard = self.current.read().unwrap_or_else(|e| e.into_inner());
        let Some(snap) = guard.as_ref() else {
            return false;
        };
        if now >= snap.deny_after {
            return false;
        }
        if !snap.auth_required {
            return true;
        }
        verify_bearer_against_snapshot(snap, bearer).is_some()
    }

    /// Authenticate a request and return a non-secret authorization witness for long-lived
    /// connections (WebSockets): `Some(None)` if admitted because `auth_required == false`,
    /// `Some(Some((token_id, hash)))` if admitted via a matching token, or `None` if denied.
    pub fn authenticate(
        &self,
        bearer: Option<&[u8]>,
        now: Instant,
    ) -> Option<Option<(String, [u8; 32])>> {
        let guard = self.current.read().unwrap_or_else(|e| e.into_inner());
        let snap = guard.as_ref()?;
        if now >= snap.deny_after {
            return None;
        }
        if !snap.auth_required {
            return Some(None);
        }
        let (token_id, hash) = verify_bearer_against_snapshot(snap, bearer)?;
        Some(Some((token_id.to_owned(), hash)))
    }

    /// Check whether a non-secret authorization witness captured at connection admission is
    /// still authorized at `now`. Returns `Some(deny_after)` if still valid, or `None` if
    /// the token was revoked, `auth_required` flipped to `true` for a `None` witness, or
    /// the snapshot is missing or expired.
    pub fn witness_valid_until(
        &self,
        witness: &Option<(String, [u8; 32])>,
        now: Instant,
    ) -> Option<Instant> {
        let guard = self.current.read().unwrap_or_else(|e| e.into_inner());
        let snap = guard.as_ref()?;
        if now >= snap.deny_after {
            return None;
        }
        if !snap.auth_required {
            return Some(snap.deny_after);
        }
        let (token_id, expected_hash) = witness.as_ref()?;
        let (_, current_hash) = snap.tokens.get(token_id)?;
        if crate::crypto::ct_eq(current_hash, expected_hash) {
            Some(snap.deny_after)
        } else {
            None
        }
    }

    /// Wait until `witness` is no longer authorized — waking immediately when a new snapshot
    /// revokes the token, flips `auth_required` to `true` for an unauthenticated witness, or
    /// clears the snapshot, or when `deny_after` elapses without a refresh.
    pub async fn wait_until_revoked(&self, witness: Option<(String, [u8; 32])>) {
        let mut rx = self.version.subscribe();
        loop {
            // Mark the current version as seen BEFORE reading `self.current` so any
            // `install`/`clear` racing with `witness_valid_until` wakes `rx.changed()`.
            let _ = *rx.borrow_and_update();
            let Some(deny_after) = self.witness_valid_until(&witness, Instant::now()) else {
                return;
            };
            let deadline = tokio::time::Instant::from_std(deny_after);
            match race_biased(rx.changed(), tokio::time::sleep_until(deadline)).await {
                Either::Left(Ok(())) => {
                    // Snapshot updated; re-evaluate witness on the next iteration.
                }
                Either::Left(Err(_)) => {
                    // Sender dropped; fail closed.
                    return;
                }
                Either::Right(()) => {
                    // `deny_after` elapsed; loop to re-check in case a refresh raced.
                }
            }
        }
    }
}

fn verify_bearer_against_snapshot<'a>(
    snap: &InstalledSnapshot,
    bearer: Option<&'a [u8]>,
) -> Option<(&'a str, [u8; 32])> {
    let token = bearer?;
    let token_id = parse_service_token_id(token)?;
    let (salt, expected) = snap.tokens.get(token_id)?;
    let computed = service_token_hash(salt, token);
    if crate::crypto::ct_eq(&computed, expected) {
        Some((token_id, *expected))
    } else {
        None
    }
}

/// The `<token_id>` of `rvst_<token_id>.<secret>`, both parts non-empty.
fn parse_service_token_id(token: &[u8]) -> Option<&str> {
    let rest = token.strip_prefix(SERVICE_TOKEN_PREFIX)?;
    let dot = rest.iter().position(|&b| b == b'.')?;
    let (id, secret) = (&rest[..dot], &rest[dot + 1..]);
    if id.is_empty() || secret.is_empty() {
        return None;
    }
    std::str::from_utf8(id).ok()
}

/// `SHA-256(SERVICE_TOKEN_HASH_DOMAIN || salt || token)` over the whole presented token.
pub fn service_token_hash(salt: &[u8; 16], token: &[u8]) -> [u8; 32] {
    let mut ctx = ring::digest::Context::new(&ring::digest::SHA256);
    ctx.update(SERVICE_TOKEN_HASH_DOMAIN);
    ctx.update(salt);
    ctx.update(token);
    let mut out = [0u8; 32];
    out.copy_from_slice(ctx.finish().as_ref());
    out
}
