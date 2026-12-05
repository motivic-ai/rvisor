use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, RwLock};

use http::header::HeaderName;
use http::{HeaderMap, Uri};
use rvisor_protocol::ProjectId;

use crate::proxy_tier::ServicePool;

/// Live source of per-service [`VariantRoutingConfig`] reconciled from an ingress directory
/// (e.g. [`crate::api_client::ApiIngressDirectory`]).
pub trait VariantRoutingSource: Send + Sync {
    /// Monotonic generation counter bumped whenever any service's variant routing config
    /// changes or is cleared. Used by [`super::ServiceRouter`] for a lock-free fast path
    /// on steady-state requests.
    fn variant_routing_gen(&self) -> u64;

    /// Return the current [`VariantRoutingConfig`] for `service_id`, if any.
    fn variant_routing_for_service(&self, service_id: &str) -> Option<VariantRoutingConfig>;
}

/// Declarative, ordered variant routing rule evaluated against incoming HTTP requests.
///
/// Rules are evaluated in order; the first matching rule wins.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum VariantRule {
    /// Match when request header `header_name` (case-insensitive) has exact trimmed value
    /// `value` -> route to `variant`. Duplicate occurrences of `header_name` fail closed
    /// with `400 Bad Request` (preventing header-smuggling ambiguity).
    HeaderExact {
        header_name: String,
        value: String,
        variant: String,
    },
    /// Read the trimmed value of request header `header_name` (case-insensitive) directly
    /// as the variant name (e.g. `X-Rvisor-Variant: llama-70b` -> variant `"llama-70b"`).
    /// Duplicate occurrences of `header_name` fail closed with `400 Bad Request`.
    /// If the header is present with an unknown variant name, returns `404 Not Found`
    /// (rather than silently falling through to a default variant).
    HeaderDispatch { header_name: String },
    /// Segment-boundary-aware URI path prefix match: e.g. prefix `"/llama-70b"` matches
    /// `"/llama-70b"` and `"/llama-70b/v1/chat"` but NOT `"/llama-70b2"`.
    /// Prefix is normalized to start with `'/'` and have no trailing `'/'` (except `"/"`).
    /// When `strip_prefix == true`, strips the matched prefix from the forwarded request URI
    /// before dispatching upstream (rebuilding `"/"` if empty, preserving query string, and
    /// rejecting scheme-relative `"//"` paths).
    PathPrefix {
        prefix: String,
        strip_prefix: bool,
        variant: String,
    },
}

/// Declarative multi-variant pool routing configuration for [`super::ServiceRouter`].
#[derive(Clone, Default)]
pub struct VariantRoutingConfig {
    pub rules: Vec<VariantRule>,
    /// Named variant pools (`variant_name -> Arc<ServicePool>`). Every pool's `tenant_id()`
    /// MUST match `ServiceRouterConfig::tenant_id` (validated fail-closed at startup and on
    /// live `upsert_variant`).
    pub variants: HashMap<String, Arc<ServicePool>>,
    /// Optional default variant name used ONLY when NO rule matched and NO explicit
    /// `HeaderDispatch` header was supplied. If `None`, unmatched requests return
    /// `404 Not Found` ("unknown variant") unless `fallback_to_primary_pool == true`.
    pub default_variant: Option<String>,
    /// When `true` and no rule matched and `default_variant` is `None`, route to the
    /// router's primary `ServicePool` (default: `false` when variants are configured so
    /// misrouted requests fail closed with `404`).
    pub fallback_to_primary_pool: bool,
}

impl VariantRoutingConfig {
    /// Construct an empty [`VariantRoutingConfig`] (fail-closed `fallback_to_primary_pool = false`).
    pub fn new() -> Self {
        Self::default()
    }

    /// Append a declarative [`VariantRule`] to the ordered evaluation list.
    pub fn with_rule(mut self, rule: VariantRule) -> Self {
        self.rules.push(rule);
        self
    }

    /// Register a named variant [`ServicePool`].
    pub fn with_variant(mut self, name: impl Into<String>, pool: Arc<ServicePool>) -> Self {
        self.variants.insert(name.into(), pool);
        self
    }

    /// Configure the optional default variant used when no rule matches.
    pub fn with_default_variant(mut self, name: impl Into<String>) -> Self {
        self.default_variant = Some(name.into());
        self
    }

    /// Control whether unmatched requests (when `default_variant` is `None`) fall back
    /// to the router's primary [`ServicePool`] instead of returning `404 Not Found`.
    pub fn with_fallback_to_primary(mut self, fallback: bool) -> Self {
        self.fallback_to_primary_pool = fallback;
        self
    }

