use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use http::header::{self, HeaderName, HeaderValue};
use http::{Request, Response, StatusCode, Uri, Version};
use hyper::body::Incoming;
use rvisor_protocol::ProjectId;

use crate::proxy_tier::{
    BalancingPolicy, ClientIpForwardingConfig, HashKeySource, IngressDirectory,
    IngressResolveError, RequestContext, ResolvedService, ServicePool, inject_client_ip_headers,
};
use crate::service_domains::{extract_host_without_port, normalize_dns_hostname};

use super::config::ServiceRouterConfig;
use super::dispatch::ConnMeta;
use super::tracking::RouterBody;

pub(super) fn check_request_domain(
    hosts: &dyn IngressDirectory,
    config: &ServiceRouterConfig,
    req: &Request<Incoming>,
    meta: &ConnMeta,
) -> Result<ResolvedService, IngressResolveError> {
    if req.headers().get_all(header::HOST).iter().count() > 1 {
        return Err(IngressResolveError::NotFound);
    }
    let host_hdr = req
        .headers()
        .get(header::HOST)
        .and_then(|v| v.to_str().ok())
        .and_then(extract_host_without_port);
    let uri_host = req.uri().authority().map(|a| a.host());

    if let (Some(h), Some(u)) = (host_hdr, uri_host)
        && !h
            .trim_end_matches('.')
            .eq_ignore_ascii_case(u.trim_end_matches('.'))
    {
        return Err(IngressResolveError::NotFound);
    }

    let effective = host_hdr
        .or(uri_host)
        .or_else(|| {
            meta.authority
                .as_deref()
                .and_then(extract_host_without_port)
        })
        .ok_or(IngressResolveError::NotFound)?;

    // Only a valid DNS name of at most 253 bytes is worth a directory lookup.
    let host = normalize_dns_hostname(effective).map_err(|_| IngressResolveError::NotFound)?;
    resolve_service_host(hosts, &config.service_id, config.tenant_id, &host)
}

/// Resolve `host` and require it to be `service_id`'s, owned by `tenant_id`. A cache miss on
/// a directory that does I/O runs off the reactor via `block_in_place`.
pub(super) fn resolve_service_host(
    hosts: &dyn IngressDirectory,
    service_id: &str,
    tenant_id: ProjectId,
    host: &str,
) -> Result<ResolvedService, IngressResolveError> {
    let resolved = match hosts.resolve_hostname_cached(host) {
        Some(hit) => hit,
        None => match tokio::runtime::Handle::try_current() {
            Ok(h) if h.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread => {
                tokio::task::block_in_place(|| hosts.resolve_hostname(host))
            }
            _ => hosts.resolve_hostname(host),
        },
    }?;
    if resolved.service_id != service_id || resolved.tenant_id != tenant_id {
        return Err(IngressResolveError::NotFound);
    }
    Ok(resolved)
}

/// Hosts the directory last said are this router's service; they refresh from their own budget.
pub(super) const MAX_KNOWN_HOSTS: usize = 64;

/// The longest a request waits on another request's lookup for the same host.
const HOST_LOOKUP_WAIT: Duration = Duration::from_secs(1);

/// Initial per-host cooldown after a known host's directory lookup returns `Unavailable`.
const KNOWN_HOST_BACKOFF_BASE: Duration = Duration::from_millis(100);

/// Maximum per-host cooldown after repeated `Unavailable` lookups for a known host.
const KNOWN_HOST_BACKOFF_MAX: Duration = Duration::from_secs(5);

pub(super) type Resolution = Result<ResolvedService, IngressResolveError>;

#[derive(Clone, Copy, Debug, Default)]
pub(super) struct KnownHostState {
    pub(super) consecutive_failures: u32,
    pub(super) retry_after: Option<Instant>,
}

fn normalize_known_host(raw: &str) -> Option<String> {
    let host = extract_host_without_port(raw)?;
    normalize_dns_hostname(host).ok()
}

pub(super) fn failure_backoff(
    base: Duration,
    max: Duration,
    consecutive_failures: u32,
) -> Duration {
    if base.is_zero() || max.is_zero() || consecutive_failures == 0 {
        return Duration::ZERO;
    }
    let shift = consecutive_failures.saturating_sub(1).min(31);
    base.saturating_mul(1u32 << shift).min(max)
}

enum LookupBudget<'a> {
    BackedOff,
    Budget(&'a TokenBucket),
}

pub(super) struct TokenBucket {
    per_sec: f64,
    state: Mutex<(f64, Instant)>,
}

