//! Image build submission (`POST /v1/image-builds`), status polling
//! (`GET /v1/image-builds/<job_id>`), and in-memory tenant-scoped metadata stores.
//!
//! # In-memory store bounds and restart behavior
//!
//! Context ownership records, named cache entries, pending job-to-name bindings, and
//! tenant-owned built image ids live in [`ImageBuildStore`] inside the API process behind a
//! single `Mutex`, with per-tenant caps ([`MAX_CONTEXTS_PER_TENANT`],
//! [`MAX_BUILD_NAMES_PER_TENANT`], [`MAX_BUILT_IMAGES_PER_TENANT`],
//! [`MAX_TRACKED_NAMED_JOBS_PER_TENANT`]).
//!
//! Consequence on API restart:
//! - Unreferenced uploaded context ownership records are lost; callers must re-upload contexts
//!   before submitting new builds.
//! - The named cache map (`(tenant, name) -> cache_index_blob`) is empty after restart; the next
//!   named build starts cold until a new build succeeds and is polled.
//! - Pending `job_id -> name` bindings are lost, so builds submitted before a restart will not
//!   advance a named cache when polled afterward.
//! - The in-memory tenant-owned built image index is empty after restart. Build jobs and
//!   receipts remain durable in the shard log and blob store, so polling
//!   `GET /v1/image-builds/<job_id>` still returns the receipt and re-records that image's
//!   ownership for its tenant.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::fmt;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use rvisor_blob::{BlobError, BlobId, hash_index};
use rvisor_image::ImageError;
use rvisor_image::receipt::ImageBuildReceipt;
use rvisor_image::registry::TargetPlatform;
use rvisor_image::spec::{ImageBuildBase, ImageBuildSpec};
use rvisor_infra_log::{JobState, stage_trace};
use rvisor_protocol::constraints::JobSchedulingConstraints;
use rvisor_protocol::{
    AffinityHint, CreateFlags, CreateMode, ExitReason, JobCreateRequest, JobId, JobKind,
    JobRuntime, JobTier, PreemptionOutcome, RECORD_VERSION,
};

use crate::constraints::{apply_constraints_selective, parse_scheduling_constraints_json};
use crate::http::{HttpRequest, HttpResponse};
use crate::json::{JsonObject, JsonValue, parse_json};
use crate::routes::{
    ApiState, DEFAULT_CPU_MILLIS, DEFAULT_DEADLINE_OFFSET_MS, DEFAULT_MEMORY_MIB,
    backend_unavailable_response, batch_start_deadline, create_deadline,
    derive_request_id_from_idempotency_key, ensure_batch_tier_enabled, exit_reason_str,
    generate_request_id, get_non_null, now_unix_ms, parse_idempotency_key_header, parse_job_tier,
    quota_denial_response, request_id_conflict, resolve_tenant_context, submit_routed_create,
};
use crate::spec::{looks_like_id, parse_blob_id_hex};
use crate::tenancy::AuthIdentity;

/// Default grace period before an unreferenced uploaded context expires (1 hour).
pub const DEFAULT_CONTEXT_GRACE: Duration = Duration::from_secs(3600);
/// Maximum concurrent uploaded context records tracked per tenant.
pub const MAX_CONTEXTS_PER_TENANT: usize = 1024;
/// Maximum distinct named cache entries tracked per tenant.
pub const MAX_BUILD_NAMES_PER_TENANT: usize = 256;
/// Maximum built image ids retained per tenant for direct sandbox creation.
pub const MAX_BUILT_IMAGES_PER_TENANT: usize = 4096;
/// Maximum in-flight or recent named build job bindings retained per tenant.
pub const MAX_TRACKED_NAMED_JOBS_PER_TENANT: usize = 4096;
/// Maximum byte length of a build cache `name`.
pub const MAX_BUILD_NAME_LEN: usize = 128;

/// Default CPU allocation (millicores) for an image build job when omitted.
pub const DEFAULT_BUILD_CPU_MILLIS: u32 = DEFAULT_CPU_MILLIS;
/// Default memory allocation (MiB) for an image build job when omitted.
pub const DEFAULT_BUILD_MEMORY_MIB: u32 = DEFAULT_MEMORY_MIB;
/// Default job tier for an image build job when omitted.
pub const DEFAULT_BUILD_TIER: JobTier = JobTier::Spot;
/// Default scheduling deadline offset (ms) for an image build job when omitted.
pub const DEFAULT_BUILD_DEADLINE_OFFSET_MS: u64 = DEFAULT_DEADLINE_OFFSET_MS;

const MAX_SPEC_STRING_LEN: usize = 64 * 1024;
const MAX_BUILD_ARGS: usize = 4096;
const MAX_PLATFORM_VARIANT_LEN: usize = 64;

const ALLOWED_SUBMIT_KEYS: &[&str] = &[
    "context_id",
    "dockerfile_path",
    "build_args",
    "target_stage",
    "no_cache",
    "platform",
    "base",
    "name",
    "recipe",
    "tenant_id",
    "vcpus",
    "vcpus_limit",
    "ram_mib",
    "ram_mib_limit",
    "disk_mib",
    "sensitive",
    "tier",
    "within_ms",
    "deadline_unix_ms",
];

/// Bijectively encode a build `JobId` as `build-<20 Crockford base32>`.
pub fn format_build_id(job_id: JobId) -> String {
    let bits = (u128::from(job_id.shard) << 64) | u128::from(job_id.sequence);
    rvisor_common::id::format_opaque_id(rvisor_common::id::ID_PREFIX_BUILD, bits)
}

/// Bijectively decode a `build-<20 Crockford base32>` ID back into its `JobId`.
pub fn parse_build_id(raw: &str) -> Result<JobId, String> {
    let bits = rvisor_common::id::parse_opaque_id(rvisor_common::id::ID_PREFIX_BUILD, raw)
        .map_err(|err| format!("invalid build id: {err}"))?;
    let shard =
        u16::try_from(bits >> 64).map_err(|_| "invalid build id: shard out of range".to_owned())?;
    let sequence = bits as u64;
    Ok(JobId::new(shard, sequence))
}

/// Deterministically derive the opaque public `build-ctx-<20 Crockford base32>` ID for a context `BlobId`.
pub fn format_build_context_id(blob_id: &BlobId) -> String {
    let mut ctx = ring::digest::Context::new(&ring::digest::SHA256);
    ctx.update(b"rvisor.build-ctx-id.v1\0");
    ctx.update(&blob_id.to_bytes());
    let digest = ctx.finish();
    let mut hash16 = [0u8; 16];
    hash16.copy_from_slice(&digest.as_ref()[..16]);
    rvisor_common::id::format_opaque_id_from_bytes(rvisor_common::id::ID_PREFIX_BUILD_CTX, &hash16)
}