    /// Validate all rules, variant names, and tenant ownership fail-closed.
    pub fn validate(&self, expected_tenant_id: ProjectId) -> Result<(), String> {
        for rule in &self.rules {
            compile_rule(rule)?;
        }
        for (name, pool) in &self.variants {
            validate_variant_name(name)?;
            if pool.tenant_id() != expected_tenant_id {
                return Err(format!(
                    "variant `{name}` pool tenant_id {} does not match router tenant_id {expected_tenant_id}",
                    pool.tenant_id()
                ));
            }
        }
        if let Some(ref def) = self.default_variant {
            validate_variant_name(def)?;
        }
        Ok(())
    }
}

impl fmt::Debug for VariantRoutingConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut variants: Vec<(&str, &str)> = self
            .variants
            .iter()
            .map(|(k, p)| (k.as_str(), p.service_id()))
            .collect();
        variants.sort_unstable();
        f.debug_struct("VariantRoutingConfig")
            .field("rules", &self.rules)
            .field("variants", &variants)
            .field("default_variant", &self.default_variant)
            .field("fallback_to_primary_pool", &self.fallback_to_primary_pool)
            .finish()
    }
}

/// Per-variant live observability snapshot exported by [`super::ServiceRouter::variant_signals`]
/// and [`super::ServiceRouter::all_variant_signals`].
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct VariantSignals {
    pub variant: String,
    pub service_id: String,
    pub in_flight_requests: u64,
    pub held_requests: u64,
    pub ready_replicas: usize,
    pub draining_replicas: usize,
    pub total_requests: u64,
}

pub(super) struct VariantCounters {
    pub(super) held_requests: AtomicU64,
    pub(super) total_requests: AtomicU64,
}

impl VariantCounters {
    fn new() -> Self {
        Self {
            held_requests: AtomicU64::new(0),
            total_requests: AtomicU64::new(0),
        }
    }
}

struct VariantEntry {
    pool: Arc<ServicePool>,
    counters: Arc<VariantCounters>,
}

enum CompiledVariantRule {
    HeaderExact {
        header_name: HeaderName,
        value: String,
        variant: String,
    },
    HeaderDispatch {
        header_name: HeaderName,
    },
    PathPrefix {
        prefix: String,
        strip_prefix: bool,
        variant: String,
    },
}

struct VariantTable {
    rules: Vec<CompiledVariantRule>,
    variants: BTreeMap<String, VariantEntry>,
    default_variant: Option<String>,
    fallback_to_primary_pool: bool,
}

impl VariantTable {
    fn empty() -> Self {
        Self {
            rules: Vec::new(),
            variants: BTreeMap::new(),
            default_variant: None,
            fallback_to_primary_pool: false,
        }
    }

    fn from_config(
        cfg: &VariantRoutingConfig,
        expected_tenant_id: ProjectId,
    ) -> Result<Self, String> {
        cfg.validate(expected_tenant_id)?;
        let mut rules = Vec::with_capacity(cfg.rules.len());
        for rule in &cfg.rules {
            rules.push(compile_rule(rule)?);
        }
        let mut variants = BTreeMap::new();
        for (name, pool) in &cfg.variants {
            variants.insert(
                name.clone(),
                VariantEntry {
                    pool: Arc::clone(pool),
                    counters: Arc::new(VariantCounters::new()),
                },
            );
        }
        Ok(Self {
            rules,
            variants,
            default_variant: cfg.default_variant.clone(),
            fallback_to_primary_pool: cfg.fallback_to_primary_pool,
        })
    }
}

pub(super) struct VariantResolution {
    pub(super) pool: Arc<ServicePool>,
    pub(super) rewritten_uri: Option<Uri>,
    pub(super) counters: Option<Arc<VariantCounters>>,
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub(super) enum VariantResolveError {
    AmbiguousHeader,
    UnknownVariant,
    InvalidRewrittenUri,
}

/// Live hot-reconfigurable variant routing table owned by [`super::dispatch::RouterCore`].
pub(super) struct VariantRouterState {
    enabled: AtomicBool,
    table: RwLock<VariantTable>,
}

impl VariantRouterState {
    pub(super) fn disabled() -> Self {
        Self {
            enabled: AtomicBool::new(false),
            table: RwLock::new(VariantTable::empty()),
        }
    }