impl TokenBucket {
    pub(super) fn new(per_sec: u32) -> Self {
        let per_sec = f64::from(per_sec);
        Self {
            per_sec,
            state: Mutex::new((per_sec, Instant::now())),
        }
    }

    fn refilled(&self) -> std::sync::MutexGuard<'_, (f64, Instant)> {
        let mut b = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let now = Instant::now();
        let refill = now.saturating_duration_since(b.1).as_secs_f64() * self.per_sec;
        b.0 = (b.0 + refill).min(self.per_sec);
        b.1 = now;
        b
    }

    fn has_token(&self) -> bool {
        self.refilled().0 >= 1.0
    }

    pub(super) fn take(&self) -> bool {
        let mut b = self.refilled();
        if b.0 >= 1.0 {
            b.0 -= 1.0;
            true
        } else {
            false
        }
    }
}

#[derive(Default)]
pub(super) struct HostLookup {
    result: Mutex<Option<Resolution>>,
    done: Condvar,
}

/// The router's view of its host directory: cache hits pass straight through; a miss joins
/// the lookup already running for that host and shares its result, or starts one if the
/// budget allows. Hosts that resolved to this service (or were seeded at startup, at most
/// [`MAX_KNOWN_HOSTS`]) draw on their own budget, so junk hosts cannot starve them; any
/// rejecting answer drops them, and repeated `Unavailable` lookups back off per host so one
/// failing known host cannot exhaust `known_budget` for other known hosts.
pub(super) struct GatedHosts {
    inner: Arc<dyn IngressDirectory>,
    service_id: String,
    tenant_id: ProjectId,
    pub(super) in_flight: Mutex<HashMap<String, Arc<HostLookup>>>,
    pub(super) known: Mutex<HashMap<String, KnownHostState>>,
    known_budget: TokenBucket,
    pub(super) other_budget: TokenBucket,
    pub(super) wait: Duration,
    pub(super) backoff_base: Duration,
    pub(super) backoff_max: Duration,
}

impl GatedHosts {
    pub(super) fn new(
        inner: Arc<dyn IngressDirectory>,
        per_sec: u32,
        service_id: String,
        tenant_id: ProjectId,
        seeded_hosts: &[String],
    ) -> Self {
        let mut known = HashMap::new();
        for raw in seeded_hosts {
            if known.len() >= MAX_KNOWN_HOSTS {
                break;
            }
            if let Some(host) = normalize_known_host(raw) {
                known.entry(host).or_insert_with(KnownHostState::default);
            }
        }
        Self {
            inner,
            service_id,
            tenant_id,
            in_flight: Mutex::new(HashMap::new()),
            known: Mutex::new(known),
            known_budget: TokenBucket::new(per_sec),
            other_budget: TokenBucket::new(per_sec),
            wait: HOST_LOOKUP_WAIT,
            backoff_base: KNOWN_HOST_BACKOFF_BASE,
            backoff_max: KNOWN_HOST_BACKOFF_MAX,
        }
    }

    fn lookup_budget(&self, hostname: &str, now: Instant) -> LookupBudget<'_> {
        let known = self.known.lock().unwrap_or_else(|e| e.into_inner());
        match known.get(hostname) {
            Some(state) => {
                if state.retry_after.is_some_and(|until| now < until) {
                    LookupBudget::BackedOff
                } else {
                    LookupBudget::Budget(&self.known_budget)
                }
            }
            None => LookupBudget::Budget(&self.other_budget),
        }
    }

    fn note(&self, hostname: &str, result: &Resolution, now: Instant) {
        let mut known = self.known.lock().unwrap_or_else(|e| e.into_inner());
        match result {
            Ok(r) if r.service_id == self.service_id && r.tenant_id == self.tenant_id => {
                if let Some(state) = known.get_mut(hostname) {
                    *state = KnownHostState::default();
                } else if known.len() < MAX_KNOWN_HOSTS {
                    known.insert(hostname.to_owned(), KnownHostState::default());
                }
            }
            Err(IngressResolveError::Unavailable) => {
                if let Some(state) = known.get_mut(hostname) {
                    state.consecutive_failures = state.consecutive_failures.saturating_add(1);
                    let delay = failure_backoff(
                        self.backoff_base,
                        self.backoff_max,
                        state.consecutive_failures,
                    );
                    state.retry_after = (!delay.is_zero()).then(|| now + delay);
                }
            }
            _ => {
                known.remove(hostname);
            }
        }
    }
}