/// Deterministically derive the opaque public `image-<20 Crockford base32>` ID for an output image `BlobId`.
pub fn format_image_id(blob_id: &BlobId) -> String {
    let mut ctx = ring::digest::Context::new(&ring::digest::SHA256);
    ctx.update(b"rvisor.image-id.v1\0");
    ctx.update(&blob_id.to_bytes());
    let digest = ctx.finish();
    let mut hash16 = [0u8; 16];
    hash16.copy_from_slice(&digest.as_ref()[..16]);
    rvisor_common::id::format_opaque_id_from_bytes(rvisor_common::id::ID_PREFIX_IMAGE, &hash16)
}

const ALLOWED_PLATFORM_KEYS: &[&str] = &["os", "architecture", "variant"];

type ClockFn = Arc<dyn Fn() -> u64 + Send + Sync>;

#[derive(Debug, Clone, Copy)]
struct ContextRecord {
    uploaded_at_ms: u64,
    referenced: bool,
}

#[derive(Debug, Clone, Copy)]
struct NamedCacheEntry {
    job_id: JobId,
    build_index: BlobId,
}

#[derive(Debug, Default)]
struct ImageBuildState {
    contexts: HashMap<u64, HashMap<BlobId, ContextRecord>>,
    context_ids: HashMap<(u64, String), BlobId>,
    named_cache: HashMap<u64, HashMap<String, NamedCacheEntry>>,
    job_names: HashMap<JobId, (u64, Option<String>)>,
    tenant_job_order: HashMap<u64, VecDeque<JobId>>,
    built_images: HashMap<u64, HashSet<BlobId>>,
    image_ids: HashMap<(u64, String), BlobId>,
    tenant_image_order: HashMap<u64, VecDeque<BlobId>>,
}

struct ImageBuildStoreInner {
    state: Mutex<ImageBuildState>,
    clock: ClockFn,
    context_grace_ms: u64,
    max_contexts_per_tenant: usize,
    max_build_names_per_tenant: usize,
    max_built_images_per_tenant: usize,
}

/// Bounded in-memory store for tenant-scoped image build contexts, named caches, and built
/// image ownership.
#[derive(Clone)]
pub struct ImageBuildStore {
    inner: Arc<ImageBuildStoreInner>,
}

impl fmt::Debug for ImageBuildStore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let guard = self.inner.state.lock().unwrap_or_else(|p| p.into_inner());
        f.debug_struct("ImageBuildStore")
            .field("context_grace_ms", &self.inner.context_grace_ms)
            .field(
                "max_contexts_per_tenant",
                &self.inner.max_contexts_per_tenant,
            )
            .field(
                "max_build_names_per_tenant",
                &self.inner.max_build_names_per_tenant,
            )
            .field("tenants_with_contexts", &guard.contexts.len())
            .field("tenants_with_caches", &guard.named_cache.len())
            .field("tracked_named_jobs", &guard.job_names.len())
            .finish()
    }
}

impl Default for ImageBuildStore {
    fn default() -> Self {
        Self::new()
    }
}

/// Capacity errors returned by [`ImageBuildStore`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImageBuildStoreError {
    TooManyContexts { limit: usize },
    TooManyBuildNames { limit: usize },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ContextCheckError {
    NotFound,
    Expired,
}

impl ImageBuildStore {
    /// Create a store with default bounds and wall-clock time.
    pub fn new() -> Self {
        Self {
            inner: Arc::new(ImageBuildStoreInner {
                state: Mutex::new(ImageBuildState::default()),
                clock: Arc::new(now_unix_ms),
                context_grace_ms: duration_to_ms(DEFAULT_CONTEXT_GRACE),
                max_contexts_per_tenant: MAX_CONTEXTS_PER_TENANT,
                max_build_names_per_tenant: MAX_BUILD_NAMES_PER_TENANT,
                max_built_images_per_tenant: MAX_BUILT_IMAGES_PER_TENANT,
            }),
        }
    }

    /// Return a new store handle with the given unreferenced context expiry grace.
    pub fn with_context_grace(self, grace: Duration) -> Self {
        let inner = self.inner;
        Self {
            inner: Arc::new(ImageBuildStoreInner {
                state: Mutex::new(ImageBuildState::default()),
                clock: Arc::clone(&inner.clock),
                context_grace_ms: duration_to_ms(grace),
                max_contexts_per_tenant: inner.max_contexts_per_tenant,
                max_build_names_per_tenant: inner.max_build_names_per_tenant,
                max_built_images_per_tenant: inner.max_built_images_per_tenant,
            }),
        }
    }

    /// Return a new store handle using an injectable millisecond clock (for deterministic tests).
    pub fn with_clock(self, clock: Arc<dyn Fn() -> u64 + Send + Sync>) -> Self {
        let inner = self.inner;
        Self {
            inner: Arc::new(ImageBuildStoreInner {
                state: Mutex::new(ImageBuildState::default()),
                clock,
                context_grace_ms: inner.context_grace_ms,
                max_contexts_per_tenant: inner.max_contexts_per_tenant,
                max_build_names_per_tenant: inner.max_build_names_per_tenant,
                max_built_images_per_tenant: inner.max_built_images_per_tenant,
            }),
        }
    }

    /// Override the maximum number of contexts tracked per tenant.
    pub fn with_max_contexts_per_tenant(self, max: usize) -> Self {
        let inner = self.inner;
        Self {
            inner: Arc::new(ImageBuildStoreInner {
                state: Mutex::new(ImageBuildState::default()),
                clock: Arc::clone(&inner.clock),
                context_grace_ms: inner.context_grace_ms,
                max_contexts_per_tenant: max.max(1),
                max_build_names_per_tenant: inner.max_build_names_per_tenant,
                max_built_images_per_tenant: inner.max_built_images_per_tenant,
            }),
        }
    }

    /// Override the maximum number of distinct named build caches tracked per tenant.
    pub fn with_max_build_names_per_tenant(self, max: usize) -> Self {
        let inner = self.inner;
        Self {
            inner: Arc::new(ImageBuildStoreInner {
                state: Mutex::new(ImageBuildState::default()),
                clock: Arc::clone(&inner.clock),
                context_grace_ms: inner.context_grace_ms,
                max_contexts_per_tenant: inner.max_contexts_per_tenant,
                max_build_names_per_tenant: max.max(1),
                max_built_images_per_tenant: inner.max_built_images_per_tenant,
            }),
        }
    }