    pub(super) fn from_config(
        cfg: &VariantRoutingConfig,
        expected_tenant_id: ProjectId,
    ) -> Result<Self, String> {
        let table = VariantTable::from_config(cfg, expected_tenant_id)?;
        Ok(Self {
            enabled: AtomicBool::new(true),
            table: RwLock::new(table),
        })
    }

    #[inline]
    pub(super) fn is_enabled(&self) -> bool {
        self.enabled.load(Ordering::Acquire)
    }

    pub(super) fn resolve(
        &self,
        headers: &HeaderMap,
        uri: &Uri,
        primary_pool: &Arc<ServicePool>,
    ) -> Result<VariantResolution, VariantResolveError> {
        let table = self.table.read().unwrap();
        for rule in &table.rules {
            match rule {
                CompiledVariantRule::HeaderExact {
                    header_name,
                    value,
                    variant,
                } => {
                    let Some(hdr_val) = extract_single_header(headers, header_name)? else {
                        continue;
                    };
                    if hdr_val == value {
                        return lookup_variant(&table, variant, None);
                    }
                }
                CompiledVariantRule::HeaderDispatch { header_name } => {
                    let Some(hdr_val) = extract_single_header(headers, header_name)? else {
                        continue;
                    };
                    if hdr_val.is_empty() {
                        return Err(VariantResolveError::UnknownVariant);
                    }
                    // Header was explicitly supplied: resolve directly or fail closed with 404.
                    return lookup_variant(&table, hdr_val, None);
                }
                CompiledVariantRule::PathPrefix {
                    prefix,
                    strip_prefix,
                    variant,
                } => {
                    if let Some(rewritten_uri) = match_path_prefix(uri, prefix, *strip_prefix)? {
                        return lookup_variant(&table, variant, rewritten_uri);
                    }
                }
            }
        }

        if let Some(ref def) = table.default_variant {
            return lookup_variant(&table, def, None);
        }

        if table.fallback_to_primary_pool {
            return Ok(VariantResolution {
                pool: Arc::clone(primary_pool),
                rewritten_uri: None,
                counters: None,
            });
        }

        Err(VariantResolveError::UnknownVariant)
    }

    pub(super) fn apply_config(
        &self,
        cfg: &VariantRoutingConfig,
        expected_tenant_id: ProjectId,
    ) -> Result<(), String> {
        cfg.validate(expected_tenant_id)?;
        let mut rules = Vec::with_capacity(cfg.rules.len());
        for rule in &cfg.rules {
            rules.push(compile_rule(rule)?);
        }
        let mut table = self.table.write().unwrap();
        let mut variants = BTreeMap::new();
        for (name, pool) in &cfg.variants {
            let counters = table.variants.get(name).map_or_else(
                || Arc::new(VariantCounters::new()),
                |existing| Arc::clone(&existing.counters),
            );
            variants.insert(
                name.clone(),
                VariantEntry {
                    pool: Arc::clone(pool),
                    counters,
                },
            );
        }
        table.rules = rules;
        table.variants = variants;
        table.default_variant = cfg.default_variant.clone();
        table.fallback_to_primary_pool = cfg.fallback_to_primary_pool;
        self.enabled.store(true, Ordering::Release);
        Ok(())
    }

    pub(super) fn disable(&self) {
        let mut table = self.table.write().unwrap();
        *table = VariantTable::empty();
        self.enabled.store(false, Ordering::Release);
    }

    pub(super) fn upsert_variant(
        &self,
        variant: String,
        pool: Arc<ServicePool>,
        expected_tenant_id: ProjectId,
    ) -> Result<(), String> {
        validate_variant_name(&variant)?;
        if pool.tenant_id() != expected_tenant_id {
            return Err(format!(
                "variant `{variant}` pool tenant_id {} does not match router tenant_id {expected_tenant_id}",
                pool.tenant_id()
            ));
        }
        let mut table = self.table.write().unwrap();
        match table.variants.get_mut(&variant) {
            Some(entry) => {
                entry.pool = pool;
            }
            None => {
                table.variants.insert(
                    variant,
                    VariantEntry {
                        pool,
                        counters: Arc::new(VariantCounters::new()),
                    },
                );
            }
        }
        self.enabled.store(true, Ordering::Release);
        Ok(())
    }

    pub(super) fn remove_variant(&self, variant: &str) -> bool {
        let mut table = self.table.write().unwrap();
        table.variants.remove(variant).is_some()
    }