/// Publishes the leader's result to its waiters, `Unavailable` if it unwinds without one.
struct LookupLeader<'a> {
    gate: &'a GatedHosts,
    host: &'a str,
    lookup: Arc<HostLookup>,
}

impl LookupLeader<'_> {
    fn finish(&self, result: &Resolution) {
        *self.lookup.result.lock().unwrap_or_else(|e| e.into_inner()) = Some(result.clone());
    }
}

impl Drop for LookupLeader<'_> {
    fn drop(&mut self) {
        self.gate
            .in_flight
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(self.host);
        self.lookup
            .result
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get_or_insert(Err(IngressResolveError::Unavailable));
        self.lookup.done.notify_all();
    }
}

impl IngressDirectory for GatedHosts {
    fn resolve_hostname(&self, hostname: &str) -> Resolution {
        let leader = {
            let mut in_flight = self.in_flight.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(lookup) = in_flight.get(hostname).cloned() {
                drop(in_flight);
                let result = lookup.result.lock().unwrap_or_else(|e| e.into_inner());
                let (result, _) = lookup
                    .done
                    .wait_timeout_while(result, self.wait, |r| r.is_none())
                    .unwrap_or_else(|e| e.into_inner());
                return result
                    .clone()
                    .unwrap_or(Err(IngressResolveError::Unavailable));
            }
            if let Some(hit) = self.inner.resolve_hostname_cached(hostname) {
                return hit;
            }
            match self.lookup_budget(hostname, Instant::now()) {
                LookupBudget::BackedOff => return Err(IngressResolveError::Unavailable),
                LookupBudget::Budget(bucket) => {
                    if !bucket.take() {
                        return Err(IngressResolveError::Unavailable);
                    }
                }
            }
            let lookup = Arc::new(HostLookup::default());
            in_flight.insert(hostname.to_owned(), Arc::clone(&lookup));
            LookupLeader {
                gate: self,
                host: hostname,
                lookup,
            }
        };
        let result = self.inner.resolve_hostname(hostname);
        self.note(hostname, &result, Instant::now());
        leader.finish(&result);
        result
    }

    fn get_service_pool(&self, service_id: &str) -> Option<Arc<ServicePool>> {
        self.inner.get_service_pool(service_id)
    }

    /// A cache hit, a per-host failure backoff, or a refusal over budget needs no lookup.
    fn resolve_hostname_cached(&self, hostname: &str) -> Option<Resolution> {
        if let Some(hit) = self.inner.resolve_hostname_cached(hostname) {
            return Some(hit);
        }
        let in_flight = self.in_flight.lock().unwrap_or_else(|e| e.into_inner());
        if in_flight.contains_key(hostname) {
            return None;
        }
        let can_lookup = match self.lookup_budget(hostname, Instant::now()) {
            LookupBudget::BackedOff => false,
            LookupBudget::Budget(bucket) => bucket.has_token(),
        };
        (!can_lookup).then_some(Err(IngressResolveError::Unavailable))
    }
}

/// The credential of a single `Authorization: Bearer <token>` header (RFC 6750, scheme
/// case-insensitive). Repeated `Authorization` headers yield nothing.
pub(super) fn bearer_credential(headers: &http::HeaderMap) -> Option<&[u8]> {
    let mut all = headers.get_all(header::AUTHORIZATION).iter();
    let raw = all.next()?;
    if all.next().is_some() {
        return None;
    }
    let bytes = raw.as_bytes();
    if bytes.len() <= 7 || !bytes[..6].eq_ignore_ascii_case(b"bearer") || bytes[6] != b' ' {
        return None;
    }
    let candidate = trim_ascii_whitespace(&bytes[7..]);
    (!candidate.is_empty()).then_some(candidate)
}

fn trim_ascii_whitespace(mut bytes: &[u8]) -> &[u8] {
    while let Some((&first, rest)) = bytes.split_first() {
        if first.is_ascii_whitespace() {
            bytes = rest;
        } else {
            break;
        }
    }
    while let Some((&last, rest)) = bytes.split_last() {
        if last.is_ascii_whitespace() {
            bytes = rest;
        } else {
            break;
        }
    }
    bytes
}