    /// Record `(tenant_id, context_id)` at the current clock instant. Re-uploading an existing
    /// context refreshes its upload timestamp.
    pub fn record_context(
        &self,
        tenant_id: u64,
        context_id: BlobId,
    ) -> Result<(), ImageBuildStoreError> {
        let now = (self.inner.clock)();
        let grace = self.inner.context_grace_ms;
        let cap = self.inner.max_contexts_per_tenant;
        let mut guard = self.inner.state.lock().unwrap_or_else(|p| p.into_inner());
        let state = &mut *guard;
        let opaque_id = format_build_context_id(&context_id);
        let tenant_map = state.contexts.entry(tenant_id).or_default();
        if let Some(rec) = tenant_map.get_mut(&context_id) {
            rec.uploaded_at_ms = now;
            state.context_ids.insert((tenant_id, opaque_id), context_id);
            return Ok(());
        }
        if tenant_map.len() >= cap {
            let mut expired = Vec::new();
            tenant_map.retain(|blob_id, rec| {
                let keep = rec.referenced || now.saturating_sub(rec.uploaded_at_ms) < grace;
                if !keep {
                    expired.push(*blob_id);
                }
                keep
            });
            for blob_id in expired {
                state
                    .context_ids
                    .remove(&(tenant_id, format_build_context_id(&blob_id)));
            }
        }
        if tenant_map.len() >= cap {
            return Err(ImageBuildStoreError::TooManyContexts { limit: cap });
        }
        tenant_map.insert(
            context_id,
            ContextRecord {
                uploaded_at_ms: now,
                referenced: false,
            },
        );
        state.context_ids.insert((tenant_id, opaque_id), context_id);
        Ok(())
    }

    pub(crate) fn resolve_context_id(
        &self,
        tenant_id: u64,
        opaque_context_id: &str,
    ) -> Result<BlobId, ContextCheckError> {
        let now = (self.inner.clock)();
        let grace = self.inner.context_grace_ms;
        let guard = self.inner.state.lock().unwrap_or_else(|p| p.into_inner());
        let Some(&blob_id) = guard
            .context_ids
            .get(&(tenant_id, opaque_context_id.to_owned()))
        else {
            return Err(ContextCheckError::NotFound);
        };
        let Some(rec) = guard.contexts.get(&tenant_id).and_then(|m| m.get(&blob_id)) else {
            return Err(ContextCheckError::NotFound);
        };
        if !rec.referenced && now.saturating_sub(rec.uploaded_at_ms) >= grace {
            return Err(ContextCheckError::Expired);
        }
        Ok(blob_id)
    }

    #[allow(dead_code)]
    pub(crate) fn check_context(
        &self,
        tenant_id: u64,
        context_id: BlobId,
    ) -> Result<(), ContextCheckError> {
        let now = (self.inner.clock)();
        let grace = self.inner.context_grace_ms;
        let guard = self.inner.state.lock().unwrap_or_else(|p| p.into_inner());
        let Some(rec) = guard
            .contexts
            .get(&tenant_id)
            .and_then(|m| m.get(&context_id))
        else {
            return Err(ContextCheckError::NotFound);
        };
        if !rec.referenced && now.saturating_sub(rec.uploaded_at_ms) >= grace {
            return Err(ContextCheckError::Expired);
        }
        Ok(())
    }

    pub(crate) fn mark_context_referenced(&self, tenant_id: u64, context_id: BlobId) {
        let mut guard = self.inner.state.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(rec) = guard
            .contexts
            .get_mut(&tenant_id)
            .and_then(|m| m.get_mut(&context_id))
        {
            rec.referenced = true;
        }
    }

    pub(crate) fn check_named_cache_capacity(
        &self,
        tenant_id: u64,
        name: &str,
    ) -> Result<(), ImageBuildStoreError> {
        let cap = self.inner.max_build_names_per_tenant;
        let guard = self.inner.state.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(names) = guard.named_cache.get(&tenant_id)
            && !names.contains_key(name)
            && names.len() >= cap
        {
            return Err(ImageBuildStoreError::TooManyBuildNames { limit: cap });
        }
        Ok(())
    }

    pub(crate) fn lookup_named_cache(&self, tenant_id: u64, name: &str) -> Option<BlobId> {
        let guard = self.inner.state.lock().unwrap_or_else(|p| p.into_inner());
        guard
            .named_cache
            .get(&tenant_id)
            .and_then(|m| m.get(name))
            .map(|entry| entry.build_index)
    }

    pub(crate) fn record_job_name(&self, job_id: JobId, tenant_id: u64, name: Option<String>) {
        let mut guard = self.inner.state.lock().unwrap_or_else(|p| p.into_inner());
        let state = &mut *guard;
        if state.job_names.contains_key(&job_id) {
            return;
        }
        let order = state.tenant_job_order.entry(tenant_id).or_default();
        while order.len() >= MAX_TRACKED_NAMED_JOBS_PER_TENANT {
            if let Some(old_id) = order.pop_front() {
                state.job_names.remove(&old_id);
            }
        }
        order.push_back(job_id);
        state.job_names.insert(job_id, (tenant_id, name));
    }

    pub(crate) fn lookup_job_name(&self, job_id: JobId, tenant_id: u64) -> Option<Option<String>> {
        let guard = self.inner.state.lock().unwrap_or_else(|p| p.into_inner());
        guard
            .job_names
            .get(&job_id)
            .filter(|(tid, _)| *tid == tenant_id)
            .map(|(_, name)| name.clone())
    }

    /// Record a successful build's receipt for `owner_tenant_id`.
    ///
    /// - Grants `owner_tenant_id` permission to name `receipt.image` by id in `POST /v1/sandboxes`.
    /// - If `job_id` was submitted with a cache `name`, advances `(owner_tenant_id, name)` to
    ///   `receipt.build_index` only when `job_id` is strictly greater than the currently recorded
    ///   `JobId`. Ordering by `JobId` (`(shard, sequence)`) makes out-of-order build completion
    ///   and repeated polling monotonic: an older build finishing late never overwrites a newer
    ///   build's cache index.
    pub(crate) fn record_build_success(
        &self,
        job_id: JobId,
        owner_tenant_id: u64,
        receipt: &ImageBuildReceipt,
    ) {
        let max_images = self.inner.max_built_images_per_tenant;
        let max_names = self.inner.max_build_names_per_tenant;
        let mut guard = self.inner.state.lock().unwrap_or_else(|p| p.into_inner());
        let state = &mut *guard;

        let newly_owned = state
            .built_images
            .entry(owner_tenant_id)
            .or_default()
            .insert(receipt.image);
        state.image_ids.insert(
            (owner_tenant_id, format_image_id(&receipt.image)),
            receipt.image,
        );
        if newly_owned {
            let order = state.tenant_image_order.entry(owner_tenant_id).or_default();
            order.push_back(receipt.image);
            while order.len() > max_images {
                if let Some(evicted) = order.pop_front()
                    && let Some(set) = state.built_images.get_mut(&owner_tenant_id)
                {
                    set.remove(&evicted);
                    state
                        .image_ids
                        .remove(&(owner_tenant_id, format_image_id(&evicted)));
                }
            }
        }

        let name = state
            .job_names
            .get(&job_id)
            .filter(|(tid, _)| *tid == owner_tenant_id)
            .and_then(|(_, name)| name.clone());
        if let Some(name) = name {
            let tenant_cache = state.named_cache.entry(owner_tenant_id).or_default();
            match tenant_cache.get_mut(&name) {
                Some(entry) => {
                    if entry.job_id < job_id {
                        *entry = NamedCacheEntry {
                            job_id,
                            build_index: receipt.build_index,
                        };
                    }
                }
                None => {
                    if tenant_cache.len() < max_names {
                        tenant_cache.insert(
                            name,
                            NamedCacheEntry {
                                job_id,
                                build_index: receipt.build_index,
                            },
                        );
                    }
                }
            }
        }
    }