    pub(super) fn set_rules(
        &self,
        rules: Vec<VariantRule>,
        default_variant: Option<String>,
    ) -> Result<(), String> {
        let mut compiled = Vec::with_capacity(rules.len());
        for rule in &rules {
            compiled.push(compile_rule(rule)?);
        }
        if let Some(ref def) = default_variant {
            validate_variant_name(def)?;
        }
        let mut table = self.table.write().unwrap();
        table.rules = compiled;
        table.default_variant = default_variant;
        self.enabled.store(true, Ordering::Release);
        Ok(())
    }

    pub(super) fn variant_signals(&self, variant: &str) -> Option<VariantSignals> {
        let table = self.table.read().unwrap();
        table.variants.get(variant).map(|entry| VariantSignals {
            variant: variant.to_owned(),
            service_id: entry.pool.service_id().to_owned(),
            in_flight_requests: entry.pool.total_in_flight(),
            held_requests: entry.counters.held_requests.load(Ordering::Acquire),
            ready_replicas: entry.pool.eligible_replica_count(),
            draining_replicas: entry.pool.draining_replica_count(),
            total_requests: entry.counters.total_requests.load(Ordering::Acquire),
        })
    }

    pub(super) fn all_variant_signals(&self) -> Vec<VariantSignals> {
        let table = self.table.read().unwrap();
        table
            .variants
            .iter()
            .map(|(name, entry)| VariantSignals {
                variant: name.clone(),
                service_id: entry.pool.service_id().to_owned(),
                in_flight_requests: entry.pool.total_in_flight(),
                held_requests: entry.counters.held_requests.load(Ordering::Acquire),
                ready_replicas: entry.pool.eligible_replica_count(),
                draining_replicas: entry.pool.draining_replica_count(),
                total_requests: entry.counters.total_requests.load(Ordering::Acquire),
            })
            .collect()
    }

    pub(super) fn all_pools(&self) -> Vec<Arc<ServicePool>> {
        if !self.is_enabled() {
            return Vec::new();
        }
        let table = self.table.read().unwrap();
        table
            .variants
            .values()
            .map(|entry| Arc::clone(&entry.pool))
            .collect()
    }
}

fn lookup_variant(
    table: &VariantTable,
    name: &str,
    rewritten_uri: Option<Uri>,
) -> Result<VariantResolution, VariantResolveError> {
    let entry = table
        .variants
        .get(name)
        .ok_or(VariantResolveError::UnknownVariant)?;
    Ok(VariantResolution {
        pool: Arc::clone(&entry.pool),
        rewritten_uri,
        counters: Some(Arc::clone(&entry.counters)),
    })
}

/// Validate a variant name: non-empty, ASCII printable graphic characters (no whitespace/CR/LF).
pub(crate) fn validate_variant_name(name: &str) -> Result<(), String> {
    if name.is_empty() {
        return Err("variant name must not be empty".to_owned());
    }
    if !name.bytes().all(|b| b.is_ascii_graphic()) {
        return Err(format!(
            "variant name `{name}` must contain only printable ASCII characters without whitespace"
        ));
    }
    Ok(())
}

/// Validate a rule's HTTP header name, parsing it as [`HeaderName`].
fn validate_header_name(raw: &str) -> Result<HeaderName, String> {
    if raw.is_empty() {
        return Err("variant rule header_name must not be empty".to_owned());
    }
    HeaderName::from_bytes(raw.as_bytes())
        .map_err(|_| format!("invalid variant rule header_name `{raw}`"))
}

/// Validate and normalize a path prefix rule:
/// - non-empty, starts with `'/'`,
/// - no `'?'`, `'#'`, whitespace, control characters, `"//"`, or `".."` segments,
/// - trailing `'/'` stripped (except `"/"`).
fn normalize_and_validate_prefix(raw: &str) -> Result<String, String> {
    if raw.is_empty() || !raw.starts_with('/') {
        return Err(format!(
            "variant path prefix `{raw}` must be non-empty and start with '/'"
        ));
    }
    if raw
        .bytes()
        .any(|b| b == b'?' || b == b'#' || b.is_ascii_whitespace() || b.is_ascii_control())
    {
        return Err(format!(
            "variant path prefix `{raw}` must not contain '?', '#', whitespace, or control characters"
        ));
    }
    if raw.contains("//") {
        return Err(format!(
            "variant path prefix `{raw}` must not contain empty '//' segments"
        ));
    }
    for segment in raw.split('/') {
        if segment == ".." {
            return Err(format!(
                "variant path prefix `{raw}` must not contain '..' segments"
            ));
        }
    }
    if raw == "/" {
        return Ok("/".to_owned());
    }
    Ok(raw.trim_end_matches('/').to_owned())
}

/// Validate a single [`VariantRule`] without building a table (reused by wire parsers).
pub(crate) fn validate_variant_rule(rule: &VariantRule) -> Result<(), String> {
    compile_rule(rule).map(|_| ())
}

fn compile_rule(rule: &VariantRule) -> Result<CompiledVariantRule, String> {
    match rule {
        VariantRule::HeaderExact {
            header_name,
            value,
            variant,
        } => {
            let parsed_name = validate_header_name(header_name)?;
            validate_variant_name(variant)?;
            if value.bytes().any(|b| b == b'\r' || b == b'\n') {
                return Err("variant HeaderExact value must not contain CR/LF".to_owned());
            }
            Ok(CompiledVariantRule::HeaderExact {
                header_name: parsed_name,
                value: value.trim().to_owned(),
                variant: variant.clone(),
            })
        }
        VariantRule::HeaderDispatch { header_name } => {
            let parsed_name = validate_header_name(header_name)?;
            Ok(CompiledVariantRule::HeaderDispatch {
                header_name: parsed_name,
            })
        }
        VariantRule::PathPrefix {
            prefix,
            strip_prefix,
            variant,
        } => {
            let normalized = normalize_and_validate_prefix(prefix)?;
            validate_variant_name(variant)?;
            Ok(CompiledVariantRule::PathPrefix {
                prefix: normalized,
                strip_prefix: *strip_prefix,
                variant: variant.clone(),
            })
        }
    }
}

/// Extract a single trimmed header value.
///
/// - Absent -> `Ok(None)`
/// - Duplicate occurrences -> `Err(VariantResolveError::AmbiguousHeader)` (`400 Bad Request`)
/// - Non-UTF-8 value -> `Err(VariantResolveError::AmbiguousHeader)` (`400 Bad Request`)
fn extract_single_header<'a>(
    headers: &'a HeaderMap,
    name: &HeaderName,
) -> Result<Option<&'a str>, VariantResolveError> {
    let mut all = headers.get_all(name).iter();
    let Some(first) = all.next() else {
        return Ok(None);
    };
    if all.next().is_some() {
        return Err(VariantResolveError::AmbiguousHeader);
    }
    let s = first
        .to_str()
        .map_err(|_| VariantResolveError::AmbiguousHeader)?;
    Ok(Some(s.trim()))
}