pub(super) fn build_request_context(
    pool: &ServicePool,
    client_addr: SocketAddr,
    headers: &http::HeaderMap,
) -> RequestContext {
    let mut ctx = RequestContext::from_client_addr(client_addr);
    if let BalancingPolicy::BoundedConsistentHash { key_source, .. } = pool.policy() {
        match key_source {
            HashKeySource::ClientAddr => {}
            HashKeySource::Header(ref target_name) => {
                for val in headers.get_all(target_name.as_str()) {
                    if let Ok(s) = val.to_str() {
                        ctx.headers.push((target_name.clone(), s.to_owned()));
                    }
                }
            }
            HashKeySource::Cookie(_) => {
                for val in headers.get_all(header::COOKIE) {
                    if let Ok(s) = val.to_str() {
                        ctx.headers.push(("cookie".to_owned(), s.to_owned()));
                    }
                }
            }
        }
    }
    ctx
}

pub(super) fn estimate_request_head_bytes(req: &Request<Incoming>) -> usize {
    let mut total = req.method().as_str().len() + req.uri().to_string().len() + 16;
    for (k, v) in req.headers() {
        total += k.as_str().len() + v.len() + 4;
    }
    total
}

pub(super) fn is_websocket_upgrade(req: &Request<Incoming>) -> bool {
    if req.version() != Version::HTTP_11 {
        return false;
    }
    let has_ws_upgrade = req
        .headers()
        .get_all(header::UPGRADE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .any(|s| {
            s.split(',')
                .any(|tok| tok.trim().eq_ignore_ascii_case("websocket"))
        });
    if !has_ws_upgrade {
        return false;
    }
    req.headers()
        .get_all(header::CONNECTION)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .any(|s| {
            s.split(',')
                .any(|tok| tok.trim().eq_ignore_ascii_case("upgrade"))
        })
}

pub(super) fn build_upstream_request(
    req: Request<Incoming>,
    meta: &ConnMeta,
    fwd_cfg: &ClientIpForwardingConfig,
    target_h2: bool,
    is_ws_upgrade: bool,
    replica_addr: SocketAddr,
) -> Request<Incoming> {
    let (mut parts, body) = req.into_parts();

    // Determine effective host / authority before rewriting headers.
    let host_from_header = parts
        .headers
        .get(header::HOST)
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned);
    let host_from_uri = parts.uri.authority().map(|a| a.as_str().to_owned());
    let effective_host = host_from_header
        .or(host_from_uri)
        .or_else(|| meta.authority.clone());

    let path_and_query = parts
        .uri
        .path_and_query()
        .map(|pq| pq.as_str())
        .unwrap_or("/");

    if target_h2 {
        parts.version = Version::HTTP_2;
        let auth_str = effective_host
            .clone()
            .unwrap_or_else(|| replica_addr.to_string());
        if let Ok(uri) = Uri::builder()
            .scheme("http")
            .authority(auth_str.as_str())
            .path_and_query(path_and_query)
            .build()
        {
            parts.uri = uri;
        }
        // RFC 9110 §7.6.1 & RFC 9113 §8.2.2: strip HTTP/1.1 connection-specific headers
        // (including all custom header names nominated in `Connection:`) when forwarding over H2.
        strip_connection_listed_headers(&mut parts.headers);
        parts.headers.remove(header::CONNECTION);
        parts.headers.remove(header::UPGRADE);
        parts.headers.remove(header::TRANSFER_ENCODING);
        parts.headers.remove(HeaderName::from_static("keep-alive"));
        parts
            .headers
            .remove(HeaderName::from_static("proxy-connection"));
        // Remove Host because HTTP/2 carries :authority via URI (avoid mismatched duplicate).
        parts.headers.remove(header::HOST);
        // Preserve `te: trailers` for gRPC; drop any other TE values disallowed in HTTP/2.
        let keep_te_trailers = parts
            .headers
            .get_all(header::TE)
            .iter()
            .filter_map(|v| v.to_str().ok())
            .any(|s| s.trim().eq_ignore_ascii_case("trailers"));
        parts.headers.remove(header::TE);
        if keep_te_trailers {
            parts
                .headers
                .insert(header::TE, HeaderValue::from_static("trailers"));
        }
    } else {
        parts.version = Version::HTTP_11;
        if let Ok(uri) = path_and_query.parse::<Uri>() {
            parts.uri = uri;
        }
        strip_h1_hop_by_hop_request_headers(&mut parts.headers, is_ws_upgrade);
        if !parts.headers.contains_key(header::HOST) {
            let host_str = effective_host
                .clone()
                .unwrap_or_else(|| replica_addr.to_string());
            if let Ok(hv) = HeaderValue::from_str(&host_str) {
                parts.headers.insert(header::HOST, hv);
            }
        }
    }

    // Reuse `proxy_tier::inject_client_ip_headers` for anti-spoofing XFF + RFC 7239 Forwarded!
    apply_client_ip_headers(
        &mut parts.headers,
        meta.client_addr.ip(),
        meta.proto,
        effective_host.as_deref(),
        fwd_cfg,
    );

    Request::from_parts(parts, body)
}