    pub(crate) fn tenant_owns_built_image(&self, tenant_id: u64, image: BlobId) -> bool {
        let guard = self.inner.state.lock().unwrap_or_else(|p| p.into_inner());
        guard
            .built_images
            .get(&tenant_id)
            .is_some_and(|set| set.contains(&image))
    }

    pub(crate) fn resolve_built_image(&self, tenant_id: u64, opaque_id: &str) -> Option<BlobId> {
        let guard = self.inner.state.lock().unwrap_or_else(|p| p.into_inner());
        guard
            .image_ids
            .get(&(tenant_id, opaque_id.to_owned()))
            .copied()
    }

    pub(crate) fn resolve_built_image_any(&self, opaque_id: &str) -> Option<BlobId> {
        let guard = self.inner.state.lock().unwrap_or_else(|p| p.into_inner());
        guard
            .image_ids
            .iter()
            .find_map(|((_, id), blob)| (id == opaque_id).then_some(*blob))
    }
}

fn duration_to_ms(d: Duration) -> u64 {
    u64::try_from(d.as_millis()).unwrap_or(u64::MAX)
}

pub(crate) fn dispatch_image_builds(
    req: &HttpRequest,
    auth: AuthIdentity,
    state: &ApiState,
) -> HttpResponse {
    if req.path == "/v1/image-builds" {
        return match req.method.as_str() {
            "POST" => handle_submit_image_build(req, auth, state),
            _ => HttpResponse::error(
                true,
                405,
                "Method Not Allowed",
                "method_not_allowed",
                "use POST",
            )
            .with_header("Allow", "POST"),
        };
    }

    if req.path == "/v1/image-builds/contexts" {
        return HttpResponse::error(
            true,
            405,
            "Method Not Allowed",
            "method_not_allowed",
            "use POST",
        )
        .with_header("Allow", "POST");
    }

    if let Some(rest) = req.path.strip_prefix("/v1/image-builds/") {
        if rest.is_empty() || rest.contains('/') {
            return HttpResponse::error(true, 404, "Not Found", "not_found", "unknown route");
        }
        return match req.method.as_str() {
            "GET" | "HEAD" => handle_get_image_build(rest, auth, state),
            _ => HttpResponse::error(
                true,
                405,
                "Method Not Allowed",
                "method_not_allowed",
                "use GET",
            )
            .with_header("Allow", "GET, HEAD"),
        };
    }

    HttpResponse::error(true, 404, "Not Found", "not_found", "unknown route")
}

#[derive(Debug)]
enum ParsedBase {
    AliasOrId(String),
    OciRef,
}

struct ParsedSubmitRequest {
    context_id: Option<String>,
    dockerfile_path: String,
    build_args: BTreeMap<String, String>,
    target_stage: Option<String>,
    no_cache: bool,
    platform: TargetPlatform,
    explicit_platform: bool,
    base: Option<ParsedBase>,
    name: Option<String>,
    recipe: Option<crate::named_registry::ParsedRecipe>,
    idempotency_key: Option<String>,
    tenant_id: Option<u64>,
    tier: JobTier,
    within_ms: Option<u64>,
    cpu_millis: u32,
    memory_mib: u32,
    explicit_vcpus: bool,
    explicit_ram_mib: bool,
    scheduling_constraints: Option<JobSchedulingConstraints>,
    deadline_unix_ms: Option<u64>,
}