/// Match `uri.path()` against normalized `prefix` with strict segment-boundary checking.
///
/// Returns:
/// - `Ok(None)` when `prefix` does not match,
/// - `Ok(Some(None))` when `prefix` matches and no URI rewrite is needed,
/// - `Ok(Some(Some(new_uri)))` when `prefix` matches with `strip_prefix == true`,
/// - `Err(VariantResolveError::InvalidRewrittenUri)` when stripping would yield a
///   scheme-relative `"//"` path or invalid URI.
fn match_path_prefix(
    uri: &Uri,
    prefix: &str,
    strip_prefix: bool,
) -> Result<Option<Option<Uri>>, VariantResolveError> {
    let path = uri.path();
    if prefix == "/" {
        if path.starts_with('/') {
            return Ok(Some(None));
        }
        return Ok(None);
    }

    let Some(rest) = path.strip_prefix(prefix) else {
        return Ok(None);
    };
    if !rest.is_empty() && !rest.starts_with('/') {
        return Ok(None);
    }
    if !strip_prefix {
        return Ok(Some(None));
    }

    let new_path = if rest.is_empty() {
        "/"
    } else {
        if rest.starts_with("//") {
            return Err(VariantResolveError::InvalidRewrittenUri);
        }
        rest
    };

    let new_pq = match uri.query() {
        Some(q) => format!("{new_path}?{q}"),
        None => new_path.to_owned(),
    };

    let mut builder = Uri::builder();
    if let Some(scheme) = uri.scheme() {
        builder = builder.scheme(scheme.clone());
    }
    if let Some(authority) = uri.authority() {
        builder = builder.authority(authority.clone());
    }
    let rewritten = builder
        .path_and_query(new_pq.as_str())
        .build()
        .map_err(|_| VariantResolveError::InvalidRewrittenUri)?;
    Ok(Some(Some(rewritten)))
}

#[cfg(test)]
#[path = "variant_test.rs"]
mod tests;