fn apply_client_ip_headers(
    headers: &mut http::HeaderMap,
    client_ip: IpAddr,
    proto: &str,
    host: Option<&str>,
    fwd_cfg: &ClientIpForwardingConfig,
) {
    let mut existing: Vec<(String, String)> = Vec::new();
    if fwd_cfg.trust_existing_xff {
        for v in headers.get_all("x-forwarded-for") {
            if let Ok(s) = v.to_str() {
                existing.push(("X-Forwarded-For".to_owned(), s.to_owned()));
            }
        }
        for v in headers.get_all(header::FORWARDED) {
            if let Ok(s) = v.to_str() {
                existing.push(("Forwarded".to_owned(), s.to_owned()));
            }
        }
    }
    headers.remove("x-forwarded-for");
    headers.remove(header::FORWARDED);

    let injected = inject_client_ip_headers(&existing, client_ip, proto, host, fwd_cfg);
    for (k, v) in injected {
        if let (Ok(hn), Ok(hv)) = (
            HeaderName::from_bytes(k.as_bytes()),
            HeaderValue::from_str(&v),
        ) {
            headers.insert(hn, hv);
        }
    }
}

/// RFC 9110 §7.6.1: remove all custom header names nominated in `Connection:` header(s).
pub(super) fn strip_connection_listed_headers(headers: &mut http::HeaderMap) {
    let mut to_remove: Vec<HeaderName> = Vec::new();
    for val in headers.get_all(header::CONNECTION) {
        if let Ok(s) = val.to_str() {
            for token in s.split(',') {
                let trimmed = token.trim();
                if trimmed.is_empty() {
                    continue;
                }
                if let Ok(hn) = HeaderName::from_bytes(trimmed.as_bytes()) {
                    to_remove.push(hn);
                }
            }
        }
    }
    for hn in to_remove {
        headers.remove(hn);
    }
}

/// Strip HTTP/1.1 hop-by-hop request headers per RFC 9110 §7.6.1.
///
/// For non-WebSocket HTTP/1.1 requests this also strips `Upgrade` (preventing `Upgrade: h2c`
/// smuggling onto pooled keep-alive backend connections) and every custom header nominated in
/// `Connection:`.
pub(super) fn strip_h1_hop_by_hop_request_headers(
    headers: &mut http::HeaderMap,
    is_ws_upgrade: bool,
) {
    if !is_ws_upgrade {
        strip_connection_listed_headers(headers);
        headers.remove(header::CONNECTION);
        headers.remove(header::UPGRADE);
        headers.remove(HeaderName::from_static("keep-alive"));
        headers.remove(HeaderName::from_static("proxy-connection"));
    }
}

pub(super) fn strip_h1_hop_by_hop_response_headers(headers: &mut http::HeaderMap) {
    strip_connection_listed_headers(headers);
    headers.remove(header::CONNECTION);
    headers.remove(header::TRANSFER_ENCODING);
    headers.remove(header::UPGRADE);
    headers.remove(HeaderName::from_static("keep-alive"));
    headers.remove(HeaderName::from_static("proxy-connection"));
}

pub(super) fn build_401_response() -> Response<RouterBody> {
    let mut resp = Response::new(RouterBody::from_static(b"unauthorized"));
    *resp.status_mut() = StatusCode::UNAUTHORIZED;
    resp.headers_mut()
        .insert(header::WWW_AUTHENTICATE, HeaderValue::from_static("Bearer"));
    resp.headers_mut()
        .insert(header::CONTENT_TYPE, HeaderValue::from_static("text/plain"));
    resp
}

pub(super) fn build_error_response(
    status: StatusCode,
    retry_after_secs: Option<u64>,
    body: &'static str,
) -> Response<RouterBody> {
    let mut resp = Response::new(RouterBody::from_static(body.as_bytes()));
    *resp.status_mut() = status;
    resp.headers_mut()
        .insert(header::CONTENT_TYPE, HeaderValue::from_static("text/plain"));
    if let Some(secs) = retry_after_secs
        && let Ok(hv) = HeaderValue::from_str(&secs.to_string())
    {
        resp.headers_mut().insert(header::RETRY_AFTER, hv);
    }
    resp
}