fn handle_submit_image_build(
    req: &HttpRequest,
    auth: AuthIdentity,
    state: &ApiState,
) -> HttpResponse {
    let accept_ns = stage_trace::stamp();
    let Some(specs) = state.spec_store.as_ref() else {
        return HttpResponse::error(
            true,
            501,
            "Not Implemented",
            "blob_store_unavailable",
            "image builds are not enabled on this server",
        );
    };

    let parsed = match parse_submit_request(req) {
        Ok(p) => p,
        Err(resp) => return resp,
    };

    if let Err(resp) = ensure_batch_tier_enabled(state, parsed.tier, true) {
        return resp;
    }

    let effective_tenant_id = match resolve_tenant_context(auth, req, parsed.tenant_id) {
        Ok(tid) => tid,
        Err(resp) => return resp,
    };

    let raw_id_allowed = !matches!(auth, AuthIdentity::Tenant(_));
    let base_image = match resolve_base_image(parsed.base.as_ref(), specs, raw_id_allowed) {
        Ok(base) => base,
        Err(resp) => return resp,
    };

    let uploaded_context_blob = match parsed.context_id.as_deref() {
        Some(ctx_id) => {
            let blob = match state
                .image_builds
                .resolve_context_id(effective_tenant_id, ctx_id)
            {
                Ok(blob_id) => blob_id,
                Err(ContextCheckError::NotFound) => {
                    return HttpResponse::error(
                        true,
                        404,
                        "Not Found",
                        "context_not_found",
                        &format!("build context `{ctx_id}` not found"),
                    );
                }
                Err(ContextCheckError::Expired) => {
                    return HttpResponse::error(
                        true,
                        409,
                        "Conflict",
                        "context_expired",
                        &format!(
                            "build context `{ctx_id}` expired before a build referenced it; upload it again"
                        ),
                    );
                }
            };

            match specs.blob_store().head(&blob) {
                Ok(Some(_)) => Some(blob),
                Ok(None) => {
                    return HttpResponse::error(
                        true,
                        404,
                        "Not Found",
                        "context_not_found",
                        &format!("build context `{ctx_id}` not found"),
                    );
                }
                Err(err) => return blob_store_unavailable(&err),
            }
        }
        None => None,
    };

    let (context_blob, stage_base_blobs, merged_build_args, merged_target_stage, merged_platform) =
        if let Some(ref recipe) = parsed.recipe {
            let compiled = match crate::named_registry::compile_recipe_for_build(
                recipe,
                effective_tenant_id,
                raw_id_allowed,
                &parsed.dockerfile_path,
                uploaded_context_blob,
                specs,
                state,
            ) {
                Ok(c) => c,
                Err(resp) => return resp,
            };
            let mut build_args = compiled.build_args;
            for (k, v) in parsed.build_args {
                build_args.insert(k, v);
            }
            let target_stage = parsed.target_stage.or(compiled.target_stage);
            let platform = if parsed.explicit_platform {
                parsed.platform
            } else {
                compiled.platform.unwrap_or(parsed.platform)
            };
            (
                compiled.context_blob,
                compiled.stage_base_blobs,
                build_args,
                target_stage,
                platform,
            )
        } else {
            let Some(blob) = uploaded_context_blob else {
                return HttpResponse::error(
                    true,
                    400,
                    "Bad Request",
                    "invalid_request",
                    "missing required field `context_id`",
                );
            };
            (
                blob,
                BTreeMap::new(),
                parsed.build_args,
                parsed.target_stage,
                parsed.platform,
            )
        };

    let caller_spec = ImageBuildSpec {
        context_blob,
        base_image,
        dockerfile_path: parsed.dockerfile_path,
        build_args: merged_build_args,
        target_stage: merged_target_stage,
        target_platform: merged_platform,
        cache_index_blob: None,
        stage_base_blobs,
        no_cache: parsed.no_cache,
    };

    let now_ms = now_unix_ms();
    let batch_start_deadline_unix_ms =
        match batch_start_deadline(parsed.tier, parsed.within_ms.map(Ok), now_ms) {
            Ok(d) => d,
            Err(msg) => {
                return HttpResponse::error(true, 400, "Bad Request", "invalid_request", &msg);
            }
        };
    let deadline_unix_ms = match create_deadline(
        parsed.tier,
        parsed.deadline_unix_ms,
        batch_start_deadline_unix_ms,
        now_ms,
    ) {
        Ok(d) => d,
        Err(msg) => {
            return HttpResponse::error(true, 400, "Bad Request", "invalid_request", &msg);
        }
    };

    let request_id = match parsed.idempotency_key {
        Some(ref key) => derive_request_id_from_idempotency_key(
            effective_tenant_id,
            "POST /v1/image-builds",
            key,
        ),
        None => generate_request_id(),
    };
    let mut job_req = JobCreateRequest {
        record_version: RECORD_VERSION,
        blob_tag: hash_index(&[]).tag,
        kind: JobKind::ImageBuild,
        runtime: JobRuntime::Warden,
        shape_class: 0,
        tenant_id: effective_tenant_id,
        request_id,
        manifest_digest: [0u8; 32],
        spec_digest: [0u8; 32],
        cpu_millis: parsed.cpu_millis,
        memory_mib: parsed.memory_mib,
        deadline_unix_ms,
        flags: CreateFlags::new(
            CreateMode::Create,
            parsed.tier,
            PreemptionOutcome::Terminate,
            false,
        ),
        policy_id: 0,
        affinity_hint: AffinityHint::default(),
        job_id: JobId::ZERO,
        batch_start_deadline_unix_ms,
        expected_incarnation: 0,
        environment_id: 0,
        mesh_ids: [0; 4],
        attribution_id: [0; 16],
        origin_request_id: [0; 16],
        gpu_count: 0,
        gpu_kind: rvisor_protocol::GpuKind::ANY,
    };
    if let Some(ref constraints) = parsed.scheduling_constraints
        && let Err(msg) = apply_constraints_selective(
            constraints,
            parsed.explicit_vcpus,
            parsed.explicit_ram_mib,
            &mut job_req,
        )
    {
        return HttpResponse::error(true, 400, "Bad Request", "invalid_request", &msg);
    }

    let expected_job_req = job_req;
    let expected_name = parsed.name.as_deref();
    let mut verified_known_retry = false;

    let submitted = match submit_routed_create(
        state,
        auth,
        job_req,
        now_ms,
        true,
        Some(accept_ns),
        [0u8; 32],
        |target_shard, log_request_id, reservation, job_req, requested_spec_digest| {
            match state.tenants.known_request_job(
                target_shard,
                effective_tenant_id,
                log_request_id,
                now_ms,
            ) {
                Some(job) => {
                    let recorded = state
                        .backend
                        .query_job(job)
                        .map_err(|err| backend_unavailable_response(&err, true))?
                        .create_request;
                    let Some(r) = recorded else {
                        return Err(request_id_conflict(true));
                    };
                    verify_recorded_image_build_retry(
                        &r,
                        job,
                        effective_tenant_id,
                        &expected_job_req,
                        &caller_spec,
                        expected_name,
                        specs,
                        &state.image_builds,
                    )?;
                    job_req.blob_tag = r.blob_tag;
                    job_req.spec_digest = r.spec_digest;
                    *requested_spec_digest = r.spec_digest;
                    verified_known_retry = true;
                }
                None => {
                    if let Some(name) = expected_name
                        && let Err(ImageBuildStoreError::TooManyBuildNames { limit }) = state
                            .image_builds
                            .check_named_cache_capacity(effective_tenant_id, name)
                    {
                        return Err(HttpResponse::error(
                            true,
                            429,
                            "Too Many Requests",
                            "too_many_build_names",
                            &format!(
                                "tenant has reached the limit of {limit} distinct build cache names"
                            ),
                        ));
                    }
                    let cache_index_blob = if let Some(name) = expected_name {
                        match state
                            .image_builds
                            .lookup_named_cache(effective_tenant_id, name)
                        {
                            Some(index_id) => match specs.blob_store().head(&index_id) {
                                Ok(Some(_)) => Some(index_id),
                                Ok(None) => None,
                                Err(err) => return Err(blob_store_unavailable(&err)),
                            },
                            None => None,
                        }
                    } else {
                        None
                    };
                    let mut spec = caller_spec.clone();
                    spec.cache_index_blob = cache_index_blob;
                    let spec_bytes = encode_image_build_spec(&spec)?;
                    let spec_id = hash_index(&spec_bytes);
                    if !reservation.is_charged()
                        && let Err(denial) = state
                            .tenants
                            .charge_create_rate(effective_tenant_id, parsed.tier)
                    {
                        return Err(quota_denial_response(&denial, true));
                    }
                    put_blob_idempotent(specs.blob_store().as_ref(), &spec_id, &spec_bytes)
                        .map_err(|err| blob_store_unavailable(&err))?;
                    job_req.blob_tag = spec_id.tag;
                    job_req.spec_digest = spec_id.digest;
                }
            }
            Ok(())
        },
    ) {
        Ok(res) => res,
        Err(err) => return err.into_response(),
    };

    let outcome = submitted.outcome;
    if outcome.deduplicated && !verified_known_retry {
        let Some(recorded) = submitted
            .verified_dedup_status
            .as_ref()
            .and_then(|q| q.create_request)
        else {
            return request_id_conflict(true);
        };
        if let Err(resp) = verify_recorded_image_build_retry(
            &recorded,
            outcome.job_id,
            effective_tenant_id,
            &expected_job_req,
            &caller_spec,
            expected_name,
            specs,
            &state.image_builds,
        ) {
            return resp;
        }
    }

    if let Some(uploaded) = uploaded_context_blob {
        state
            .image_builds
            .mark_context_referenced(effective_tenant_id, uploaded);
    }
    state
        .image_builds
        .mark_context_referenced(effective_tenant_id, context_blob);
    state
        .image_builds
        .record_job_name(outcome.job_id, effective_tenant_id, parsed.name);

    let state_str = if outcome.deduplicated {
        submitted
            .verified_dedup_status
            .as_ref()
            .map_or(JobState::Pending.as_str(), |q| q.state.as_str())
    } else {
        JobState::Pending.as_str()
    };

    let mut obj = JsonObject::new();
    obj.insert(
        "id".into(),
        JsonValue::from(format_build_id(outcome.job_id)),
    );
    obj.insert("state".into(), JsonValue::from(state_str));
    HttpResponse::json(202, "Accepted", &JsonValue::Object(obj))
}

fn handle_get_image_build(id_str: &str, auth: AuthIdentity, state: &ApiState) -> HttpResponse {
    let job_id = match parse_build_id(id_str) {
        Ok(id) => id,
        Err(msg) => {
            return HttpResponse::error(true, 400, "Bad Request", "invalid_build_id", &msg);
        }
    };

    let status = match state.backend.query_job(job_id) {
        Ok(s) => s,
        Err(err) => return backend_unavailable_response(&err, true),
    };

    let build_id = format_build_id(job_id);
    let not_found = || {
        HttpResponse::error(
            true,
            404,
            "Not Found",
            "not_found",
            &format!("image build {} not found", build_id),
        )
    };

    if !status.found {
        return not_found();
    }

    let Some(create_req) = status.create_request else {
        return not_found();
    };
    if create_req.kind != JobKind::ImageBuild {
        return not_found();
    }
    if let AuthIdentity::Tenant(auth_tid) = auth
        && create_req.tenant_id != auth_tid
    {
        return not_found();
    }

    let mut obj = JsonObject::new();
    obj.insert("id".into(), JsonValue::from(build_id.as_str()));
    obj.insert("state".into(), JsonValue::from(status.state.as_str()));

    if let Some(exit) = status.exit {
        let mut exit_obj = JsonObject::new();
        exit_obj.insert(
            "reason".into(),
            JsonValue::from(exit_reason_str(exit.reason)),
        );
        exit_obj.insert("exit_code".into(), JsonValue::from(exit.exit_code));
        exit_obj.insert(
            "exited_at_unix_ms".into(),
            JsonValue::from(exit.exited_at_unix_ms),
        );
        exit_obj.insert("exit_count".into(), JsonValue::from(status.exit_count));
        obj.insert("exit".into(), JsonValue::Object(exit_obj));

        let succeeded = status.state == JobState::Exited
            && exit.reason == ExitReason::Exited
            && exit.exit_code == 0;
        if succeeded {
            let Some(receipt_id) = status.result else {
                return HttpResponse::error(
                    true,
                    500,
                    "Internal Server Error",
                    "build_receipt_missing",
                    "image build exited successfully without a result receipt",
                );
            };
            let Some(specs) = state.spec_store.as_ref() else {
                return HttpResponse::error(
                    true,
                    503,
                    "Service Unavailable",
                    "blob_store_unavailable",
                    "this API has no blob store configured to read the build receipt",
                );
            };
            let receipt = match ImageBuildReceipt::load(specs.blob_store().as_ref(), &receipt_id) {
                Ok(r) => r,
                Err(ImageError::Blob(BlobError::NotFound(_))) => {
                    return HttpResponse::error(
                        true,
                        500,
                        "Internal Server Error",
                        "build_receipt_missing",
                        "build receipt not found",
                    );
                }
                Err(ImageError::Blob(
                    err @ (BlobError::Io(_)
                    | BlobError::HttpStatus { .. }
                    | BlobError::DurabilityNotMet(_)
                    | BlobError::Unauthorized(_)
                    | BlobError::InvalidConfig(_)),
                )) => return blob_store_unavailable(&err),
                Err(_) => {
                    return HttpResponse::error(
                        true,
                        500,
                        "Internal Server Error",
                        "invalid_build_receipt",
                        "build result is not a valid build receipt",
                    );
                }
            };

            state
                .image_builds
                .record_build_success(job_id, create_req.tenant_id, &receipt);

            obj.insert(
                "image_id".into(),
                JsonValue::from(format_image_id(&receipt.image)),
            );
            obj.insert(
                "cache_hits".into(),
                JsonValue::from(u64::from(receipt.cache_hits)),
            );
            obj.insert(
                "cache_misses".into(),
                JsonValue::from(u64::from(receipt.cache_misses)),
            );
            obj.insert(
                "step_snapshots_written".into(),
                JsonValue::from(u64::from(receipt.step_snapshots_written)),
            );
        }
    }

    HttpResponse::json(200, "OK", &JsonValue::Object(obj))
}

fn parse_submit_request(req: &HttpRequest) -> Result<ParsedSubmitRequest, HttpResponse> {
    let invalid = |msg: &str| HttpResponse::error(true, 400, "Bad Request", "invalid_request", msg);

    let body = std::str::from_utf8(&req.body)
        .map_err(|_| invalid("request body must be valid UTF-8"))?
        .trim();
    if body.is_empty() {
        return Err(invalid("request body must be a JSON object"));
    }
    let val = parse_json(body).map_err(|e| invalid(&format!("invalid JSON: {e}")))?;
    let Some(obj) = val.as_object() else {
        return Err(invalid("request body must be a JSON object"));
    };

    for key in obj.keys() {
        if !ALLOWED_SUBMIT_KEYS.contains(&key.as_str()) {
            return Err(invalid(&format!("unknown field `{key}`")));
        }
    }

    let recipe = match get_non_null(obj, "recipe") {
        Some(v) => Some(crate::named_registry::parse_recipe_json(v).map_err(|m| invalid(&m))?),
        None => None,
    };

    let context_id = match get_non_null(obj, "context_id") {
        Some(v) => {
            let context_str = v
                .as_str()
                .ok_or_else(|| invalid("`context_id` must be a `build-ctx-*` string"))?;
            rvisor_common::id::validate_opaque_id(
                rvisor_common::id::ID_PREFIX_BUILD_CTX,
                context_str,
            )
            .map_err(|err| invalid(&format!("invalid `context_id`: {err}")))?;
            Some(context_str.to_owned())
        }
        None if recipe.is_some() => None,
        None => return Err(invalid("missing required field `context_id`")),
    };

    let dockerfile_path = match get_non_null(obj, "dockerfile_path") {
        Some(v) => {
            let s = v
                .as_str()
                .ok_or_else(|| invalid("`dockerfile_path` must be a string"))?;
            validate_dockerfile_path(s).map_err(|m| invalid(&m))?;
            s.to_owned()
        }
        None => "Dockerfile".to_owned(),
    };

    let build_args = match get_non_null(obj, "build_args") {
        Some(v) => parse_build_args(v).map_err(|m| invalid(&m))?,
        None => BTreeMap::new(),
    };

    let target_stage = match get_non_null(obj, "target_stage") {
        Some(v) => {
            let s = v
                .as_str()
                .ok_or_else(|| invalid("`target_stage` must be a string"))?;
            if s.is_empty() || s.len() > MAX_SPEC_STRING_LEN || s.contains('\0') {
                return Err(invalid(
                    "`target_stage` must be a non-empty string without NUL bytes",
                ));
            }
            Some(s.to_owned())
        }
        None => None,
    };

    let no_cache = match get_non_null(obj, "no_cache") {
        Some(v) => v
            .as_bool()
            .ok_or_else(|| invalid("`no_cache` must be a boolean"))?,
        None => false,
    };

    let (platform, explicit_platform) = match get_non_null(obj, "platform") {
        Some(v) => (parse_platform(v).map_err(|m| invalid(&m))?, true),
        None => (TargetPlatform::host_linux(), false),
    };

    let base = match get_non_null(obj, "base") {
        Some(JsonValue::String(s)) => {
            if s.trim().is_empty() {
                return Err(invalid("`base` must not be empty"));
            }
            Some(ParsedBase::AliasOrId(s.clone()))
        }
        Some(JsonValue::Object(map)) => {
            if map.contains_key("oci_ref") || map.contains_key("OciRef") {
                Some(ParsedBase::OciRef)
            } else {
                return Err(invalid("`base` must be an image alias string"));
            }
        }
        Some(_) => return Err(invalid("`base` must be an image alias string")),
        None => None,
    };

    let name = match get_non_null(obj, "name") {
        Some(v) => {
            let s = v
                .as_str()
                .ok_or_else(|| invalid("`name` must be a string"))?;
            validate_build_name(s).map_err(|m| invalid(&m))?;
            Some(s.to_owned())
        }
        None => None,
    };

    let idempotency_key = parse_idempotency_key_header(req)?;

    let tenant_id = match get_non_null(obj, "tenant_id") {
        Some(v) => Some(
            v.as_u64()
                .ok_or_else(|| invalid("`tenant_id` must be an unsigned 64-bit integer"))?,
        ),
        None => None,
    };

    let tier = match get_non_null(obj, "tier") {
        Some(v) => {
            let s = v
                .as_str()
                .ok_or_else(|| invalid("`tier` must be a string"))?;
            parse_job_tier(s).map_err(|m| invalid(&m))?
        }
        None => DEFAULT_BUILD_TIER,
    };

    let within_ms = match get_non_null(obj, "within_ms") {
        Some(v) => Some(
            v.as_u64()
                .ok_or_else(|| invalid("`within_ms` must be an unsigned integer"))?,
        ),
        None => None,
    };

    let explicit_vcpus =
        get_non_null(obj, "vcpus").is_some() || get_non_null(obj, "vcpus_limit").is_some();
    let cpu_millis = DEFAULT_BUILD_CPU_MILLIS;

    let explicit_ram_mib =
        get_non_null(obj, "ram_mib").is_some() || get_non_null(obj, "ram_mib_limit").is_some();
    let memory_mib = DEFAULT_BUILD_MEMORY_MIB;

    let scheduling_constraints = parse_scheduling_constraints_json(obj).map_err(|m| invalid(&m))?;

    let deadline_unix_ms = match get_non_null(obj, "deadline_unix_ms") {
        Some(v) => Some(
            v.as_u64()
                .ok_or_else(|| invalid("`deadline_unix_ms` must be an unsigned integer"))?,
        ),
        None => None,
    };

    Ok(ParsedSubmitRequest {
        context_id,
        dockerfile_path,
        build_args,
        target_stage,
        no_cache,
        platform,
        explicit_platform,
        base,
        name,
        recipe,
        idempotency_key,
        tenant_id,
        tier,
        within_ms,
        cpu_millis,
        memory_mib,
        explicit_vcpus,
        explicit_ram_mib,
        scheduling_constraints,
        deadline_unix_ms,
    })
}

fn resolve_base_image(
    base: Option<&ParsedBase>,
    specs: &crate::spec::SpecStore,
    raw_id_allowed: bool,
) -> Result<Option<ImageBuildBase>, HttpResponse> {
    let Some(base) = base else {
        return Ok(None);
    };
    let oci_unsupported = || {
        HttpResponse::error(
            true,
            501,
            "Not Implemented",
            "oci_ref_unsupported",
            "remote OCI registry references are not supported in `base`; use a configured image alias",
        )
    };
    let unknown_alias = |raw: &str| {
        HttpResponse::error(
            true,
            400,
            "Bad Request",
            "unknown_alias",
            &format!("`base` image alias `{raw}` is not configured or missing from the blob store"),
        )
    };

    let raw = match base {
        ParsedBase::OciRef => return Err(oci_unsupported()),
        ParsedBase::AliasOrId(s) => s.as_str(),
    };

    let id = if let Some(alias_id) = specs.resolve_alias(raw) {
        alias_id
    } else if looks_like_id(raw) {
        if !raw_id_allowed {
            return Err(HttpResponse::error(
                true,
                400,
                "Bad Request",
                "invalid_request",
                "a tenant key names `base` by alias; a raw blob id needs the admin key",
            ));
        }
        parse_blob_id_hex(raw).ok_or_else(|| {
            HttpResponse::error(
                true,
                400,
                "Bad Request",
                "invalid_request",
                "`base` must be an image alias or a 66-hex blob id",
            )
        })?
    } else if looks_like_oci_ref(raw) {
        return Err(oci_unsupported());
    } else {
        return Err(unknown_alias(raw));
    };

    match specs.blob_store().head(&id) {
        Ok(Some(_)) => Ok(Some(ImageBuildBase::ImageBlob(id))),
        Ok(None) => Err(unknown_alias(raw)),
        Err(err) => Err(blob_store_unavailable(&err)),
    }
}

fn looks_like_oci_ref(raw: &str) -> bool {
    raw.contains('/') || raw.contains(':') || raw.contains('@')
}

fn parse_build_args(val: &JsonValue) -> Result<BTreeMap<String, String>, String> {
    let map = val
        .as_object()
        .ok_or_else(|| "`build_args` must be a JSON object of strings".to_owned())?;
    if map.len() > MAX_BUILD_ARGS {
        return Err(format!(
            "`build_args` has {} entries, more than {MAX_BUILD_ARGS}",
            map.len()
        ));
    }
    let mut out = BTreeMap::new();
    for (k, v) in map {
        if k.is_empty() || k.len() > MAX_SPEC_STRING_LEN || k.contains('\0') || k.contains('=') {
            return Err(format!(
                "`build_args` key `{k}` must be non-empty and contain no `=` or NUL bytes"
            ));
        }
        let s = v
            .as_str()
            .ok_or_else(|| format!("`build_args.{k}` must be a string"))?;
        if s.len() > MAX_SPEC_STRING_LEN || s.contains('\0') {
            return Err(format!(
                "`build_args.{k}` must be <= {MAX_SPEC_STRING_LEN} bytes without NUL bytes"
            ));
        }
        out.insert(k.clone(), s.to_owned());
    }
    Ok(out)
}

fn parse_platform(val: &JsonValue) -> Result<TargetPlatform, String> {
    let map = val
        .as_object()
        .ok_or_else(|| "`platform` must be a JSON object".to_owned())?;
    for key in map.keys() {
        if !ALLOWED_PLATFORM_KEYS.contains(&key.as_str()) {
            return Err(format!("unknown field `platform.{key}`"));
        }
    }
    let default = TargetPlatform::host_linux();
    let os = match get_non_null(map, "os") {
        Some(v) => v
            .as_str()
            .ok_or_else(|| "`platform.os` must be a string".to_owned())?
            .trim()
            .to_ascii_lowercase(),
        None => default.os,
    };
    if os != "linux" {
        return Err(format!(
            "unsupported `platform.os` `{os}`: only `linux` is supported"
        ));
    }
    let arch = match get_non_null(map, "architecture") {
        Some(v) => v
            .as_str()
            .ok_or_else(|| "`platform.architecture` must be a string".to_owned())?
            .trim()
            .to_ascii_lowercase(),
        None => default.arch,
    };
    let canonical_arch = match arch.as_str() {
        "amd64" | "x86_64" => "amd64",
        "arm64" | "aarch64" => "arm64",
        other => {
            return Err(format!(
                "unsupported `platform.architecture` `{other}`: expected `amd64`, `x86_64`, `arm64`, or `aarch64`"
            ));
        }
    };
    let variant = match get_non_null(map, "variant") {
        Some(v) => {
            let s = v
                .as_str()
                .ok_or_else(|| "`platform.variant` must be a string".to_owned())?;
            if s.len() > MAX_PLATFORM_VARIANT_LEN
                || s.bytes()
                    .any(|b| b.is_ascii_control() || b.is_ascii_whitespace())
            {
                return Err(format!(
                    "`platform.variant` must be at most {MAX_PLATFORM_VARIANT_LEN} non-whitespace ASCII characters"
                ));
            }
            if s.is_empty() {
                None
            } else {
                Some(s.to_owned())
            }
        }
        None => None,
    };
    Ok(TargetPlatform::new(os, canonical_arch, variant))
}

fn validate_dockerfile_path(path: &str) -> Result<(), String> {
    if path.is_empty()
        || path.len() > MAX_SPEC_STRING_LEN
        || path.contains('\0')
        || path.contains('\\')
        || path.starts_with('/')
        || path.ends_with('/')
    {
        return Err(format!(
            "invalid `dockerfile_path` `{path}`: must be a relative `/` path"
        ));
    }
    for seg in path.split('/') {
        if seg.is_empty() || seg == "." || seg == ".." {
            return Err(format!(
                "invalid `dockerfile_path` `{path}`: contains empty, `.`, or `..` segment"
            ));
        }
    }
    Ok(())
}

fn validate_build_name(name: &str) -> Result<(), String> {
    let valid = !name.is_empty()
        && name.len() <= MAX_BUILD_NAME_LEN
        && name.as_bytes()[0].is_ascii_alphanumeric()
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'));
    if !valid {
        return Err(format!(
            "invalid `name` `{name}`: 1..={MAX_BUILD_NAME_LEN} of [A-Za-z0-9._-], starting with alphanumeric"
        ));
    }
    Ok(())
}

fn encode_image_build_spec(spec: &ImageBuildSpec) -> Result<Vec<u8>, HttpResponse> {
    let env = spec.to_envelope().map_err(|err| {
        HttpResponse::error(
            true,
            400,
            "Bad Request",
            "invalid_request",
            &format!("invalid image build spec: {err}"),
        )
    })?;
    env.encode().map_err(|err| {
        HttpResponse::error(
            true,
            400,
            "Bad Request",
            "invalid_request",
            &format!("invalid image build spec: {err}"),
        )
    })
}

fn specs_match_ignoring_cache(a: &ImageBuildSpec, b: &ImageBuildSpec) -> bool {
    a.context_blob == b.context_blob
        && a.base_image == b.base_image
        && a.dockerfile_path == b.dockerfile_path
        && a.build_args == b.build_args
        && a.target_stage == b.target_stage
        && a.target_platform == b.target_platform
        && a.stage_base_blobs == b.stage_base_blobs
        && a.no_cache == b.no_cache
}

#[allow(clippy::too_many_arguments)]
fn verify_recorded_image_build_retry(
    recorded: &JobCreateRequest,
    recorded_job_id: JobId,
    effective_tenant_id: u64,
    expected: &JobCreateRequest,
    expected_spec: &ImageBuildSpec,
    expected_name: Option<&str>,
    specs: &crate::spec::SpecStore,
    image_builds: &ImageBuildStore,
) -> Result<(), HttpResponse> {
    if recorded.kind != JobKind::ImageBuild
        || recorded.tenant_id != expected.tenant_id
        || recorded.runtime != expected.runtime
        || recorded.cpu_millis != expected.cpu_millis
        || recorded.memory_mib != expected.memory_mib
        || recorded.flags != expected.flags
        || recorded.shape_class != expected.shape_class
        || recorded.policy_id != expected.policy_id
    {
        return Err(request_id_conflict(true));
    }
    if let Some(recorded_name) = image_builds.lookup_job_name(recorded_job_id, effective_tenant_id)
        && recorded_name.as_deref() != expected_name
    {
        return Err(request_id_conflict(true));
    }
    let recorded_spec_id = BlobId::new(recorded.blob_tag, recorded.spec_digest);
    let recorded_spec = match ImageBuildSpec::load(specs.blob_store().as_ref(), &recorded_spec_id) {
        Ok(s) => s,
        Err(ImageError::Blob(
            err @ (BlobError::Io(_)
            | BlobError::HttpStatus { .. }
            | BlobError::DurabilityNotMet(_)
            | BlobError::Unauthorized(_)
            | BlobError::InvalidConfig(_)),
        )) => return Err(blob_store_unavailable(&err)),
        Err(_) => return Err(request_id_conflict(true)),
    };
    if !specs_match_ignoring_cache(&recorded_spec, expected_spec) {
        return Err(request_id_conflict(true));
    }
    Ok(())
}

fn put_blob_idempotent(
    store: &dyn rvisor_blob::BlobStore,
    id: &BlobId,
    bytes: &[u8],
) -> Result<(), BlobError> {
    match store.get(id) {
        Ok(stored) if stored == bytes => Ok(()),
        Ok(_) | Err(BlobError::NotFound(_)) => store.put(id, bytes).map(drop),
        Err(err) => Err(err),
    }
}

pub(crate) fn blob_store_unavailable(_err: &BlobError) -> HttpResponse {
    HttpResponse::error(
        true,
        503,
        "Service Unavailable",
        "blob_store_unavailable",
        "blob store temporarily unavailable",
    )
}

#[cfg(test)]
#[path = "image_builds_test.rs"]
mod tests;
