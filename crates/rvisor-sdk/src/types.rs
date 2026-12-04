use std::collections::BTreeMap;
use std::collections::hash_map::RandomState;
use std::fmt;
use std::hash::{BuildHasher, Hasher};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use rvisor_protocol::constraints::{
    AttachTargetKind, AttachTicketRequest, AttachTicketResponse, GpuRequirement, GuestArch,
    GuestOs, JobSchedulingConstraints, ResourceRange, fields as constraint_fields, from_f32_score,
    vcpus_f32_to_millis,
};
use rvisor_protocol::{
    Attempt, Digest, ExitReason, JobId, JobRuntime, JobTier, PlacementEpoch, PreemptionOutcome,
    RequestId, ShapeClassId, WorkerId, format_worker_id, parse_worker_id,
};

use crate::error::{Error, Result};
use crate::json::{JsonNumber, JsonObject, JsonValue};

/// Canonical API URL environment variable.
pub const ENV_API_URL: &str = "RVISOR_API_URL";
/// First fallback API URL environment variable.
pub const ENV_GATEWAY_URL: &str = "RVISOR_GATEWAY_URL";
/// Second fallback API URL environment variable.
pub const ENV_PLATFORM_GATEWAY_URL: &str = "RVISOR_PLATFORM_GATEWAY_URL";
/// Optional API key environment variable sent as `Authorization: Bearer <key>`.
pub const ENV_API_KEY: &str = "RVISOR_API_KEY";
/// File holding the API key, read when `RVISOR_API_KEY` is unset.
pub const ENV_API_KEY_FILE: &str = "RVISOR_API_KEY_FILE";
/// Optional `rvrp://host:port` / `rvrps://host:port` endpoint for the sandbox lifecycle calls.
pub const ENV_RPC_URL: &str = "RVISOR_RPC_URL";
/// PEM CA certificate file trusted for `rvrps://` (TLS 1.3).
pub const ENV_RPC_CA_CERT: &str = "RVISOR_RPC_CA_CERT";
/// TLS server name for `rvrps://` (defaults to the URL host).
pub const ENV_RPC_SERVER_NAME: &str = "RVISOR_RPC_SERVER_NAME";

/// Parse the text form of a [`JobId`] (`job-` and 16 characters), with the codec's refusal as
/// [`Error::InvalidInput`].
pub fn parse_job_id(input: &str) -> Result<JobId> {
    input
        .parse::<JobId>()
        .map_err(|err| Error::InvalidInput(format!("invalid job_id: {err}")))
}

fn worker_id_from_text(text: &str) -> Result<WorkerId> {
    parse_worker_id(text).map_err(|e| Error::Protocol(format!("invalid worker_id `{text}`: {e}")))
}

fn worker_id_from_json(value: &JsonValue) -> Result<WorkerId> {
    let text = value
        .as_str()
        .ok_or_else(|| Error::Protocol("invalid `worker_id`: expected string".into()))?;
    worker_id_from_text(text)
}

/// Lowercase hex encoding for arbitrary byte slices.
pub fn encode_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

/// Decode a fixed-length hex string into an array of `N` bytes.
pub fn decode_hex<const N: usize>(input: &str, field: &str) -> Result<[u8; N]> {
    let trimmed = input.trim();
    let expected = N * 2;
    if trimmed.len() != expected {
        return Err(Error::InvalidInput(format!(
            "{field} must be {expected} hex characters, got {}",
            trimmed.len()
        )));
    }
    let bytes = trimmed.as_bytes();
    let mut out = [0u8; N];
    for i in 0..N {
        let hi = hex_nibble(bytes[i * 2])
            .ok_or_else(|| Error::InvalidInput(format!("{field} contains non-hex character")))?;
        let lo = hex_nibble(bytes[i * 2 + 1])
            .ok_or_else(|| Error::InvalidInput(format!("{field} contains non-hex character")))?;
        out[i] = (hi << 4) | lo;
    }
    Ok(out)
}

fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Parse a 32-character hex [`RequestId`].
pub fn parse_request_id(input: &str) -> Result<RequestId> {
    decode_hex::<16>(input, "request_id")
}

/// Parse a 64-character hex [`Digest`].
pub fn parse_digest(input: &str) -> Result<Digest> {
    decode_hex::<32>(input, "digest")
}

/// Validate a non-zero 64-hex-character snapshot manifest digest for path interpolation
/// (`DELETE /v1/snapshots/<manifest_hex64>`).
///
/// Rejects empty strings, path separators/traversal (`/` or `..`), whitespace, non-hex characters,
/// wrong lengths, and the all-zero digest before any HTTP request is issued.
pub fn validate_snapshot_manifest_digest(input: &str) -> Result<String> {
    if input.is_empty() {
        return Err(Error::InvalidInput(
            "manifest_digest must not be empty".into(),
        ));
    }
    if input.contains('/') || input.contains('\\') || input.contains("..") {
        return Err(Error::InvalidInput(format!(
            "invalid manifest_digest `{input}`: path separators and traversal are not allowed"
        )));
    }
    if input.len() != 64 || !input.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(Error::InvalidInput(format!(
            "invalid manifest_digest `{input}`: expected 64 hex chars"
        )));
    }
    let digest = decode_hex::<32>(input, "manifest_digest")?;
    if digest == [0u8; 32] {
        return Err(Error::InvalidInput(
            "manifest_digest must be non-zero".into(),
        ));
    }
    Ok(encode_hex(&digest))
}

/// Generate a fresh 16-byte [`RequestId`] for idempotent create/fork calls.
///
/// Uses `/dev/urandom` when available, falling back to high-entropy time, PID,
/// monotonic counter, and `std::collections::hash_map::RandomState` mixing.
pub fn generate_request_id() -> RequestId {
    #[cfg(unix)]
    {
        use std::fs::File;
        use std::io::Read;
        if let Ok(mut f) = File::open("/dev/urandom") {
            let mut buf = [0u8; 16];
            if f.read_exact(&mut buf).is_ok() {
                return buf;
            }
        }
    }

    static COUNTER: AtomicU64 = AtomicU64::new(1);
    let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let pid = u64::from(std::process::id());

    let mut h1 = RandomState::new().build_hasher();
    h1.write_u64(seq);
    h1.write_u128(nanos);
    h1.write_u64(pid);
    let a = splitmix64(h1.finish() ^ (nanos as u64));

    let mut h2 = RandomState::new().build_hasher();
    h2.write_u64(a);
    h2.write_u64(seq.wrapping_mul(0x9E37_79B9_7F4A_7C15));
    let b = splitmix64(h2.finish() ^ ((nanos >> 64) as u64));

    let mut out = [0u8; 16];
    out[0..8].copy_from_slice(&a.to_le_bytes());
    out[8..16].copy_from_slice(&b.to_le_bytes());
    out
}

fn splitmix64(mut x: u64) -> u64 {
    x = x.wrapping_add(0x9E37_79B9_7F4A_7C15);
    x = (x ^ (x >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    x ^ (x >> 31)
}

/// Create, clone, or resume mode for `POST /v1/sandboxes` and `RVRP` `CreateSandbox`/`RestoreSandbox`.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq, Hash)]
pub enum CreateMode {
    #[default]
    Create,
    Clone,
    Resume,
}

impl From<rvisor_protocol::CreateMode> for CreateMode {
    fn from(mode: rvisor_protocol::CreateMode) -> Self {
        match mode {
            rvisor_protocol::CreateMode::Create => Self::Create,
            rvisor_protocol::CreateMode::Resume => Self::Resume,
        }
    }
}

/// Convert [`CreateMode`] to its wire string.
pub const fn create_mode_str(mode: CreateMode) -> &'static str {
    match mode {
        CreateMode::Create => "create",
        CreateMode::Clone => "clone",
        CreateMode::Resume => "resume",
    }
}

/// Parse [`CreateMode`] from its wire string.
pub fn parse_create_mode(s: &str) -> Result<CreateMode> {
    match s.trim().to_ascii_lowercase().as_str() {
        "create" => Ok(CreateMode::Create),
        "clone" => Ok(CreateMode::Clone),
        "resume" => Ok(CreateMode::Resume),
        other => Err(Error::InvalidInput(format!(
            "invalid mode `{other}`: expected `create`, `clone`, or `resume`"
        ))),
    }
}

/// Convert [`JobRuntime`] to its wire string.
pub const fn job_runtime_str(runtime: JobRuntime) -> &'static str {
    runtime.as_str()
}

/// Parse [`JobRuntime`] from its wire string (`"rvisor"`, `"bare"`, or `"vivid"`).
pub fn parse_job_runtime(s: &str) -> Result<JobRuntime> {
    match s.trim().to_ascii_lowercase().as_str() {
        "rvisor" => Ok(JobRuntime::Rvisor),
        "bare" => Ok(JobRuntime::Bare),
        "vivid" => Ok(JobRuntime::Vivid),
        other => Err(Error::InvalidInput(format!(
            "invalid runtime `{other}`: expected `rvisor`, `bare`, or `vivid`"
        ))),
    }
}

/// Convert [`JobTier`] to its wire string.
pub const fn job_tier_str(tier: JobTier) -> &'static str {
    match tier {
        JobTier::OnDemand => "on-demand",
        JobTier::Spot => "spot",
        JobTier::Batch => "batch",
    }
}

/// Parse [`JobTier`] from its wire string.
pub fn parse_job_tier(s: &str) -> Result<JobTier> {
    match s.trim().to_ascii_lowercase().as_str() {
        "on-demand" => Ok(JobTier::OnDemand),
        "spot" => Ok(JobTier::Spot),
        "batch" => Ok(JobTier::Batch),
        other => Err(Error::InvalidInput(format!(
            "invalid tier `{other}`: expected `on-demand`, `spot` or `batch`"
        ))),
    }
}

/// Convert [`PreemptionOutcome`] to its wire string.
pub const fn preemption_outcome_str(outcome: PreemptionOutcome) -> &'static str {
    match outcome {
        PreemptionOutcome::Move => "move",
        PreemptionOutcome::Stop => "stop",
        PreemptionOutcome::Terminate => "terminate",
    }
}

/// Parse [`PreemptionOutcome`] from its wire string.
pub fn parse_preemption_outcome(s: &str) -> Result<PreemptionOutcome> {
    match s.trim().to_ascii_lowercase().as_str() {
        "move" => Ok(PreemptionOutcome::Move),
        "stop" => Ok(PreemptionOutcome::Stop),
        "terminate" => Ok(PreemptionOutcome::Terminate),
        other => Err(Error::InvalidInput(format!(
            "invalid preemption_outcome `{other}`: expected `move`, `stop`, or `terminate`"
        ))),
    }
}

/// Convert [`ExitReason`] to its wire string.
pub const fn exit_reason_str(reason: ExitReason) -> &'static str {
    match reason {
        ExitReason::Exited => "exited",
        ExitReason::Signaled => "signaled",
        ExitReason::Moved => "moved",
        ExitReason::Killed => "killed",
        ExitReason::Failed => "failed",
    }
}

/// Parse [`ExitReason`] from its wire string.
pub fn parse_exit_reason(s: &str) -> Result<ExitReason> {
    match s.trim().to_ascii_lowercase().as_str() {
        "exited" => Ok(ExitReason::Exited),
        "signaled" => Ok(ExitReason::Signaled),
        "moved" => Ok(ExitReason::Moved),
        "killed" => Ok(ExitReason::Killed),
        "failed" => Ok(ExitReason::Failed),
        other => Err(Error::Protocol(format!("unknown exit reason `{other}`"))),
    }
}

/// Response from `GET /healthz`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct HealthResponse {
    pub status: String,
}

impl HealthResponse {
    pub fn is_ok(&self) -> bool {
        self.status.eq_ignore_ascii_case("ok")
    }

    pub fn to_json_value(&self) -> JsonValue {
        let mut obj = JsonObject::new();
        obj.insert("status".into(), JsonValue::String(self.status.clone()));
        JsonValue::Object(obj)
    }
}

/// Version metadata returned by `GET /v1/version`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ApiVersionInfo {
    pub binary_version: u64,
    pub binary_version_tag: String,
    pub protocol_version: Option<u64>,
    pub record_version: Option<u64>,
    /// Value of the `X-Rvisor-Binary-Version` response header, if present.
    pub header_tag: Option<String>,
}

impl ApiVersionInfo {
    pub fn from_json_value(val: &JsonValue, header_tag: Option<String>) -> Result<Self> {
        let obj = val
            .as_object()
            .ok_or_else(|| Error::Protocol("expected JSON object for `/v1/version`".into()))?;
        let binary_version = obj
            .get(constraint_fields::BINARY_VERSION)
            .and_then(JsonValue::as_u64)
            .ok_or_else(|| {
                Error::Protocol("missing or invalid `binary_version` in `/v1/version`".into())
            })?;
        let binary_version_tag = obj
            .get(constraint_fields::BINARY_VERSION_TAG)
            .and_then(JsonValue::as_str)
            .ok_or_else(|| {
                Error::Protocol("missing or invalid `binary_version_tag` in `/v1/version`".into())
            })?
            .to_owned();
        let protocol_version = obj.get("protocol_version").and_then(JsonValue::as_u64);
        let record_version = obj.get("record_version").and_then(JsonValue::as_u64);
        Ok(Self {
            binary_version,
            binary_version_tag,
            protocol_version,
            record_version,
            header_tag,
        })
    }

    /// Parse a plain-text `/v1/version` response such as `"v1\n"`.
    pub fn from_text(text: &str, header_tag: Option<String>) -> Result<Self> {
        let tag = text.trim();
        let num_str = tag.strip_prefix('v').ok_or_else(|| {
            Error::Protocol(format!(
                "invalid plain-text `/v1/version` payload `{tag}`: expected `v<N>`"
            ))
        })?;
        if num_str.is_empty() || !num_str.bytes().all(|b| b.is_ascii_digit()) {
            return Err(Error::Protocol(format!(
                "invalid plain-text `/v1/version` payload `{tag}`: expected `v<N>`"
            )));
        }
        let binary_version = num_str.parse::<u64>().map_err(|_| {
            Error::Protocol(format!(
                "invalid binary version number in `/v1/version` payload `{tag}`"
            ))
        })?;
        Ok(Self {
            binary_version,
            binary_version_tag: tag.to_owned(),
            protocol_version: None,
            record_version: None,
            header_tag,
        })
    }

    pub fn to_json_value(&self) -> JsonValue {
        let mut obj = JsonObject::new();
        obj.insert(
            constraint_fields::BINARY_VERSION.into(),
            JsonValue::from(self.binary_version),
        );
        obj.insert(
            constraint_fields::BINARY_VERSION_TAG.into(),
            JsonValue::from(self.binary_version_tag.as_str()),
        );
        if let Some(v) = self.protocol_version {
            obj.insert("protocol_version".into(), JsonValue::from(v));
        }
        if let Some(v) = self.record_version {
            obj.insert("record_version".into(), JsonValue::from(v));
        }
        JsonValue::Object(obj)
    }
}

/// Serialize an [`AttachTicketRequest`] to the canonical JSON body for
/// `POST /v1/sandboxes/<id>/attach-ticket`.
pub fn attach_ticket_request_to_json(req: &AttachTicketRequest) -> JsonValue {
    let mut obj = JsonObject::new();
    obj.insert(
        constraint_fields::ATTACH_KIND.into(),
        JsonValue::from(req.kind.as_str()),
    );
    obj.insert(
        constraint_fields::ATTACH_OFFSET.into(),
        JsonValue::from(req.offset),
    );
    obj.insert(
        constraint_fields::ATTACH_KILL_ON_CLOSE.into(),
        JsonValue::from(req.kill_on_close),
    );
    JsonValue::Object(obj)
}

/// Parse and validate an [`AttachTicketResponse`] from JSON returned by
/// `POST /v1/sandboxes/<id>/attach-ticket`.
pub fn attach_ticket_response_from_json(val: &JsonValue) -> Result<AttachTicketResponse> {
    let obj = val
        .as_object()
        .ok_or_else(|| Error::Protocol("expected JSON object for attach-ticket response".into()))?;
    let ticket = obj
        .get(constraint_fields::ATTACH_TICKET)
        .and_then(JsonValue::as_str)
        .ok_or_else(|| Error::Protocol("missing or invalid `ticket`".into()))?
        .to_owned();
    let target_addr = obj
        .get(constraint_fields::ATTACH_TARGET_ADDR)
        .and_then(JsonValue::as_str)
        .ok_or_else(|| Error::Protocol("missing or invalid `target_addr`".into()))?
        .to_owned();
    let target_kind_str = obj
        .get(constraint_fields::ATTACH_TARGET_KIND)
        .and_then(JsonValue::as_str)
        .ok_or_else(|| Error::Protocol("missing or invalid `target_kind`".into()))?;
    let target_kind = AttachTargetKind::parse(target_kind_str)
        .map_err(|e| Error::Protocol(format!("invalid `target_kind`: {e}")))?;
    let session_id = obj
        .get(constraint_fields::ATTACH_SESSION_ID)
        .and_then(JsonValue::as_str)
        .ok_or_else(|| Error::Protocol("missing or invalid `session_id`".into()))?
        .to_owned();
    let expires_at_unix_ms = obj
        .get(constraint_fields::ATTACH_EXPIRES_AT_UNIX_MS)
        .and_then(JsonValue::as_u64)
        .ok_or_else(|| Error::Protocol("missing or invalid `expires_at_unix_ms`".into()))?;
    let fallback_attach_url = obj
        .get(constraint_fields::ATTACH_FALLBACK_ATTACH_URL)
        .and_then(JsonValue::as_str)
        .ok_or_else(|| Error::Protocol("missing or invalid `fallback_attach_url`".into()))?
        .to_owned();

    let resp = AttachTicketResponse {
        ticket,
        target_addr,
        target_kind,
        session_id,
        expires_at_unix_ms,
        fallback_attach_url,
    };
    resp.validate()
        .map_err(|e| Error::Protocol(e.to_string()))?;
    Ok(resp)
}

/// Request payload for `POST /v1/sandboxes` and `RVRP` `CreateSandbox` / `RestoreSandbox`.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct CreateSandboxRequest {
    pub request_id: Option<RequestId>,
    pub mode: CreateMode,
    /// Isolation runtime (`rvisor`, `bare`, or `vivid`). `vivid` runs a VM with no network in this
    /// slice and is refused by APIs that do not enable Vivid yet.
    pub runtime: Option<JobRuntime>,
    pub job_id: Option<JobId>,
    pub manifest_digest: Option<Digest>,
    pub spec_digest: Option<Digest>,
    pub image_digest: Option<Digest>,
    pub image: Option<String>,
    /// Inline-spec command argv (requires `image`; server composes `ColdBootSpec`, PR #409).
    pub argv: Option<Vec<String>>,
    /// Inline-spec environment variables (`KEY` -> `VALUE`, serialized as JSON object).
    pub env: Option<BTreeMap<String, String>>,
    /// Inline-spec guest terminal flag (`true` allocates a guest pty in the warden).
    pub tty: Option<bool>,
    pub tier: JobTier,
    pub within_ms: Option<u64>,
    pub preemption_outcome: Option<PreemptionOutcome>,
    pub cpu_millis: Option<u32>,
    pub memory_mib: Option<u32>,
    pub shape_class: Option<ShapeClassId>,
    pub deadline_unix_ms: Option<u64>,
    pub wait_ready: Option<bool>,
    pub name: Option<String>,
    /// Canonical `#794` scheduling constraints and resource bounds.
    pub constraints: Option<JobSchedulingConstraints>,
}

impl CreateSandboxRequest {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn clone_from(manifest_digest: Digest) -> Self {
        Self {
            mode: CreateMode::Clone,
            manifest_digest: Some(manifest_digest),
            ..Self::default()
        }
    }

    pub fn resume(job_id: JobId) -> Self {
        Self {
            mode: CreateMode::Resume,
            job_id: Some(job_id),
            ..Self::default()
        }
    }

    pub fn resume_from(job_id: JobId, manifest_digest: Digest) -> Self {
        Self {
            mode: CreateMode::Resume,
            job_id: Some(job_id),
            manifest_digest: Some(manifest_digest),
            ..Self::default()
        }
    }

    pub fn with_request_id(mut self, request_id: RequestId) -> Self {
        self.request_id = Some(request_id);
        self
    }

    pub fn with_mode(mut self, mode: CreateMode) -> Self {
        self.mode = mode;
        self
    }

    /// Set the isolation runtime (`rvisor`, `bare`, or `vivid`).
    ///
    /// `JobRuntime::Vivid` runs a VM with no network in this slice and is refused by APIs that do
    /// not enable Vivid yet.
    pub fn with_runtime(mut self, runtime: JobRuntime) -> Self {
        self.runtime = Some(runtime);
        self
    }

    pub fn with_job_id(mut self, job_id: JobId) -> Self {
        self.job_id = Some(job_id);
        self
    }

    pub fn with_manifest_digest(mut self, digest: Digest) -> Self {
        self.manifest_digest = Some(digest);
        self
    }

    pub fn with_spec_digest(mut self, digest: Digest) -> Self {
        self.spec_digest = Some(digest);
        self
    }

    pub fn with_image_digest(mut self, digest: Digest) -> Self {
        self.image_digest = Some(digest);
        self
    }

    pub fn with_image(mut self, image: impl Into<String>) -> Self {
        self.image = Some(image.into());
        self
    }

    pub fn with_argv<I, S>(mut self, argv: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.argv = Some(argv.into_iter().map(Into::into).collect());
        self
    }

    pub fn with_env(mut self, env: BTreeMap<String, String>) -> Self {
        self.env = Some(env);
        self
    }

    pub fn with_env_var(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.env
            .get_or_insert_with(BTreeMap::new)
            .insert(key.into(), value.into());
        self
    }

    pub fn with_tty(mut self, tty: bool) -> Self {
        self.tty = Some(tty);
        self
    }

    pub fn with_tier(mut self, tier: JobTier) -> Self {
        self.tier = tier;
        self
    }

    pub fn with_within_ms(mut self, within_ms: u64) -> Self {
        self.within_ms = Some(within_ms);
        self
    }

    pub fn with_preemption_outcome(mut self, outcome: PreemptionOutcome) -> Self {
        self.preemption_outcome = Some(outcome);
        self
    }

    pub fn with_cpu_millis(mut self, cpu_millis: u32) -> Self {
        self.cpu_millis = Some(cpu_millis);
        self
    }

    pub fn with_memory_mib(mut self, memory_mib: u32) -> Self {
        self.memory_mib = Some(memory_mib);
        self
    }

    pub fn with_shape_class(mut self, shape_class: ShapeClassId) -> Self {
        self.shape_class = Some(shape_class);
        self
    }

    pub fn with_deadline_unix_ms(mut self, deadline_unix_ms: u64) -> Self {
        self.deadline_unix_ms = Some(deadline_unix_ms);
        self
    }

    pub fn with_wait_ready(mut self, wait_ready: bool) -> Self {
        self.wait_ready = Some(wait_ready);
        self
    }

    pub fn with_name(mut self, name: impl Into<String>) -> Self {
        self.name = Some(name.into());
        self
    }

    pub fn with_constraints(mut self, constraints: JobSchedulingConstraints) -> Self {
        self.constraints = Some(constraints);
        self
    }

    pub fn with_arch(mut self, arch: GuestArch) -> Self {
        self.constraints
            .get_or_insert_with(JobSchedulingConstraints::default)
            .arch = Some(arch);
        self
    }

    pub fn with_os(mut self, os: GuestOs) -> Self {
        self.constraints
            .get_or_insert_with(JobSchedulingConstraints::default)
            .os = os;
        self
    }

    pub fn with_cpu_caps<I, S>(mut self, caps: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.constraints
            .get_or_insert_with(JobSchedulingConstraints::default)
            .cpu_caps = caps.into_iter().map(Into::into).collect();
        self
    }

    pub fn with_cpu_perf(mut self, score: f32) -> Self {
        let hundredths = from_f32_score(score).unwrap_or(0);
        self.constraints
            .get_or_insert_with(JobSchedulingConstraints::default)
            .cpu_perf = Some(hundredths);
        self
    }

    pub fn with_cpu_class(mut self, cpu_class: impl Into<String>) -> Self {
        self.constraints
            .get_or_insert_with(JobSchedulingConstraints::default)
            .cpu_class = Some(cpu_class.into());
        self
    }

    pub fn with_gpu(mut self, gpu: GpuRequirement) -> Self {
        self.constraints
            .get_or_insert_with(JobSchedulingConstraints::default)
            .gpu = Some(gpu);
        self
    }

    pub fn with_region(mut self, region: impl Into<String>) -> Self {
        self.constraints
            .get_or_insert_with(JobSchedulingConstraints::default)
            .region = Some(region.into());
        self
    }

    pub fn with_vcpus(mut self, vcpus: f32) -> Self {
        let millis = vcpus_f32_to_millis(vcpus).unwrap_or(0);
        let c = self
            .constraints
            .get_or_insert_with(JobSchedulingConstraints::default);
        if c.vcpus_millis.limit == c.vcpus_millis.requested {
            c.vcpus_millis = ResourceRange::fixed(millis);
        } else {
            c.vcpus_millis.requested = millis;
        }
        self
    }

    pub fn with_vcpus_limit(mut self, vcpus_limit: f32) -> Self {
        let millis = vcpus_f32_to_millis(vcpus_limit).unwrap_or(0);
        self.constraints
            .get_or_insert_with(JobSchedulingConstraints::default)
            .vcpus_millis
            .limit = millis;
        self
    }

    pub fn with_ram_mib(mut self, ram_mib: u64) -> Self {
        let c = self
            .constraints
            .get_or_insert_with(JobSchedulingConstraints::default);
        if c.ram_mib.limit == c.ram_mib.requested {
            c.ram_mib = ResourceRange::fixed(ram_mib);
        } else {
            c.ram_mib.requested = ram_mib;
        }
        self
    }

    pub fn with_ram_mib_limit(mut self, ram_mib_limit: u64) -> Self {
        self.constraints
            .get_or_insert_with(JobSchedulingConstraints::default)
            .ram_mib
            .limit = ram_mib_limit;
        self
    }

    pub fn with_disk_mib(mut self, disk_mib: u64) -> Self {
        self.constraints
            .get_or_insert_with(JobSchedulingConstraints::default)
            .disk_mib = disk_mib;
        self
    }

    pub fn with_sensitive(mut self, sensitive: bool) -> Self {
        self.constraints
            .get_or_insert_with(JobSchedulingConstraints::default)
            .sensitive = sensitive;
        self
    }

    pub fn validate(&self) -> Result<()> {
        if matches!(self.mode, CreateMode::Clone) && self.manifest_digest.is_none() {
            return Err(Error::InvalidInput(
                "manifest_digest is required when mode is `clone`".into(),
            ));
        }
        if matches!(self.mode, CreateMode::Resume) && self.job_id.is_none() {
            return Err(Error::InvalidInput(
                "job_id is required when mode is `resume`".into(),
            ));
        }
        if self.within_ms.is_some() && self.tier != JobTier::Batch {
            return Err(Error::InvalidInput(
                "`within_ms` is only valid when tier is `batch`".into(),
            ));
        }
        let inline = self.argv.is_some() || self.env.is_some() || self.tty.is_some();
        if inline {
            if self.image.as_deref().is_none_or(|s| s.trim().is_empty()) {
                return Err(Error::InvalidInput(
                    "`image` is required when `argv`, `env`, or `tty` is set".into(),
                ));
            }
            if self.spec_digest.is_some()
                || self.manifest_digest.is_some()
                || matches!(self.mode, CreateMode::Resume)
            {
                return Err(Error::InvalidInput(
                    "`argv`/`env`/`tty` cannot be combined with `spec_digest`, `manifest_digest`, or `mode=resume`".into(),
                ));
            }
        }
        if let Some(ref c) = self.constraints {
            if self.cpu_millis.is_some() || self.memory_mib.is_some() {
                return Err(Error::InvalidInput(
                    "cannot specify legacy `cpu_millis` or `memory_mib` together with `constraints`"
                        .into(),
                ));
            }
            c.validate()
                .map_err(|e| Error::InvalidInput(e.to_string()))?;
        }
        Ok(())
    }

    pub fn to_json_value(&self, request_id: RequestId) -> Result<JsonValue> {
        self.validate()?;

        let mut obj = JsonObject::new();
        obj.insert(
            "request_id".into(),
            JsonValue::from(encode_hex(&request_id)),
        );
        obj.insert("mode".into(), JsonValue::from(create_mode_str(self.mode)));
        if let Some(rt) = self.runtime {
            obj.insert("runtime".into(), JsonValue::from(job_runtime_str(rt)));
        }
        if let Some(id) = self.job_id {
            obj.insert("job_id".into(), JsonValue::from(id.to_string()));
        }
        if let Some(d) = self.manifest_digest {
            obj.insert("manifest_digest".into(), JsonValue::from(encode_hex(&d)));
        }
        if let Some(d) = self.spec_digest {
            obj.insert("spec_digest".into(), JsonValue::from(encode_hex(&d)));
        }
        if let Some(d) = self.image_digest {
            obj.insert("image_digest".into(), JsonValue::from(encode_hex(&d)));
        }
        if let Some(ref img) = self.image {
            obj.insert("image".into(), JsonValue::from(img.as_str()));
        }
        if let Some(ref argv) = self.argv {
            obj.insert(
                "argv".into(),
                JsonValue::Array(argv.iter().map(|s| JsonValue::from(s.as_str())).collect()),
            );
        }
        if let Some(ref env) = self.env {
            let mut env_obj = JsonObject::new();
            for (k, v) in env {
                env_obj.insert(k.clone(), JsonValue::from(v.as_str()));
            }
            obj.insert("env".into(), JsonValue::Object(env_obj));
        }
        if let Some(tty) = self.tty {
            obj.insert("tty".into(), JsonValue::from(tty));
        }
        obj.insert("tier".into(), JsonValue::from(job_tier_str(self.tier)));
        if let Some(v) = self.within_ms {
            obj.insert("within_ms".into(), JsonValue::from(v));
        }
        if let Some(p) = self.preemption_outcome {
            obj.insert(
                "preemption_outcome".into(),
                JsonValue::from(preemption_outcome_str(p)),
            );
        }
        if let Some(v) = self.cpu_millis {
            obj.insert("cpu_millis".into(), JsonValue::from(v));
        }
        if let Some(v) = self.memory_mib {
            obj.insert("memory_mib".into(), JsonValue::from(v));
        }
        if let Some(v) = self.shape_class {
            obj.insert("shape_class".into(), JsonValue::from(v));
        }
        if let Some(v) = self.deadline_unix_ms {
            obj.insert("deadline_unix_ms".into(), JsonValue::from(v));
        }
        if let Some(v) = self.wait_ready {
            obj.insert("wait_ready".into(), JsonValue::from(v));
        }
        if let Some(ref name) = self.name {
            obj.insert("name".into(), JsonValue::from(name.as_str()));
        }
        if let Some(ref c) = self.constraints {
            if let Some(arch) = c.arch {
                obj.insert(
                    constraint_fields::ARCH.into(),
                    JsonValue::from(arch.as_str()),
                );
            }
            obj.insert(constraint_fields::OS.into(), JsonValue::from(c.os.as_str()));
            if !c.cpu_caps.is_empty() {
                obj.insert(
                    constraint_fields::CPU_CAPS.into(),
                    JsonValue::Array(
                        c.cpu_caps
                            .iter()
                            .map(|s| JsonValue::from(s.as_str()))
                            .collect(),
                    ),
                );
            }
            if let Some(perf) = c.cpu_perf {
                obj.insert(
                    constraint_fields::CPU_PERF.into(),
                    JsonValue::Number(JsonNumber::Float(f64::from(perf) / 100.0)),
                );
            }
            if let Some(ref cls) = c.cpu_class {
                obj.insert(
                    constraint_fields::CPU_CLASS.into(),
                    JsonValue::from(cls.as_str()),
                );
            }
            if let Some(ref gpu) = c.gpu {
                let mut gpu_obj = JsonObject::new();
                gpu_obj.insert(
                    constraint_fields::GPU_KIND.into(),
                    JsonValue::from(gpu.kind.as_str()),
                );
                gpu_obj.insert(
                    constraint_fields::GPU_COUNT.into(),
                    JsonValue::from(u64::from(gpu.count)),
                );
                obj.insert(constraint_fields::GPU.into(), JsonValue::Object(gpu_obj));
            }
            if let Some(ref region) = c.region {
                obj.insert(
                    constraint_fields::REGION.into(),
                    JsonValue::from(region.as_str()),
                );
            }
            obj.insert(
                constraint_fields::VCPUS.into(),
                JsonValue::Number(JsonNumber::Float(
                    f64::from(c.vcpus_millis.requested) / 1000.0,
                )),
            );
            if c.vcpus_millis.is_burstable() {
                obj.insert(
                    constraint_fields::VCPUS_LIMIT.into(),
                    JsonValue::Number(JsonNumber::Float(f64::from(c.vcpus_millis.limit) / 1000.0)),
                );
            }
            obj.insert(
                constraint_fields::RAM_MIB.into(),
                JsonValue::from(c.ram_mib.requested),
            );
            if c.ram_mib.is_burstable() {
                obj.insert(
                    constraint_fields::RAM_MIB_LIMIT.into(),
                    JsonValue::from(c.ram_mib.limit),
                );
            }
            obj.insert(
                constraint_fields::DISK_MIB.into(),
                JsonValue::from(c.disk_mib),
            );
            if c.sensitive {
                obj.insert(constraint_fields::SENSITIVE.into(), JsonValue::from(true));
            }
        }
        Ok(JsonValue::Object(obj))
    }
}

/// Terminal exit information for a sandbox.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SandboxExit {
    pub reason: ExitReason,
    pub exit_code: i32,
    pub exited_at_unix_ms: u64,
    pub exit_count: u64,
}

impl SandboxExit {
    pub fn to_json_value(&self) -> JsonValue {
        let mut obj = JsonObject::new();
        obj.insert(
            "reason".into(),
            JsonValue::from(exit_reason_str(self.reason)),
        );
        obj.insert("exit_code".into(), JsonValue::from(self.exit_code));
        obj.insert(
            "exited_at_unix_ms".into(),
            JsonValue::from(self.exited_at_unix_ms),
        );
        obj.insert("exit_count".into(), JsonValue::from(self.exit_count));
        JsonValue::Object(obj)
    }

    pub fn from_json_value(val: &JsonValue) -> Result<Self> {
        let obj = val
            .as_object()
            .ok_or_else(|| Error::Protocol("expected JSON object for `exit`".into()))?;
        let reason = match obj.get("reason").and_then(JsonValue::as_str) {
            Some(s) => parse_exit_reason(s)?,
            None => ExitReason::Exited,
        };
        let exit_code = obj
            .get("exit_code")
            .and_then(JsonValue::as_i64)
            .and_then(|v| i32::try_from(v).ok())
            .ok_or_else(|| Error::Protocol("missing or invalid `exit.exit_code`".into()))?;
        let exited_at_unix_ms = obj
            .get("exited_at_unix_ms")
            .and_then(JsonValue::as_u64)
            .unwrap_or(0);
        let exit_count = obj
            .get("exit_count")
            .and_then(JsonValue::as_u64)
            .unwrap_or(1);
        Ok(Self {
            reason,
            exit_code,
            exited_at_unix_ms,
            exit_count,
        })
    }
}

/// Sandbox representation returned by create, get, list, and fork endpoints.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SandboxInfo {
    pub job_id: JobId,
    pub state: String,
    /// Isolation runtime (`rvisor`, `bare`, or `vivid`), if reported by the server.
    pub runtime: Option<JobRuntime>,
    pub worker_id: Option<WorkerId>,
    pub attempt: Option<Attempt>,
    pub epoch: Option<PlacementEpoch>,
    pub control_endpoint: Option<String>,
    pub tier: Option<JobTier>,
    pub batch_start_deadline_unix_ms: Option<u64>,
    pub preemption_outcome: Option<PreemptionOutcome>,
    pub image: Option<String>,
    pub region: Option<String>,
    pub spec_digest: Option<Digest>,
    /// Latest stop-snapshot 64-hex manifest digest recorded for this sandbox, if any.
    pub last_snapshot: Option<String>,
    pub exit: Option<SandboxExit>,
}

impl SandboxInfo {
    /// The job id in its text form (`job-` and 16 characters).
    pub fn id_string(&self) -> String {
        self.job_id.to_string()
    }

    /// Returns `true` if this sandbox is in the `stopped` (resumable) state.
    pub fn is_stopped(&self) -> bool {
        self.state.eq_ignore_ascii_case("stopped")
    }

    /// Returns `true` if this sandbox has reached an actual exit state (`exited` or `failed`).
    pub fn is_exited(&self) -> bool {
        self.exit.is_some()
            || self.state.eq_ignore_ascii_case("exited")
            || self.state.eq_ignore_ascii_case("failed")
    }

    /// Returns `true` if the sandbox's region is in confirmed blackout (`region_blackout`).
    pub fn is_region_blackout(&self) -> bool {
        self.state.eq_ignore_ascii_case("region_blackout")
    }

    /// Returns `true` if the sandbox is reported as `missing`.
    pub fn is_missing(&self) -> bool {
        self.state.eq_ignore_ascii_case("missing")
    }

    /// Returns `true` if the sandbox is unavailable due to `region_blackout` or `missing` state.
    pub fn is_unavailable(&self) -> bool {
        self.is_region_blackout() || self.is_missing()
    }

    /// Returns `true` if the sandbox has reached a terminal state (`exited`, `failed`, or `missing`).
    pub fn is_terminal(&self) -> bool {
        self.is_exited() || self.is_missing()
    }

    pub fn to_json_value(&self) -> JsonValue {
        let mut obj = JsonObject::new();
        obj.insert("job_id".into(), JsonValue::from(self.id_string()));
        obj.insert("state".into(), JsonValue::from(self.state.as_str()));
        if let Some(rt) = self.runtime {
            obj.insert("runtime".into(), JsonValue::from(job_runtime_str(rt)));
        }
        if let Some(w) = self.worker_id {
            obj.insert(
                "worker_id".into(),
                JsonValue::from(format_worker_id(w).to_string()),
            );
        }
        if let Some(a) = self.attempt {
            obj.insert("attempt".into(), JsonValue::from(a.0));
        }
        if let Some(e) = self.epoch {
            obj.insert("epoch".into(), JsonValue::from(e.0));
        }
        if let Some(ref ep) = self.control_endpoint {
            obj.insert("control_endpoint".into(), JsonValue::from(ep.as_str()));
        }
        if let Some(t) = self.tier {
            obj.insert("tier".into(), JsonValue::from(job_tier_str(t)));
        }
        if let Some(ms) = self.batch_start_deadline_unix_ms {
            obj.insert("batch_start_deadline_unix_ms".into(), JsonValue::from(ms));
        }
        if let Some(p) = self.preemption_outcome {
            obj.insert(
                "preemption_outcome".into(),
                JsonValue::from(preemption_outcome_str(p)),
            );
        }
        if let Some(ref img) = self.image {
            obj.insert("image".into(), JsonValue::from(img.as_str()));
        }
        if let Some(ref region) = self.region {
            obj.insert("region".into(), JsonValue::from(region.as_str()));
        }
        if let Some(d) = self.spec_digest {
            obj.insert("spec_digest".into(), JsonValue::from(encode_hex(&d)));
        }
        if let Some(ref snap) = self.last_snapshot {
            obj.insert("last_snapshot".into(), JsonValue::from(snap.as_str()));
        }
        if let Some(ref exit) = self.exit {
            obj.insert("exit".into(), exit.to_json_value());
        }
        JsonValue::Object(obj)
    }

    pub fn from_json_value(val: &JsonValue) -> Result<Self> {
        let obj = val
            .as_object()
            .ok_or_else(|| Error::Protocol("expected JSON object for sandbox".into()))?;
        let id_str = obj
            .get("job_id")
            .and_then(JsonValue::as_str)
            .ok_or_else(|| Error::Protocol("missing `job_id` in sandbox response".into()))?;
        let job_id = parse_job_id(id_str)
            .map_err(|e| Error::Protocol(format!("invalid job_id `{id_str}`: {e}")))?;
        let state = obj
            .get("state")
            .and_then(JsonValue::as_str)
            .unwrap_or("unknown")
            .to_owned();
        let runtime = match obj.get("runtime") {
            None | Some(JsonValue::Null) => None,
            Some(JsonValue::String(s)) => {
                Some(parse_job_runtime(s).map_err(|e| Error::Protocol(e.to_string()))?)
            }
            Some(_) => {
                return Err(Error::Protocol(
                    "invalid `runtime` in sandbox response: expected string".into(),
                ));
            }
        };
        let worker_id = match obj.get("worker_id") {
            None | Some(JsonValue::Null) => None,
            Some(v) => Some(worker_id_from_json(v)?),
        };
        let attempt = obj
            .get("attempt")
            .and_then(JsonValue::as_u64)
            .and_then(|v| u32::try_from(v).ok())
            .map(Attempt);
        let epoch = obj
            .get("epoch")
            .and_then(JsonValue::as_u64)
            .map(PlacementEpoch);
        let control_endpoint = obj
            .get("control_endpoint")
            .and_then(JsonValue::as_str)
            .map(ToOwned::to_owned);
        let tier = match obj.get("tier").and_then(JsonValue::as_str) {
            Some(s) => Some(parse_job_tier(s).map_err(|e| Error::Protocol(e.to_string()))?),
            None => None,
        };
        let batch_start_deadline_unix_ms = obj
            .get("batch_start_deadline_unix_ms")
            .and_then(JsonValue::as_u64);
        let preemption_outcome = match obj.get("preemption_outcome").and_then(JsonValue::as_str) {
            Some(s) => {
                Some(parse_preemption_outcome(s).map_err(|e| Error::Protocol(e.to_string()))?)
            }
            None => None,
        };
        let image = obj
            .get("image")
            .and_then(JsonValue::as_str)
            .map(ToOwned::to_owned);
        let region = obj
            .get("region")
            .and_then(JsonValue::as_str)
            .map(ToOwned::to_owned);
        let spec_digest = match obj.get("spec_digest").and_then(JsonValue::as_str) {
            Some(s) if !s.is_empty() => {
                Some(parse_digest(s).map_err(|e| Error::Protocol(e.to_string()))?)
            }
            _ => None,
        };
        let last_snapshot = match obj.get("last_snapshot") {
            None | Some(JsonValue::Null) => None,
            Some(JsonValue::String(s)) if s.trim().is_empty() => None,
            Some(JsonValue::String(s)) => {
                let d = parse_digest(s).map_err(|e| Error::Protocol(e.to_string()))?;
                Some(encode_hex(&d))
            }
            Some(_) => {
                return Err(Error::Protocol(
                    "invalid `last_snapshot` in sandbox response: expected 64-hex string".into(),
                ));
            }
        };
        let exit = match obj.get("exit") {
            Some(v) if !v.is_null() => Some(SandboxExit::from_json_value(v)?),
            _ => None,
        };
        Ok(Self {
            job_id,
            state,
            runtime,
            worker_id,
            attempt,
            epoch,
            control_endpoint,
            tier,
            batch_start_deadline_unix_ms,
            preemption_outcome,
            image,
            region,
            spec_digest,
            last_snapshot,
            exit,
        })
    }

    /// Parse step-0 plain-text `key=value\n` representation.
    pub fn from_kv_text(text: &str) -> Result<Self> {
        let map = parse_kv_lines(text);
        let id_str = map.get("job_id").ok_or_else(|| {
            Error::Protocol("missing `job_id=` in plain-text sandbox response".into())
        })?;
        let job_id = parse_job_id(id_str)
            .map_err(|e| Error::Protocol(format!("invalid job_id `{id_str}`: {e}")))?;
        let state = map
            .get("state")
            .cloned()
            .unwrap_or_else(|| "unknown".to_owned());
        let runtime = match map.get("runtime") {
            Some(s) => Some(parse_job_runtime(s).map_err(|e| Error::Protocol(e.to_string()))?),
            None => None,
        };
        let worker_id = map
            .get("worker_id")
            .map(|s| worker_id_from_text(s))
            .transpose()?;
        let attempt = map
            .get("attempt")
            .and_then(|s| s.parse::<u32>().ok())
            .map(Attempt);
        let epoch = map
            .get("epoch")
            .and_then(|s| s.parse::<u64>().ok())
            .map(PlacementEpoch);
        let control_endpoint = map.get("control_endpoint").cloned();
        let tier = match map.get("tier") {
            Some(s) => Some(parse_job_tier(s).map_err(|e| Error::Protocol(e.to_string()))?),
            None => None,
        };
        let batch_start_deadline_unix_ms = map
            .get("batch_start_deadline_unix_ms")
            .and_then(|s| s.parse::<u64>().ok());
        let preemption_outcome = match map.get("preemption_outcome") {
            Some(s) => {
                Some(parse_preemption_outcome(s).map_err(|e| Error::Protocol(e.to_string()))?)
            }
            None => None,
        };
        let image = map.get("image").cloned();
        let region = map.get("region").cloned();
        let spec_digest = match map.get("spec_digest") {
            Some(s) if !s.is_empty() => {
                Some(parse_digest(s).map_err(|e| Error::Protocol(e.to_string()))?)
            }
            _ => None,
        };
        let last_snapshot = match map.get("last_snapshot") {
            Some(s) if !s.trim().is_empty() => {
                let d = parse_digest(s).map_err(|e| Error::Protocol(e.to_string()))?;
                Some(encode_hex(&d))
            }
            _ => None,
        };

        let exit = if let Some(code_str) = map.get("exit_code") {
            let exit_code = code_str.parse::<i32>().map_err(|_| {
                Error::Protocol(format!(
                    "invalid exit_code `{code_str}` in plain-text response"
                ))
            })?;
            let reason = match map.get("exit_reason") {
                Some(r) => parse_exit_reason(r)?,
                None => ExitReason::Exited,
            };
            let exited_at_unix_ms = map
                .get("exited_at_unix_ms")
                .and_then(|s| s.parse::<u64>().ok())
                .unwrap_or(0);
            let exit_count = map
                .get("exit_count")
                .and_then(|s| s.parse::<u64>().ok())
                .unwrap_or(1);
            Some(SandboxExit {
                reason,
                exit_code,
                exited_at_unix_ms,
                exit_count,
            })
        } else {
            None
        };

        Ok(Self {
            job_id,
            state,
            runtime,
            worker_id,
            attempt,
            epoch,
            control_endpoint,
            tier,
            batch_start_deadline_unix_ms,
            preemption_outcome,
            image,
            region,
            spec_digest,
            last_snapshot,
            exit,
        })
    }

    /// Format as step-0 plain-text `key=value\n` lines.
    pub fn to_kv_text(&self) -> String {
        use std::fmt::Write as _;
        let mut out = String::new();
        let _ = writeln!(out, "job_id={}", self.id_string());
        let _ = writeln!(out, "state={}", self.state);
        if let Some(rt) = self.runtime {
            let _ = writeln!(out, "runtime={}", job_runtime_str(rt));
        }
        if let Some(w) = self.worker_id {
            let _ = writeln!(out, "worker_id={}", format_worker_id(w));
        }
        if let Some(a) = self.attempt {
            let _ = writeln!(out, "attempt={}", a.0);
        }
        if let Some(e) = self.epoch {
            let _ = writeln!(out, "epoch={}", e.0);
        }
        if let Some(ref ep) = self.control_endpoint {
            let _ = writeln!(out, "control_endpoint={ep}");
        }
        if let Some(t) = self.tier {
            let _ = writeln!(out, "tier={}", job_tier_str(t));
        }
        if let Some(ms) = self.batch_start_deadline_unix_ms {
            let _ = writeln!(out, "batch_start_deadline_unix_ms={ms}");
        }
        if let Some(p) = self.preemption_outcome {
            let _ = writeln!(out, "preemption_outcome={}", preemption_outcome_str(p));
        }
        if let Some(ref img) = self.image {
            let _ = writeln!(out, "image={img}");
        }
        if let Some(ref region) = self.region {
            let _ = writeln!(out, "region={region}");
        }
        if let Some(d) = self.spec_digest {
            let _ = writeln!(out, "spec_digest={}", encode_hex(&d));
        }
        if let Some(ref snap) = self.last_snapshot {
            let _ = writeln!(out, "last_snapshot={snap}");
        }
        if let Some(ref exit) = self.exit {
            let _ = writeln!(out, "exit_reason={}", exit_reason_str(exit.reason));
            let _ = writeln!(out, "exit_code={}", exit.exit_code);
            let _ = writeln!(out, "exited_at_unix_ms={}", exit.exited_at_unix_ms);
            let _ = writeln!(out, "exit_count={}", exit.exit_count);
        }
        out
    }
}

/// Outcome returned by `POST /v1/sandboxes/<id>/terminate`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum TerminateOutcome {
    Delivered,
    AlreadyExited,
    Other(String),
}

impl TerminateOutcome {
    pub fn as_str(&self) -> &str {
        match self {
            Self::Delivered => "delivered",
            Self::AlreadyExited => "already_exited",
            Self::Other(s) => s.as_str(),
        }
    }

    pub fn parse(s: &str) -> Self {
        match s.trim().to_ascii_lowercase().as_str() {
            "delivered" => Self::Delivered,
            "already_exited" => Self::AlreadyExited,
            _ => Self::Other(s.trim().to_owned()),
        }
    }
}

/// Response from `POST /v1/sandboxes/<id>/terminate`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TerminateResponse {
    pub job_id: JobId,
    pub status: TerminateOutcome,
}

impl TerminateResponse {
    pub fn to_json_value(&self) -> JsonValue {
        let mut obj = JsonObject::new();
        obj.insert("job_id".into(), JsonValue::from(self.job_id.to_string()));
        obj.insert("status".into(), JsonValue::from(self.status.as_str()));
        JsonValue::Object(obj)
    }

    pub fn from_json_value(val: &JsonValue, fallback_id: JobId) -> Result<Self> {
        let obj = val
            .as_object()
            .ok_or_else(|| Error::Protocol("expected JSON object for terminate response".into()))?;
        let job_id = match obj.get("job_id").and_then(JsonValue::as_str) {
            Some(s) => parse_job_id(s).map_err(|e| Error::Protocol(e.to_string()))?,
            None => fallback_id,
        };
        let status = match obj.get("status").and_then(JsonValue::as_str) {
            Some(s) => TerminateOutcome::parse(s),
            None => TerminateOutcome::Delivered,
        };
        Ok(Self { job_id, status })
    }
}

/// Worker summary returned by `GET /v1/workers`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct WorkerInfo {
    pub worker_id: WorkerId,
    pub state: String,
    pub endpoint: Option<String>,
    pub arch: Option<String>,
    pub reclaimable: Option<bool>,
    pub draining: Option<bool>,
    pub region_id: Option<String>,
    pub az_id: Option<String>,
    pub vpc_id: Option<String>,
    pub cpus: Option<u32>,
    pub mem_mb: Option<u64>,
    pub cpu_millis_total: Option<u32>,
    pub cpu_millis_available: Option<u32>,
    pub memory_mib_total: Option<u32>,
    pub memory_mib_available: Option<u32>,
    pub active_jobs: Option<u32>,
    pub capacity: Option<u32>,
    pub lease_term: Option<u64>,
    pub identity: Option<String>,
}

impl WorkerInfo {
    pub fn to_json_value(&self) -> JsonValue {
        let mut obj = JsonObject::new();
        obj.insert(
            "worker_id".into(),
            JsonValue::from(format_worker_id(self.worker_id).to_string()),
        );
        obj.insert("state".into(), JsonValue::from(self.state.as_str()));
        if let Some(ref v) = self.endpoint {
            obj.insert("endpoint".into(), JsonValue::from(v.as_str()));
        }
        if let Some(ref v) = self.arch {
            obj.insert("arch".into(), JsonValue::from(v.as_str()));
        }
        if let Some(v) = self.reclaimable {
            obj.insert("reclaimable".into(), JsonValue::from(v));
        }
        if let Some(v) = self.draining {
            obj.insert("draining".into(), JsonValue::from(v));
        }
        if let Some(ref v) = self.region_id {
            obj.insert("region_id".into(), JsonValue::from(v.as_str()));
        }
        if let Some(ref v) = self.az_id {
            obj.insert("az_id".into(), JsonValue::from(v.as_str()));
        }
        if let Some(ref v) = self.vpc_id {
            obj.insert("vpc_id".into(), JsonValue::from(v.as_str()));
        }
        if let Some(v) = self.cpus {
            obj.insert("cpus".into(), JsonValue::from(v));
        }
        if let Some(v) = self.mem_mb {
            obj.insert("mem_mb".into(), JsonValue::from(v));
        }
        if let Some(v) = self.cpu_millis_total {
            obj.insert("cpu_millis_total".into(), JsonValue::from(v));
        }
        if let Some(v) = self.cpu_millis_available {
            obj.insert("cpu_millis_available".into(), JsonValue::from(v));
        }
        if let Some(v) = self.memory_mib_total {
            obj.insert("memory_mib_total".into(), JsonValue::from(v));
        }
        if let Some(v) = self.memory_mib_available {
            obj.insert("memory_mib_available".into(), JsonValue::from(v));
        }
        if let Some(v) = self.active_jobs {
            obj.insert("active_jobs".into(), JsonValue::from(v));
        }
        if let Some(v) = self.capacity {
            obj.insert("capacity".into(), JsonValue::from(v));
        }
        if let Some(v) = self.lease_term {
            obj.insert("lease_term".into(), JsonValue::from(v));
        }
        if let Some(ref v) = self.identity {
            obj.insert("identity".into(), JsonValue::from(v.as_str()));
        }
        JsonValue::Object(obj)
    }

    pub fn from_json_value(val: &JsonValue) -> Result<Self> {
        let obj = val
            .as_object()
            .ok_or_else(|| Error::Protocol("expected JSON object for worker".into()))?;
        let worker_id = obj
            .get("worker_id")
            .or_else(|| obj.get("id"))
            .ok_or_else(|| Error::Protocol("missing `worker_id` in worker object".into()))
            .and_then(worker_id_from_json)?;
        let state = obj
            .get("state")
            .and_then(JsonValue::as_str)
            .unwrap_or("ready")
            .to_owned();
        let endpoint = obj
            .get("endpoint")
            .or_else(|| obj.get("addr"))
            .or_else(|| obj.get("listen_addr"))
            .and_then(JsonValue::as_str)
            .map(ToOwned::to_owned);
        let arch = obj
            .get("arch")
            .and_then(JsonValue::as_str)
            .map(ToOwned::to_owned);
        let reclaimable = obj.get("reclaimable").and_then(JsonValue::as_bool);
        let draining = obj.get("draining").and_then(JsonValue::as_bool);
        let region_id = obj
            .get("region_id")
            .and_then(JsonValue::as_str)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);
        let az_id = obj
            .get("az_id")
            .and_then(JsonValue::as_str)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);
        let vpc_id = obj
            .get("vpc_id")
            .and_then(JsonValue::as_str)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);
        let cpus = obj
            .get("cpus")
            .and_then(JsonValue::as_u64)
            .and_then(|v| u32::try_from(v).ok());
        let mem_mb = obj.get("mem_mb").and_then(JsonValue::as_u64);
        let cpu_millis_total = obj
            .get("cpu_millis_total")
            .or_else(|| obj.get("cpu_millis"))
            .and_then(JsonValue::as_u64)
            .and_then(|v| u32::try_from(v).ok());
        let cpu_millis_available = obj
            .get("cpu_millis_available")
            .and_then(JsonValue::as_u64)
            .and_then(|v| u32::try_from(v).ok());
        let memory_mib_total = obj
            .get("memory_mib_total")
            .or_else(|| obj.get("memory_mib"))
            .and_then(JsonValue::as_u64)
            .and_then(|v| u32::try_from(v).ok());
        let memory_mib_available = obj
            .get("memory_mib_available")
            .and_then(JsonValue::as_u64)
            .and_then(|v| u32::try_from(v).ok());
        let active_jobs = obj
            .get("active_jobs")
            .and_then(JsonValue::as_u64)
            .and_then(|v| u32::try_from(v).ok());
        let capacity = obj
            .get("capacity")
            .and_then(JsonValue::as_u64)
            .and_then(|v| u32::try_from(v).ok());
        let lease_term = obj.get("lease_term").and_then(JsonValue::as_u64);
        let identity = obj
            .get("identity")
            .and_then(JsonValue::as_str)
            .map(ToOwned::to_owned);

        Ok(Self {
            worker_id,
            state,
            endpoint,
            arch,
            reclaimable,
            draining,
            region_id,
            az_id,
            vpc_id,
            cpus,
            mem_mb,
            cpu_millis_total,
            cpu_millis_available,
            memory_mib_total,
            memory_mib_available,
            active_jobs,
            capacity,
            lease_term,
            identity,
        })
    }
}

/// Request payload for `POST /v1/sandboxes/<id>/exec` (M2+).
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ExecRequest {
    pub cmd: Vec<String>,
    pub env: BTreeMap<String, String>,
    pub workdir: Option<String>,
    pub timeout_ms: Option<u64>,
    pub snapshot: bool,
}

impl ExecRequest {
    pub fn new(cmd: impl IntoIterator<Item = impl Into<String>>) -> Self {
        Self {
            cmd: cmd.into_iter().map(Into::into).collect(),
            ..Self::default()
        }
    }

    pub fn with_env(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.env.insert(key.into(), value.into());
        self
    }

    pub fn with_workdir(mut self, workdir: impl Into<String>) -> Self {
        self.workdir = Some(workdir.into());
        self
    }

    pub fn with_timeout_ms(mut self, timeout_ms: u64) -> Self {
        self.timeout_ms = Some(timeout_ms);
        self
    }

    pub fn with_snapshot(mut self, snapshot: bool) -> Self {
        self.snapshot = snapshot;
        self
    }

    pub fn to_json_value(&self) -> Result<JsonValue> {
        if self.cmd.is_empty() {
            return Err(Error::InvalidInput("exec `cmd` must not be empty".into()));
        }
        if let Some(ms) = self.timeout_ms
            && !(1..=rvisor_protocol::MAX_EXEC_TIMEOUT_MS).contains(&ms)
        {
            return Err(Error::InvalidInput(format!(
                "exec `timeout_ms` must be between 1 and {}, got {ms}",
                rvisor_protocol::MAX_EXEC_TIMEOUT_MS
            )));
        }
        let mut obj = JsonObject::new();
        obj.insert(
            "cmd".into(),
            JsonValue::Array(self.cmd.iter().cloned().map(JsonValue::String).collect()),
        );
        let mut env_obj = JsonObject::new();
        for (k, v) in &self.env {
            env_obj.insert(k.clone(), JsonValue::String(v.clone()));
        }
        obj.insert("env".into(), JsonValue::Object(env_obj));
        obj.insert(
            "workdir".into(),
            match &self.workdir {
                Some(w) => JsonValue::String(w.clone()),
                None => JsonValue::Null,
            },
        );
        obj.insert(
            "timeout_ms".into(),
            match self.timeout_ms {
                Some(ms) => JsonValue::from(ms),
                None => JsonValue::Null,
            },
        );
        obj.insert("snapshot".into(), JsonValue::Bool(self.snapshot));
        Ok(JsonValue::Object(obj))
    }
}

/// Response from `POST /v1/sandboxes/<id>/exec` (M2+).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ExecResponse {
    pub exit_code: i32,
    pub stdout: String,
    pub stderr: String,
    pub snapshot_id: Option<String>,
    pub timeout_ms: Option<u64>,
}

impl ExecResponse {
    pub fn to_json_value(&self) -> JsonValue {
        let mut obj = JsonObject::new();
        obj.insert("exit_code".into(), JsonValue::from(self.exit_code));
        obj.insert("stdout".into(), JsonValue::from(self.stdout.as_str()));
        obj.insert("stderr".into(), JsonValue::from(self.stderr.as_str()));
        obj.insert(
            "snapshot_id".into(),
            match &self.snapshot_id {
                Some(id) => JsonValue::String(id.clone()),
                None => JsonValue::Null,
            },
        );
        if let Some(ms) = self.timeout_ms {
            obj.insert("timeout_ms".into(), JsonValue::from(ms));
        }
        JsonValue::Object(obj)
    }

    pub fn from_json_value(val: &JsonValue) -> Result<Self> {
        let obj = val
            .as_object()
            .ok_or_else(|| Error::Protocol("expected JSON object for exec response".into()))?;
        let exit_code = obj
            .get("exit_code")
            .and_then(JsonValue::as_i64)
            .and_then(|v| i32::try_from(v).ok())
            .ok_or_else(|| {
                Error::Protocol("missing or invalid `exit_code` in exec response".into())
            })?;
        let stdout = obj
            .get("stdout")
            .and_then(JsonValue::as_str)
            .unwrap_or("")
            .to_owned();
        let stderr = obj
            .get("stderr")
            .and_then(JsonValue::as_str)
            .unwrap_or("")
            .to_owned();
        let snapshot_id = obj
            .get("snapshot_id")
            .and_then(JsonValue::as_str)
            .map(ToOwned::to_owned);
        let timeout_ms = obj.get("timeout_ms").and_then(JsonValue::as_u64);
        Ok(Self {
            exit_code,
            stdout,
            stderr,
            snapshot_id,
            timeout_ms,
        })
    }
}

/// Snapshot mode for `POST /v1/sandboxes/<id>/snapshot` (M2+).
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq, Hash)]
pub enum SnapshotMode {
    #[default]
    Stop,
    Fork,
    Template,
    Pass,
}

impl SnapshotMode {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Stop => "stop",
            Self::Fork => "fork",
            Self::Template => "template",
            Self::Pass => "pass",
        }
    }

    pub fn parse(s: &str) -> Result<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "stop" => Ok(Self::Stop),
            "fork" => Ok(Self::Fork),
            "template" => Ok(Self::Template),
            "pass" => Ok(Self::Pass),
            other => Err(Error::InvalidInput(format!(
                "invalid snapshot mode `{other}`: expected `stop`, `fork`, `template`, or `pass`"
            ))),
        }
    }
}

/// Request payload for `POST /v1/sandboxes/<id>/snapshot`.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct SnapshotRequest {
    pub mode: SnapshotMode,
}

impl SnapshotRequest {
    pub fn new(mode: SnapshotMode) -> Self {
        Self { mode }
    }

    pub fn to_json_value(&self) -> JsonValue {
        let mut obj = JsonObject::new();
        obj.insert("mode".into(), JsonValue::from(self.mode.as_str()));
        JsonValue::Object(obj)
    }
}

/// Response from `POST /v1/sandboxes/<id>/snapshot` or `RVRP` `SnapshotSandbox`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SnapshotResponse {
    pub job_id: Option<JobId>,
    pub mode: Option<SnapshotMode>,
    pub snapshot_id: String,
    pub manifest_digest: String,
    pub captured_parts: Option<u8>,
}

impl SnapshotResponse {
    pub fn to_json_value(&self) -> JsonValue {
        let mut obj = JsonObject::new();
        if let Some(id) = self.job_id {
            obj.insert("job_id".into(), JsonValue::from(id.to_string()));
        }
        if let Some(mode) = self.mode {
            obj.insert("mode".into(), JsonValue::from(mode.as_str()));
        }
        obj.insert(
            "snapshot_id".into(),
            JsonValue::from(self.snapshot_id.as_str()),
        );
        obj.insert(
            "manifest_digest".into(),
            JsonValue::from(self.manifest_digest.as_str()),
        );
        if let Some(parts) = self.captured_parts {
            obj.insert("captured_parts".into(), JsonValue::from(u64::from(parts)));
        }
        JsonValue::Object(obj)
    }

    pub fn from_json_value(val: &JsonValue) -> Result<Self> {
        let obj = val
            .as_object()
            .ok_or_else(|| Error::Protocol("expected JSON object for snapshot response".into()))?;
        let job_id = match obj.get("job_id").and_then(JsonValue::as_str) {
            Some(s) => Some(parse_job_id(s).map_err(|e| Error::Protocol(e.to_string()))?),
            None => None,
        };
        let mode = match obj.get("mode").and_then(JsonValue::as_str) {
            Some(s) => Some(SnapshotMode::parse(s).map_err(|e| Error::Protocol(e.to_string()))?),
            None => None,
        };
        let manifest_digest = obj
            .get("manifest_digest")
            .and_then(JsonValue::as_str)
            .ok_or_else(|| {
                Error::Protocol("missing `manifest_digest` in snapshot response".into())
            })?
            .to_owned();
        let snapshot_id = obj
            .get("snapshot_id")
            .and_then(JsonValue::as_str)
            .map(ToOwned::to_owned)
            .unwrap_or_else(|| manifest_digest.clone());
        let captured_parts = match obj.get("captured_parts") {
            Some(v) if !v.is_null() => Some(
                v.as_u64()
                    .and_then(|n| u8::try_from(n).ok())
                    .ok_or_else(|| {
                        Error::Protocol("invalid `captured_parts` in snapshot response".into())
                    })?,
            ),
            _ => None,
        };
        Ok(Self {
            job_id,
            mode,
            snapshot_id,
            manifest_digest,
            captured_parts,
        })
    }

    /// Parse plain-text `key=value\n` snapshot response.
    pub fn from_kv_text(text: &str) -> Result<Self> {
        let map = parse_kv_lines(text);
        let job_id = match map.get("job_id") {
            Some(s) => Some(parse_job_id(s).map_err(|e| Error::Protocol(e.to_string()))?),
            None => None,
        };
        let mode = match map.get("mode") {
            Some(s) => Some(SnapshotMode::parse(s).map_err(|e| Error::Protocol(e.to_string()))?),
            None => None,
        };
        let manifest_digest = map.get("manifest_digest").cloned().ok_or_else(|| {
            Error::Protocol("missing `manifest_digest=` in plain-text snapshot response".into())
        })?;
        let snapshot_id = map
            .get("snapshot_id")
            .cloned()
            .unwrap_or_else(|| manifest_digest.clone());
        let captured_parts = match map.get("captured_parts") {
            Some(s) => Some(s.parse::<u8>().map_err(|_| {
                Error::Protocol(format!(
                    "invalid `captured_parts` `{s}` in plain-text snapshot response"
                ))
            })?),
            None => None,
        };
        Ok(Self {
            job_id,
            mode,
            snapshot_id,
            manifest_digest,
            captured_parts,
        })
    }

    /// Format as plain-text `key=value\n` lines.
    pub fn to_kv_text(&self) -> String {
        use std::fmt::Write as _;
        let mut out = String::new();
        if let Some(id) = self.job_id {
            let _ = writeln!(out, "job_id={}", id);
        }
        if let Some(mode) = self.mode {
            let _ = writeln!(out, "mode={}", mode.as_str());
        }
        let _ = writeln!(out, "snapshot_id={}", self.snapshot_id);
        let _ = writeln!(out, "manifest_digest={}", self.manifest_digest);
        if let Some(parts) = self.captured_parts {
            let _ = writeln!(out, "captured_parts={parts}");
        }
        out
    }
}

/// Response from control-plane `DELETE /v1/snapshots/<manifest_hex64>` (Issue #402).
///
/// Distinct from [`crate::registry::DeleteSnapshotResponse`], which models the registry's
/// `DELETE /v1/snapshots/<id>` payload (`{"deleted":true,"snapshot_id":"..."}`).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ApiDeletedSnapshot {
    pub deleted: bool,
    pub manifest_digest: String,
}

impl ApiDeletedSnapshot {
    pub fn to_json_value(&self) -> JsonValue {
        let mut obj = JsonObject::new();
        obj.insert("deleted".into(), JsonValue::from(self.deleted));
        obj.insert(
            "manifest_digest".into(),
            JsonValue::from(self.manifest_digest.as_str()),
        );
        JsonValue::Object(obj)
    }

    pub fn from_json_value(val: &JsonValue) -> Result<Self> {
        let obj = val.as_object().ok_or_else(|| {
            Error::Protocol("expected JSON object for delete snapshot response".into())
        })?;
        let deleted = obj
            .get("deleted")
            .and_then(JsonValue::as_bool)
            .ok_or_else(|| {
                Error::Protocol("missing `deleted` in delete snapshot response".into())
            })?;
        let raw_digest = obj
            .get("manifest_digest")
            .and_then(JsonValue::as_str)
            .ok_or_else(|| {
                Error::Protocol("missing `manifest_digest` in delete snapshot response".into())
            })?;
        let digest = parse_digest(raw_digest).map_err(|e| Error::Protocol(e.to_string()))?;
        Ok(Self {
            deleted,
            manifest_digest: encode_hex(&digest),
        })
    }

    /// Parse plain-text `deleted <manifest_hex64>\n` response returned when `Accept` is not JSON.
    pub fn from_text(text: &str) -> Result<Self> {
        let trimmed = text.trim();
        let rest = trimmed.strip_prefix("deleted ").ok_or_else(|| {
            Error::Protocol(format!(
                "unexpected plain-text delete snapshot response: `{trimmed}`"
            ))
        })?;
        let digest = parse_digest(rest.trim()).map_err(|e| Error::Protocol(e.to_string()))?;
        Ok(Self {
            deleted: true,
            manifest_digest: encode_hex(&digest),
        })
    }
}

/// Request payload for `POST /v1/sandboxes/<id>/fork` (M3+).
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ForkRequest {
    pub request_id: Option<RequestId>,
    pub tier: Option<JobTier>,
    pub preemption_outcome: Option<PreemptionOutcome>,
    pub wait_ready: Option<bool>,
}

impl ForkRequest {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_request_id(mut self, request_id: RequestId) -> Self {
        self.request_id = Some(request_id);
        self
    }

    pub fn with_tier(mut self, tier: JobTier) -> Self {
        self.tier = Some(tier);
        self
    }

    pub fn with_preemption_outcome(mut self, outcome: PreemptionOutcome) -> Self {
        self.preemption_outcome = Some(outcome);
        self
    }

    pub fn with_wait_ready(mut self, wait_ready: bool) -> Self {
        self.wait_ready = Some(wait_ready);
        self
    }

    pub(crate) fn to_json_value(&self, request_id: RequestId) -> JsonValue {
        let mut obj = JsonObject::new();
        obj.insert(
            "request_id".into(),
            JsonValue::from(encode_hex(&request_id)),
        );
        if let Some(t) = self.tier {
            obj.insert("tier".into(), JsonValue::from(job_tier_str(t)));
        }
        if let Some(p) = self.preemption_outcome {
            obj.insert(
                "preemption_outcome".into(),
                JsonValue::from(preemption_outcome_str(p)),
            );
        }
        if let Some(w) = self.wait_ready {
            obj.insert("wait_ready".into(), JsonValue::from(w));
        }
        JsonValue::Object(obj)
    }
}

/// Polling options for [`Client::wait_for_exit`](crate::Client::wait_for_exit).
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct WaitOptions {
    pub poll_interval: Duration,
    pub timeout: Option<Duration>,
    /// When `false` (default), `wait_for_exit` returns immediately if the sandbox
    /// enters `region_blackout`. When `true`, polling continues until a terminal
    /// state (`exited`, `failed`, `missing`) or `timeout`.
    pub wait_through_blackout: bool,
}

impl Default for WaitOptions {
    fn default() -> Self {
        Self {
            poll_interval: Duration::from_millis(50),
            timeout: None,
            wait_through_blackout: false,
        }
    }
}

impl WaitOptions {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_poll_interval(mut self, poll_interval: Duration) -> Self {
        self.poll_interval = poll_interval;
        self
    }

    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = Some(timeout);
        self
    }

    pub fn wait_through_blackout(mut self, wait_through_blackout: bool) -> Self {
        self.wait_through_blackout = wait_through_blackout;
        self
    }
}

/// Read-only `/v1/frontend/sandboxes` summary counters (Issue #98 / M5 C2/C8).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FrontendSandboxesSummary {
    pub total: u64,
    pub pending: u64,
    pub placed: u64,
    pub running: u64,
    pub exited: u64,
    pub region_blackout: u64,
    pub missing: u64,
    pub shard_count: u32,
}

impl Default for FrontendSandboxesSummary {
    fn default() -> Self {
        Self {
            total: 0,
            pending: 0,
            placed: 0,
            running: 0,
            exited: 0,
            region_blackout: 0,
            missing: 0,
            shard_count: 1,
        }
    }
}

impl FrontendSandboxesSummary {
    pub fn to_json_value(&self) -> JsonValue {
        let mut obj = JsonObject::new();
        obj.insert("total".into(), JsonValue::from(self.total));
        obj.insert("pending".into(), JsonValue::from(self.pending));
        obj.insert("placed".into(), JsonValue::from(self.placed));
        obj.insert("running".into(), JsonValue::from(self.running));
        obj.insert("exited".into(), JsonValue::from(self.exited));
        obj.insert(
            "region_blackout".into(),
            JsonValue::from(self.region_blackout),
        );
        obj.insert("missing".into(), JsonValue::from(self.missing));
        obj.insert("shard_count".into(), JsonValue::from(self.shard_count));
        JsonValue::Object(obj)
    }

    pub fn from_json_value(val: &JsonValue) -> Result<Self> {
        let obj = val.as_object().ok_or_else(|| {
            Error::Protocol("expected JSON object for frontend sandboxes summary".into())
        })?;
        Ok(Self {
            total: obj.get("total").and_then(JsonValue::as_u64).unwrap_or(0),
            pending: obj.get("pending").and_then(JsonValue::as_u64).unwrap_or(0),
            placed: obj.get("placed").and_then(JsonValue::as_u64).unwrap_or(0),
            running: obj.get("running").and_then(JsonValue::as_u64).unwrap_or(0),
            exited: obj.get("exited").and_then(JsonValue::as_u64).unwrap_or(0),
            region_blackout: obj
                .get("region_blackout")
                .and_then(JsonValue::as_u64)
                .unwrap_or(0),
            missing: obj.get("missing").and_then(JsonValue::as_u64).unwrap_or(0),
            shard_count: obj
                .get("shard_count")
                .and_then(JsonValue::as_u64)
                .and_then(|v| u32::try_from(v).ok())
                .unwrap_or(1),
        })
    }
}

/// Sandbox display view returned by `/v1/frontend/sandboxes` and `/v1/frontend/sandboxes/<id>`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FrontendSandboxItem {
    pub info: SandboxInfo,
    pub tenant_id: Option<u64>,
    pub cpu_millis: Option<u32>,
    pub memory_mib: Option<u32>,
}

impl FrontendSandboxItem {
    pub fn to_json_value(&self) -> JsonValue {
        let mut val = self.info.to_json_value();
        if let JsonValue::Object(ref mut obj) = val {
            if let Some(tid) = self.tenant_id {
                obj.insert("tenant_id".into(), JsonValue::from(tid));
            }
            if let Some(cpu) = self.cpu_millis {
                obj.insert("cpu_millis".into(), JsonValue::from(cpu));
            }
            if let Some(mem) = self.memory_mib {
                obj.insert("memory_mib".into(), JsonValue::from(mem));
            }
        }
        val
    }

    pub fn from_json_value(val: &JsonValue) -> Result<Self> {
        let obj = val
            .as_object()
            .ok_or_else(|| Error::Protocol("expected JSON object for frontend sandbox".into()))?;
        let info = SandboxInfo::from_json_value(val)?;
        let tenant_id = obj.get("tenant_id").and_then(JsonValue::as_u64);
        let cpu_millis = obj
            .get("cpu_millis")
            .and_then(JsonValue::as_u64)
            .and_then(|v| u32::try_from(v).ok());
        let memory_mib = obj
            .get("memory_mib")
            .and_then(JsonValue::as_u64)
            .and_then(|v| u32::try_from(v).ok());
        Ok(Self {
            info,
            tenant_id,
            cpu_millis,
            memory_mib,
        })
    }
}

/// Response from `GET /v1/frontend/sandboxes`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FrontendSandboxesResponse {
    pub surface: String,
    pub sandboxes: Vec<FrontendSandboxItem>,
    pub summary: FrontendSandboxesSummary,
}

impl FrontendSandboxesResponse {
    pub fn to_json_value(&self) -> JsonValue {
        let mut obj = JsonObject::new();
        obj.insert("surface".into(), JsonValue::from(self.surface.as_str()));
        obj.insert(
            "sandboxes".into(),
            JsonValue::Array(self.sandboxes.iter().map(|s| s.to_json_value()).collect()),
        );
        obj.insert("summary".into(), self.summary.to_json_value());
        JsonValue::Object(obj)
    }

    pub fn from_json_value(val: &JsonValue) -> Result<Self> {
        let obj = val.as_object().ok_or_else(|| {
            Error::Protocol("expected JSON object for /v1/frontend/sandboxes".into())
        })?;
        let surface = obj
            .get("surface")
            .and_then(JsonValue::as_str)
            .unwrap_or("frontend_readonly_v1")
            .to_owned();
        let sandboxes = obj
            .get("sandboxes")
            .and_then(JsonValue::as_array)
            .ok_or_else(|| Error::Protocol("missing `sandboxes` array".into()))?
            .iter()
            .map(FrontendSandboxItem::from_json_value)
            .collect::<Result<Vec<_>>>()?;
        let summary = obj
            .get("summary")
            .map(FrontendSandboxesSummary::from_json_value)
            .transpose()?
            .unwrap_or_default();
        Ok(Self {
            surface,
            sandboxes,
            summary,
        })
    }
}

/// Response from `GET /v1/frontend/sandboxes/<id>`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FrontendSandboxResponse {
    pub surface: String,
    pub sandbox: FrontendSandboxItem,
}

impl FrontendSandboxResponse {
    pub fn to_json_value(&self) -> JsonValue {
        let mut val = self.sandbox.to_json_value();
        if let JsonValue::Object(ref mut obj) = val {
            obj.insert("surface".into(), JsonValue::from(self.surface.as_str()));
        }
        val
    }

    pub fn from_json_value(val: &JsonValue) -> Result<Self> {
        let obj = val.as_object().ok_or_else(|| {
            Error::Protocol("expected JSON object for /v1/frontend/sandboxes/<id>".into())
        })?;
        let surface = obj
            .get("surface")
            .and_then(JsonValue::as_str)
            .unwrap_or("frontend_readonly_v1")
            .to_owned();
        let sandbox = FrontendSandboxItem::from_json_value(val)?;
        Ok(Self { surface, sandbox })
    }
}

/// Read-only `/v1/frontend/workers` summary counters.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct FrontendWorkersSummary {
    pub total: u64,
    pub ready: u64,
    pub draining: u64,
    pub reclaimable: u64,
}

impl FrontendWorkersSummary {
    pub fn to_json_value(&self) -> JsonValue {
        let mut obj = JsonObject::new();
        obj.insert("total".into(), JsonValue::from(self.total));
        obj.insert("ready".into(), JsonValue::from(self.ready));
        obj.insert("draining".into(), JsonValue::from(self.draining));
        obj.insert("reclaimable".into(), JsonValue::from(self.reclaimable));
        JsonValue::Object(obj)
    }

    pub fn from_json_value(val: &JsonValue) -> Result<Self> {
        let obj = val.as_object().ok_or_else(|| {
            Error::Protocol("expected JSON object for frontend workers summary".into())
        })?;
        Ok(Self {
            total: obj.get("total").and_then(JsonValue::as_u64).unwrap_or(0),
            ready: obj.get("ready").and_then(JsonValue::as_u64).unwrap_or(0),
            draining: obj.get("draining").and_then(JsonValue::as_u64).unwrap_or(0),
            reclaimable: obj
                .get("reclaimable")
                .and_then(JsonValue::as_u64)
                .unwrap_or(0),
        })
    }
}

/// Response from `GET /v1/frontend/workers`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FrontendWorkersResponse {
    pub surface: String,
    pub workers: Vec<WorkerInfo>,
    pub summary: FrontendWorkersSummary,
}

impl FrontendWorkersResponse {
    pub fn to_json_value(&self) -> JsonValue {
        let mut obj = JsonObject::new();
        obj.insert("surface".into(), JsonValue::from(self.surface.as_str()));
        obj.insert(
            "workers".into(),
            JsonValue::Array(self.workers.iter().map(WorkerInfo::to_json_value).collect()),
        );
        obj.insert("summary".into(), self.summary.to_json_value());
        JsonValue::Object(obj)
    }

    pub fn from_json_value(val: &JsonValue) -> Result<Self> {
        let obj = val.as_object().ok_or_else(|| {
            Error::Protocol("expected JSON object for /v1/frontend/workers".into())
        })?;
        let surface = obj
            .get("surface")
            .and_then(JsonValue::as_str)
            .unwrap_or("frontend_readonly_v1")
            .to_owned();
        let workers = obj
            .get("workers")
            .and_then(JsonValue::as_array)
            .ok_or_else(|| Error::Protocol("missing `workers` array".into()))?
            .iter()
            .map(WorkerInfo::from_json_value)
            .collect::<Result<Vec<_>>>()?;
        let summary = obj
            .get("summary")
            .map(FrontendWorkersSummary::from_json_value)
            .transpose()?
            .unwrap_or_default();
        Ok(Self {
            surface,
            workers,
            summary,
        })
    }
}

/// Configured quota limits for one job tier (`on-demand` or `spot`).
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct TierQuotaConfig {
    pub max_concurrent_jobs: u64,
    pub max_create_rate_per_sec: u64,
    pub burst: u64,
    pub max_memory_mib: u64,
}

impl TierQuotaConfig {
    pub fn to_json_value(&self) -> JsonValue {
        let mut obj = JsonObject::new();
        obj.insert(
            "max_concurrent_jobs".into(),
            JsonValue::from(self.max_concurrent_jobs),
        );
        obj.insert(
            "max_create_rate_per_sec".into(),
            JsonValue::from(self.max_create_rate_per_sec),
        );
        obj.insert("burst".into(), JsonValue::from(self.burst));
        obj.insert(
            "max_memory_mib".into(),
            JsonValue::from(self.max_memory_mib),
        );
        JsonValue::Object(obj)
    }

    pub fn from_json_value(val: &JsonValue) -> Result<Self> {
        let obj = val
            .as_object()
            .ok_or_else(|| Error::Protocol("expected JSON object for tier quota config".into()))?;
        Ok(Self {
            max_concurrent_jobs: obj
                .get("max_concurrent_jobs")
                .and_then(JsonValue::as_u64)
                .unwrap_or(0),
            max_create_rate_per_sec: obj
                .get("max_create_rate_per_sec")
                .and_then(JsonValue::as_u64)
                .unwrap_or(0),
            burst: obj.get("burst").and_then(JsonValue::as_u64).unwrap_or(0),
            max_memory_mib: obj
                .get("max_memory_mib")
                .and_then(JsonValue::as_u64)
                .unwrap_or(0),
        })
    }
}

/// Per-shard active quota usage counters.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ShardQuotaUsage {
    pub active_jobs: u64,
    pub active_memory_mib: u64,
}

impl ShardQuotaUsage {
    pub fn to_json_value(&self) -> JsonValue {
        let mut obj = JsonObject::new();
        obj.insert("active_jobs".into(), JsonValue::from(self.active_jobs));
        obj.insert(
            "active_memory_mib".into(),
            JsonValue::from(self.active_memory_mib),
        );
        JsonValue::Object(obj)
    }

    pub fn from_json_value(val: &JsonValue) -> Result<Self> {
        let obj = val
            .as_object()
            .ok_or_else(|| Error::Protocol("expected JSON object for shard quota usage".into()))?;
        Ok(Self {
            active_jobs: obj
                .get("active_jobs")
                .and_then(JsonValue::as_u64)
                .unwrap_or(0),
            active_memory_mib: obj
                .get("active_memory_mib")
                .and_then(JsonValue::as_u64)
                .unwrap_or(0),
        })
    }
}

/// Quota configuration and live usage for one tier of a tenant.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct TierQuotaUsage {
    pub configured: TierQuotaConfig,
    pub per_shard_max_concurrent_jobs: u64,
    pub per_shard_max_memory_mib: u64,
    pub active_jobs: u64,
    pub active_memory_mib: u64,
    pub per_shard: BTreeMap<u32, ShardQuotaUsage>,
}

impl TierQuotaUsage {
    pub fn to_json_value(&self) -> JsonValue {
        let mut obj = JsonObject::new();
        obj.insert("configured".into(), self.configured.to_json_value());
        obj.insert(
            "per_shard_max_concurrent_jobs".into(),
            JsonValue::from(self.per_shard_max_concurrent_jobs),
        );
        obj.insert(
            "per_shard_max_memory_mib".into(),
            JsonValue::from(self.per_shard_max_memory_mib),
        );
        obj.insert("active_jobs".into(), JsonValue::from(self.active_jobs));
        obj.insert(
            "active_memory_mib".into(),
            JsonValue::from(self.active_memory_mib),
        );
        let mut shards = JsonObject::new();
        for (&sid, usage) in &self.per_shard {
            shards.insert(sid.to_string(), usage.to_json_value());
        }
        obj.insert("per_shard".into(), JsonValue::Object(shards));
        JsonValue::Object(obj)
    }

    pub fn from_json_value(val: &JsonValue) -> Result<Self> {
        let obj = val
            .as_object()
            .ok_or_else(|| Error::Protocol("expected JSON object for tier quota usage".into()))?;
        let configured = obj
            .get("configured")
            .map(TierQuotaConfig::from_json_value)
            .transpose()?
            .unwrap_or_default();
        let mut per_shard = BTreeMap::new();
        if let Some(shards) = obj.get("per_shard").and_then(JsonValue::as_object) {
            for (k, v) in shards {
                if let Ok(sid) = k.parse::<u32>() {
                    per_shard.insert(sid, ShardQuotaUsage::from_json_value(v)?);
                }
            }
        }
        Ok(Self {
            configured,
            per_shard_max_concurrent_jobs: obj
                .get("per_shard_max_concurrent_jobs")
                .and_then(JsonValue::as_u64)
                .unwrap_or(0),
            per_shard_max_memory_mib: obj
                .get("per_shard_max_memory_mib")
                .and_then(JsonValue::as_u64)
                .unwrap_or(0),
            active_jobs: obj
                .get("active_jobs")
                .and_then(JsonValue::as_u64)
                .unwrap_or(0),
            active_memory_mib: obj
                .get("active_memory_mib")
                .and_then(JsonValue::as_u64)
                .unwrap_or(0),
            per_shard,
        })
    }
}

/// Snapshot of one tenant's configured and active quotas from `GET /v1/frontend/quotas`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TenantQuotaSnapshot {
    pub tenant_id: u64,
    pub name: String,
    pub quota_mode: String,
    pub enabled: bool,
    pub shard_count: u32,
    pub home_shard: Option<u32>,
    pub on_demand: TierQuotaUsage,
    pub spot: TierQuotaUsage,
}

impl TenantQuotaSnapshot {
    pub fn to_json_value(&self) -> JsonValue {
        let mut obj = JsonObject::new();
        obj.insert("tenant_id".into(), JsonValue::from(self.tenant_id));
        obj.insert("name".into(), JsonValue::from(self.name.as_str()));
        obj.insert(
            "quota_mode".into(),
            JsonValue::from(self.quota_mode.as_str()),
        );
        obj.insert("enabled".into(), JsonValue::from(self.enabled));
        obj.insert("shard_count".into(), JsonValue::from(self.shard_count));
        if let Some(hs) = self.home_shard {
            obj.insert("home_shard".into(), JsonValue::from(hs));
        }
        obj.insert("on_demand".into(), self.on_demand.to_json_value());
        obj.insert("spot".into(), self.spot.to_json_value());
        JsonValue::Object(obj)
    }

    pub fn from_json_value(val: &JsonValue) -> Result<Self> {
        let obj = val.as_object().ok_or_else(|| {
            Error::Protocol("expected JSON object for tenant quota snapshot".into())
        })?;
        let tenant_id = obj
            .get("tenant_id")
            .and_then(JsonValue::as_u64)
            .ok_or_else(|| Error::Protocol("missing `tenant_id` in quota snapshot".into()))?;
        let name = obj
            .get("name")
            .and_then(JsonValue::as_str)
            .unwrap_or("default")
            .to_owned();
        let quota_mode = obj
            .get("quota_mode")
            .and_then(JsonValue::as_str)
            .unwrap_or("home_shard")
            .to_owned();
        let enabled = obj
            .get("enabled")
            .and_then(JsonValue::as_bool)
            .unwrap_or(true);
        let shard_count = obj
            .get("shard_count")
            .and_then(JsonValue::as_u64)
            .and_then(|v| u32::try_from(v).ok())
            .unwrap_or(1);
        let home_shard = obj
            .get("home_shard")
            .and_then(JsonValue::as_u64)
            .and_then(|v| u32::try_from(v).ok());
        let on_demand = obj
            .get("on_demand")
            .map(TierQuotaUsage::from_json_value)
            .transpose()?
            .unwrap_or_default();
        let spot = obj
            .get("spot")
            .map(TierQuotaUsage::from_json_value)
            .transpose()?
            .unwrap_or_default();
        Ok(Self {
            tenant_id,
            name,
            quota_mode,
            enabled,
            shard_count,
            home_shard,
            on_demand,
            spot,
        })
    }
}

/// Response from `GET /v1/frontend/quotas`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FrontendQuotasResponse {
    pub surface: String,
    pub quotas: Vec<TenantQuotaSnapshot>,
}

impl FrontendQuotasResponse {
    pub fn to_json_value(&self) -> JsonValue {
        let mut obj = JsonObject::new();
        obj.insert("surface".into(), JsonValue::from(self.surface.as_str()));
        obj.insert(
            "quotas".into(),
            JsonValue::Array(
                self.quotas
                    .iter()
                    .map(TenantQuotaSnapshot::to_json_value)
                    .collect(),
            ),
        );
        JsonValue::Object(obj)
    }

    pub fn from_json_value(val: &JsonValue) -> Result<Self> {
        let obj = val.as_object().ok_or_else(|| {
            Error::Protocol("expected JSON object for /v1/frontend/quotas".into())
        })?;
        let surface = obj
            .get("surface")
            .and_then(JsonValue::as_str)
            .unwrap_or("frontend_readonly_v1")
            .to_owned();
        let quotas = obj
            .get("quotas")
            .and_then(JsonValue::as_array)
            .ok_or_else(|| Error::Protocol("missing `quotas` array".into()))?
            .iter()
            .map(TenantQuotaSnapshot::from_json_value)
            .collect::<Result<Vec<_>>>()?;
        Ok(Self { surface, quotas })
    }
}

/// Validate a single URL path segment (such as an alias or hostname) against path/query injection.
pub fn validate_path_segment(value: &str, field: &str) -> Result<String> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return Err(Error::InvalidInput(format!("{field} must not be empty")));
    }
    if trimmed == "." || trimmed == ".." {
        return Err(Error::InvalidInput(format!(
            "{field} must not be `.` or `..`"
        )));
    }
    if trimmed
        .bytes()
        .any(|b| b <= 0x20 || b >= 0x7f || matches!(b, b'/' | b'\\' | b'?' | b'#' | b'%' | b'&'))
    {
        return Err(Error::InvalidInput(format!(
            "{field} contains forbidden URL characters: `{trimmed}`"
        )));
    }
    Ok(trimmed.to_owned())
}

// ---------------------------------------------------------------------------
// M5 Control-Plane Types: Aliases (`/v1/aliases*`), Tenants (`/v1/tenants*`),
// and Shared-Address Ingress (`/v1/ingress/*`)
// ---------------------------------------------------------------------------

/// A tenant-scoped sandbox alias binding from `/v1/aliases`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AliasBinding {
    pub alias: String,
    pub tenant_id: u64,
    pub network_id: u64,
    pub job_id: JobId,
    pub updated_at_unix_ms: u64,
}

impl AliasBinding {
    pub fn to_json_value(&self) -> JsonValue {
        let mut obj = JsonObject::new();
        obj.insert("alias".into(), JsonValue::from(self.alias.as_str()));
        obj.insert("tenant_id".into(), JsonValue::from(self.tenant_id));
        obj.insert("network_id".into(), JsonValue::from(self.network_id));
        obj.insert("job_id".into(), JsonValue::from(self.job_id.to_string()));
        obj.insert(
            "updated_at_unix_ms".into(),
            JsonValue::from(self.updated_at_unix_ms),
        );
        JsonValue::Object(obj)
    }

    pub fn from_json_value(val: &JsonValue) -> Result<Self> {
        let obj = val
            .as_object()
            .ok_or_else(|| Error::Protocol("expected JSON object for alias binding".into()))?;
        let alias = obj
            .get("alias")
            .and_then(JsonValue::as_str)
            .ok_or_else(|| Error::Protocol("missing `alias` in alias binding".into()))?
            .to_owned();
        let tenant_id = obj
            .get("tenant_id")
            .and_then(JsonValue::as_u64)
            .unwrap_or(1);
        let network_id = obj
            .get("network_id")
            .and_then(JsonValue::as_u64)
            .unwrap_or(tenant_id);
        let job_id_str = obj
            .get("job_id")
            .and_then(JsonValue::as_str)
            .ok_or_else(|| Error::Protocol("missing `job_id` in alias binding".into()))?;
        let job_id = parse_job_id(job_id_str)?;
        let updated_at_unix_ms = obj
            .get("updated_at_unix_ms")
            .and_then(JsonValue::as_u64)
            .unwrap_or(0);
        Ok(Self {
            alias,
            tenant_id,
            network_id,
            job_id,
            updated_at_unix_ms,
        })
    }
}

/// Response from `GET /v1/aliases`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AliasListResponse {
    pub tenant_id: u64,
    pub aliases: Vec<AliasBinding>,
}

impl AliasListResponse {
    pub fn to_json_value(&self) -> JsonValue {
        let mut obj = JsonObject::new();
        obj.insert("tenant_id".into(), JsonValue::from(self.tenant_id));
        obj.insert(
            "aliases".into(),
            JsonValue::Array(
                self.aliases
                    .iter()
                    .map(AliasBinding::to_json_value)
                    .collect(),
            ),
        );
        JsonValue::Object(obj)
    }

    pub fn from_json_value(val: &JsonValue) -> Result<Self> {
        let obj = val
            .as_object()
            .ok_or_else(|| Error::Protocol("expected JSON object for /v1/aliases".into()))?;
        let tenant_id = obj
            .get("tenant_id")
            .and_then(JsonValue::as_u64)
            .unwrap_or(1);
        let aliases = obj
            .get("aliases")
            .and_then(JsonValue::as_array)
            .ok_or_else(|| Error::Protocol("missing `aliases` array".into()))?
            .iter()
            .map(AliasBinding::from_json_value)
            .collect::<Result<Vec<_>>>()?;
        Ok(Self { tenant_id, aliases })
    }
}

/// Response from `DELETE /v1/aliases/<alias>`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DeleteAliasResponse {
    pub deleted: bool,
    pub alias: String,
    pub tenant_id: u64,
    pub job_id: JobId,
}

impl DeleteAliasResponse {
    pub fn to_json_value(&self) -> JsonValue {
        let mut obj = JsonObject::new();
        obj.insert("deleted".into(), JsonValue::from(self.deleted));
        obj.insert("alias".into(), JsonValue::from(self.alias.as_str()));
        obj.insert("tenant_id".into(), JsonValue::from(self.tenant_id));
        obj.insert("job_id".into(), JsonValue::from(self.job_id.to_string()));
        JsonValue::Object(obj)
    }

    pub fn from_json_value(val: &JsonValue) -> Result<Self> {
        let obj = val.as_object().ok_or_else(|| {
            Error::Protocol("expected JSON object for delete alias response".into())
        })?;
        let deleted = obj
            .get("deleted")
            .and_then(JsonValue::as_bool)
            .unwrap_or(false);
        let alias = obj
            .get("alias")
            .and_then(JsonValue::as_str)
            .ok_or_else(|| Error::Protocol("missing `alias` in delete alias response".into()))?
            .to_owned();
        let tenant_id = obj
            .get("tenant_id")
            .and_then(JsonValue::as_u64)
            .unwrap_or(1);
        let job_id_str = obj
            .get("job_id")
            .and_then(JsonValue::as_str)
            .ok_or_else(|| Error::Protocol("missing `job_id` in delete alias response".into()))?;
        let job_id = parse_job_id(job_id_str)?;
        Ok(Self {
            deleted,
            alias,
            tenant_id,
            job_id,
        })
    }
}

/// Request payload for `POST /v1/tenants`.
#[derive(Clone, Eq, PartialEq)]
pub struct CreateTenantRequest {
    pub tenant_id: u64,
    pub name: Option<String>,
    pub quota_mode: Option<String>,
    pub enabled: Option<bool>,
    pub issue_key: bool,
    pub api_key: Option<String>,
}

impl fmt::Debug for CreateTenantRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CreateTenantRequest")
            .field("tenant_id", &self.tenant_id)
            .field("name", &self.name)
            .field("quota_mode", &self.quota_mode)
            .field("enabled", &self.enabled)
            .field("issue_key", &self.issue_key)
            .field("api_key", &self.api_key.as_ref().map(|_| "<redacted>"))
            .finish()
    }
}

impl CreateTenantRequest {
    pub fn new(tenant_id: u64) -> Self {
        Self {
            tenant_id,
            name: None,
            quota_mode: None,
            enabled: None,
            issue_key: false,
            api_key: None,
        }
    }

    pub fn to_json_value(&self) -> Result<JsonValue> {
        if self.tenant_id == 0 {
            return Err(Error::InvalidInput(
                "tenant_id must be a non-zero unsigned integer".into(),
            ));
        }
        let mut obj = JsonObject::new();
        obj.insert("tenant_id".into(), JsonValue::from(self.tenant_id));
        if let Some(ref name) = self.name {
            obj.insert("name".into(), JsonValue::from(name.as_str()));
        }
        if let Some(ref mode) = self.quota_mode {
            obj.insert("quota_mode".into(), JsonValue::from(mode.as_str()));
        }
        if let Some(enabled) = self.enabled {
            obj.insert("enabled".into(), JsonValue::from(enabled));
        }
        if self.issue_key {
            obj.insert("issue_key".into(), JsonValue::from(true));
        }
        if let Some(ref key) = self.api_key {
            obj.insert("api_key".into(), JsonValue::from(key.as_str()));
        }
        Ok(JsonValue::Object(obj))
    }
}

/// Non-secret metadata for a tenant API key from `/v1/tenants/<id>/keys`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ApiKeyMetadata {
    pub key_id: String,
    pub tenant_id: u64,
    pub label: String,
    pub revoked: bool,
    pub created_at_unix_ms: u64,
}

impl ApiKeyMetadata {
    pub fn to_json_value(&self) -> JsonValue {
        let mut obj = JsonObject::new();
        obj.insert("key_id".into(), JsonValue::from(self.key_id.as_str()));
        obj.insert("tenant_id".into(), JsonValue::from(self.tenant_id));
        obj.insert("label".into(), JsonValue::from(self.label.as_str()));
        obj.insert("revoked".into(), JsonValue::from(self.revoked));
        obj.insert(
            "created_at_unix_ms".into(),
            JsonValue::from(self.created_at_unix_ms),
        );
        JsonValue::Object(obj)
    }

    pub fn from_json_value(val: &JsonValue) -> Result<Self> {
        let obj = val
            .as_object()
            .ok_or_else(|| Error::Protocol("expected JSON object for API key metadata".into()))?;
        let key_id = obj
            .get("key_id")
            .and_then(JsonValue::as_str)
            .ok_or_else(|| Error::Protocol("missing `key_id` in API key metadata".into()))?
            .to_owned();
        let tenant_id = obj
            .get("tenant_id")
            .and_then(JsonValue::as_u64)
            .unwrap_or(0);
        let label = obj
            .get("label")
            .and_then(JsonValue::as_str)
            .unwrap_or("default")
            .to_owned();
        let revoked = obj
            .get("revoked")
            .and_then(JsonValue::as_bool)
            .unwrap_or(false);
        let created_at_unix_ms = obj
            .get("created_at_unix_ms")
            .and_then(JsonValue::as_u64)
            .unwrap_or(0);
        Ok(Self {
            key_id,
            tenant_id,
            label,
            revoked,
            created_at_unix_ms,
        })
    }
}

/// Newly issued API key response from `POST /v1/tenants/<id>/keys`.
#[derive(Clone, Eq, PartialEq)]
pub struct IssuedApiKey {
    pub key_id: String,
    pub tenant_id: u64,
    pub label: String,
    pub api_key: String,
    pub created_at_unix_ms: u64,
}

impl fmt::Debug for IssuedApiKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("IssuedApiKey")
            .field("key_id", &self.key_id)
            .field("tenant_id", &self.tenant_id)
            .field("label", &self.label)
            .field("api_key", &"<redacted>")
            .field("created_at_unix_ms", &self.created_at_unix_ms)
            .finish()
    }
}

impl IssuedApiKey {
    pub fn to_json_value(&self) -> JsonValue {
        let mut obj = JsonObject::new();
        obj.insert("key_id".into(), JsonValue::from(self.key_id.as_str()));
        obj.insert("tenant_id".into(), JsonValue::from(self.tenant_id));
        obj.insert("label".into(), JsonValue::from(self.label.as_str()));
        obj.insert("api_key".into(), JsonValue::from(self.api_key.as_str()));
        obj.insert(
            "created_at_unix_ms".into(),
            JsonValue::from(self.created_at_unix_ms),
        );
        JsonValue::Object(obj)
    }

    pub fn from_json_value(val: &JsonValue) -> Result<Self> {
        let obj = val
            .as_object()
            .ok_or_else(|| Error::Protocol("expected JSON object for issued API key".into()))?;
        let key_id = obj
            .get("key_id")
            .and_then(JsonValue::as_str)
            .ok_or_else(|| Error::Protocol("missing `key_id` in issued API key".into()))?
            .to_owned();
        let tenant_id = obj
            .get("tenant_id")
            .and_then(JsonValue::as_u64)
            .unwrap_or(0);
        let label = obj
            .get("label")
            .and_then(JsonValue::as_str)
            .unwrap_or("default")
            .to_owned();
        let api_key = obj
            .get("api_key")
            .and_then(JsonValue::as_str)
            .ok_or_else(|| Error::Protocol("missing `api_key` in issued API key".into()))?
            .to_owned();
        let created_at_unix_ms = obj
            .get("created_at_unix_ms")
            .and_then(JsonValue::as_u64)
            .unwrap_or(0);
        Ok(Self {
            key_id,
            tenant_id,
            label,
            api_key,
            created_at_unix_ms,
        })
    }
}

/// Tenant record returned by `/v1/tenants` and `/v1/tenants/<id>`.
#[derive(Clone, Eq, PartialEq)]
pub struct TenantRecord {
    pub tenant_id: u64,
    pub name: String,
    pub quota_mode: String,
    pub enabled: bool,
    pub on_demand: TierQuotaConfig,
    pub spot: TierQuotaConfig,
    pub created_at_unix_ms: u64,
    pub key_id: Option<String>,
    pub api_key: Option<String>,
    pub keys: Vec<ApiKeyMetadata>,
}

impl fmt::Debug for TenantRecord {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TenantRecord")
            .field("tenant_id", &self.tenant_id)
            .field("name", &self.name)
            .field("quota_mode", &self.quota_mode)
            .field("enabled", &self.enabled)
            .field("on_demand", &self.on_demand)
            .field("spot", &self.spot)
            .field("created_at_unix_ms", &self.created_at_unix_ms)
            .field("key_id", &self.key_id)
            .field("api_key", &self.api_key.as_ref().map(|_| "<redacted>"))
            .field("keys", &self.keys)
            .finish()
    }
}

impl TenantRecord {
    pub fn to_json_value(&self) -> JsonValue {
        let mut obj = JsonObject::new();
        obj.insert("tenant_id".into(), JsonValue::from(self.tenant_id));
        obj.insert("name".into(), JsonValue::from(self.name.as_str()));
        obj.insert(
            "quota_mode".into(),
            JsonValue::from(self.quota_mode.as_str()),
        );
        obj.insert("enabled".into(), JsonValue::from(self.enabled));
        obj.insert("on_demand".into(), self.on_demand.to_json_value());
        obj.insert("spot".into(), self.spot.to_json_value());
        obj.insert(
            "created_at_unix_ms".into(),
            JsonValue::from(self.created_at_unix_ms),
        );
        if let Some(ref kid) = self.key_id {
            obj.insert("key_id".into(), JsonValue::from(kid.as_str()));
        }
        if let Some(ref k) = self.api_key {
            obj.insert("api_key".into(), JsonValue::from(k.as_str()));
        }
        if !self.keys.is_empty() {
            obj.insert(
                "keys".into(),
                JsonValue::Array(
                    self.keys
                        .iter()
                        .map(ApiKeyMetadata::to_json_value)
                        .collect(),
                ),
            );
        }
        JsonValue::Object(obj)
    }

    pub fn from_json_value(val: &JsonValue) -> Result<Self> {
        let obj = val
            .as_object()
            .ok_or_else(|| Error::Protocol("expected JSON object for tenant record".into()))?;
        let tenant_id = obj
            .get("tenant_id")
            .and_then(JsonValue::as_u64)
            .ok_or_else(|| Error::Protocol("missing `tenant_id` in tenant record".into()))?;
        let name = obj
            .get("name")
            .and_then(JsonValue::as_str)
            .unwrap_or("default")
            .to_owned();
        let quota_mode = obj
            .get("quota_mode")
            .and_then(JsonValue::as_str)
            .unwrap_or("home_shard")
            .to_owned();
        let enabled = obj
            .get("enabled")
            .and_then(JsonValue::as_bool)
            .unwrap_or(true);
        let on_demand = obj
            .get("on_demand")
            .map(TierQuotaConfig::from_json_value)
            .transpose()?
            .unwrap_or_default();
        let spot = obj
            .get("spot")
            .map(TierQuotaConfig::from_json_value)
            .transpose()?
            .unwrap_or_default();
        let created_at_unix_ms = obj
            .get("created_at_unix_ms")
            .and_then(JsonValue::as_u64)
            .unwrap_or(0);
        let key_id = obj
            .get("key_id")
            .and_then(JsonValue::as_str)
            .map(ToOwned::to_owned);
        let api_key = obj
            .get("api_key")
            .and_then(JsonValue::as_str)
            .map(ToOwned::to_owned);
        let keys = match obj.get("keys").and_then(JsonValue::as_array) {
            Some(arr) => arr
                .iter()
                .map(ApiKeyMetadata::from_json_value)
                .collect::<Result<Vec<_>>>()?,
            None => Vec::new(),
        };
        Ok(Self {
            tenant_id,
            name,
            quota_mode,
            enabled,
            on_demand,
            spot,
            created_at_unix_ms,
            key_id,
            api_key,
            keys,
        })
    }
}

/// Authentication mode for an ingress route target (`public` or `bearer_token`).
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
pub enum ServiceAuthMode {
    Public,
    BearerToken,
}

impl ServiceAuthMode {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Public => "public",
            Self::BearerToken => "bearer_token",
        }
    }

    pub fn parse(s: &str) -> Result<Self> {
        match s.trim() {
            "public" => Ok(Self::Public),
            "bearer_token" => Ok(Self::BearerToken),
            other => Err(Error::InvalidInput(format!(
                "invalid auth_mode `{other}`: expected `public` or `bearer_token`"
            ))),
        }
    }

    pub fn to_json_value(self) -> JsonValue {
        JsonValue::from(self.as_str())
    }

    pub fn from_json_value(val: &JsonValue) -> Result<Self> {
        let s = val
            .as_str()
            .ok_or_else(|| Error::Protocol("expected string for `auth_mode`".into()))?;
        Self::parse(s).map_err(|e| Error::Protocol(e.to_string()))
    }
}

impl fmt::Display for ServiceAuthMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl std::str::FromStr for ServiceAuthMode {
    type Err = Error;

    fn from_str(s: &str) -> Result<Self> {
        Self::parse(s)
    }
}

/// Request payload for `POST /v1/ingress/routes` targeting a single sandbox job or replica pool.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct UpsertIngressRouteRequest {
    pub hostname: String,
    pub job_id: JobId,
    pub port: u16,
    pub network_id: Option<u64>,
    pub exposure_mode: String,
    pub tls_mode: String,
    pub cert_id: Option<u64>,
    pub tenant_id: Option<u64>,
    pub auth_mode: Option<ServiceAuthMode>,
    pub service_id: Option<String>,
}

impl UpsertIngressRouteRequest {
    pub fn single_job(hostname: impl Into<String>, job_id: JobId, port: u16) -> Self {
        Self {
            hostname: hostname.into(),
            job_id,
            port,
            network_id: None,
            exposure_mode: "shared_proxy".to_owned(),
            tls_mode: "terminate".to_owned(),
            cert_id: None,
            tenant_id: None,
            auth_mode: None,
            service_id: None,
        }
    }

    pub fn replica_pool(hostname: impl Into<String>, service_id: impl Into<String>) -> Self {
        Self {
            hostname: hostname.into(),
            job_id: JobId::new(0, 0),
            port: 0,
            network_id: None,
            exposure_mode: "shared_proxy".to_owned(),
            tls_mode: "terminate".to_owned(),
            cert_id: None,
            tenant_id: None,
            auth_mode: None,
            service_id: Some(service_id.into()),
        }
    }

    pub fn with_auth_mode(mut self, auth_mode: ServiceAuthMode) -> Self {
        self.auth_mode = Some(auth_mode);
        self
    }

    pub fn to_json_value(&self) -> Result<JsonValue> {
        let host = validate_path_segment(&self.hostname, "hostname")?;
        let mut obj = JsonObject::new();
        obj.insert("hostname".into(), JsonValue::from(host.as_str()));
        if let Some(tid) = self.tenant_id {
            obj.insert("tenant_id".into(), JsonValue::from(tid));
        }
        obj.insert(
            "exposure_mode".into(),
            JsonValue::from(self.exposure_mode.as_str()),
        );
        if let Some(cid) = self.cert_id {
            obj.insert("cert_id".into(), JsonValue::from(cid));
        }
        let mut target = JsonObject::new();
        if let Some(ref sid) = self.service_id {
            let sid = validate_path_segment(sid, "service_id")?;
            target.insert("kind".into(), JsonValue::from("replica_pool"));
            target.insert("service_id".into(), JsonValue::from(sid.as_str()));
        } else {
            target.insert("kind".into(), JsonValue::from("single_job"));
            target.insert("job_id".into(), JsonValue::from(self.job_id.to_string()));
            target.insert("port".into(), JsonValue::from(u64::from(self.port)));
            target.insert("tls_mode".into(), JsonValue::from(self.tls_mode.as_str()));
        }
        if let Some(nid) = self.network_id {
            target.insert("network_id".into(), JsonValue::from(nid));
        }
        if let Some(am) = self.auth_mode {
            target.insert("auth_mode".into(), am.to_json_value());
        }
        obj.insert("target".into(), JsonValue::Object(target));
        Ok(JsonValue::Object(obj))
    }
}

/// Ingress route record from `POST /v1/ingress/routes`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct IngressRouteRecord {
    pub hostname: String,
    pub tenant_id: u64,
    pub domain_kind: String,
    pub exposure_mode: String,
    pub target_kind: String,
    pub job_id: Option<JobId>,
    pub service_id: Option<String>,
    pub network_id: u64,
    pub port: Option<u16>,
    pub tls_mode: Option<String>,
    pub auth_mode: Option<ServiceAuthMode>,
    pub cert_id: Option<u64>,
    pub directory_version: u64,
    pub updated_at_unix_ms: u64,
}

impl IngressRouteRecord {
    pub fn to_json_value(&self) -> JsonValue {
        let mut obj = JsonObject::new();
        obj.insert("hostname".into(), JsonValue::from(self.hostname.as_str()));
        obj.insert("tenant_id".into(), JsonValue::from(self.tenant_id));
        obj.insert(
            "domain_kind".into(),
            JsonValue::from(self.domain_kind.as_str()),
        );
        obj.insert(
            "exposure_mode".into(),
            JsonValue::from(self.exposure_mode.as_str()),
        );
        let mut target = JsonObject::new();
        target.insert("kind".into(), JsonValue::from(self.target_kind.as_str()));
        if let Some(jid) = self.job_id {
            target.insert("job_id".into(), JsonValue::from(jid.to_string()));
        }
        if let Some(ref sid) = self.service_id {
            target.insert("service_id".into(), JsonValue::from(sid.as_str()));
        }
        target.insert("network_id".into(), JsonValue::from(self.network_id));
        if let Some(p) = self.port {
            target.insert("port".into(), JsonValue::from(u64::from(p)));
        }
        if let Some(ref tm) = self.tls_mode {
            target.insert("tls_mode".into(), JsonValue::from(tm.as_str()));
        }
        if let Some(am) = self.auth_mode {
            target.insert("auth_mode".into(), am.to_json_value());
        }
        obj.insert("target".into(), JsonValue::Object(target));
        if let Some(cid) = self.cert_id {
            obj.insert("cert_id".into(), JsonValue::from(cid));
        }
        obj.insert(
            "directory_version".into(),
            JsonValue::from(self.directory_version),
        );
        obj.insert(
            "updated_at_unix_ms".into(),
            JsonValue::from(self.updated_at_unix_ms),
        );
        JsonValue::Object(obj)
    }

    pub fn from_json_value(val: &JsonValue) -> Result<Self> {
        let obj = val
            .as_object()
            .ok_or_else(|| Error::Protocol("expected JSON object for ingress route".into()))?;
        let hostname = obj
            .get("hostname")
            .and_then(JsonValue::as_str)
            .ok_or_else(|| Error::Protocol("missing `hostname` in ingress route".into()))?
            .to_owned();
        let tenant_id = obj
            .get("tenant_id")
            .and_then(JsonValue::as_u64)
            .unwrap_or(1);
        let domain_kind = obj
            .get("domain_kind")
            .and_then(JsonValue::as_str)
            .unwrap_or("platform_wildcard")
            .to_owned();
        let exposure_mode = obj
            .get("exposure_mode")
            .and_then(JsonValue::as_str)
            .unwrap_or("shared_proxy")
            .to_owned();
        let target = obj.get("target").and_then(JsonValue::as_object);
        let target_kind = target
            .and_then(|t| t.get("kind"))
            .and_then(JsonValue::as_str)
            .unwrap_or("single_job")
            .to_owned();
        let job_id = target
            .and_then(|t| t.get("job_id"))
            .and_then(JsonValue::as_str)
            .map(parse_job_id)
            .transpose()?;
        let service_id = target
            .and_then(|t| t.get("service_id"))
            .and_then(JsonValue::as_str)
            .map(ToOwned::to_owned);
        let network_id = target
            .and_then(|t| t.get("network_id"))
            .and_then(JsonValue::as_u64)
            .unwrap_or(tenant_id);
        let port = target
            .and_then(|t| t.get("port"))
            .and_then(JsonValue::as_u64)
            .and_then(|p| u16::try_from(p).ok());
        let tls_mode = target
            .and_then(|t| t.get("tls_mode"))
            .and_then(JsonValue::as_str)
            .map(ToOwned::to_owned);
        let auth_mode = target
            .and_then(|t| t.get("auth_mode"))
            .filter(|v| !matches!(v, JsonValue::Null))
            .map(ServiceAuthMode::from_json_value)
            .transpose()?;
        let cert_id = obj.get("cert_id").and_then(JsonValue::as_u64);
        let directory_version = obj
            .get("directory_version")
            .and_then(JsonValue::as_u64)
            .unwrap_or(0);
        let updated_at_unix_ms = obj
            .get("updated_at_unix_ms")
            .and_then(JsonValue::as_u64)
            .unwrap_or(0);
        Ok(Self {
            hostname,
            tenant_id,
            domain_kind,
            exposure_mode,
            target_kind,
            job_id,
            service_id,
            network_id,
            port,
            tls_mode,
            auth_mode,
            cert_id,
            directory_version,
            updated_at_unix_ms,
        })
    }
}

/// Response from `DELETE /v1/ingress/routes?host=<hostname>`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DeleteIngressRouteResponse {
    pub deleted: bool,
    pub hostname: String,
    pub directory_version: u64,
}

impl DeleteIngressRouteResponse {
    pub fn to_json_value(&self) -> JsonValue {
        let mut obj = JsonObject::new();
        obj.insert("deleted".into(), JsonValue::from(self.deleted));
        obj.insert("hostname".into(), JsonValue::from(self.hostname.as_str()));
        obj.insert(
            "directory_version".into(),
            JsonValue::from(self.directory_version),
        );
        JsonValue::Object(obj)
    }

    pub fn from_json_value(val: &JsonValue) -> Result<Self> {
        let obj = val.as_object().ok_or_else(|| {
            Error::Protocol("expected JSON object for delete ingress route response".into())
        })?;
        let deleted = obj
            .get("deleted")
            .and_then(JsonValue::as_bool)
            .unwrap_or(false);
        let hostname = obj
            .get("hostname")
            .and_then(JsonValue::as_str)
            .ok_or_else(|| Error::Protocol("missing `hostname` in delete route response".into()))?
            .to_owned();
        let directory_version = obj
            .get("directory_version")
            .and_then(JsonValue::as_u64)
            .unwrap_or(0);
        Ok(Self {
            deleted,
            hostname,
            directory_version,
        })
    }
}

/// Resolution record from `GET /v1/ingress/lookup?host=<hostname>`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct IngressLookupResponse {
    pub routable: bool,
    pub hostname: String,
    pub directory_version: u64,
    pub tenant_id: Option<u64>,
    pub domain_kind: Option<String>,
    pub exposure_mode: Option<String>,
    pub target_kind: Option<String>,
    pub job_id: Option<JobId>,
    pub service_id: Option<String>,
    pub port: Option<u16>,
    pub auth_mode: Option<ServiceAuthMode>,
    pub cert_id: Option<u64>,
    pub ownership_state: Option<String>,
}

impl IngressLookupResponse {
    pub fn to_json_value(&self) -> JsonValue {
        let mut obj = JsonObject::new();
        obj.insert("routable".into(), JsonValue::from(self.routable));
        obj.insert("hostname".into(), JsonValue::from(self.hostname.as_str()));
        obj.insert(
            "directory_version".into(),
            JsonValue::from(self.directory_version),
        );
        if let Some(tid) = self.tenant_id {
            obj.insert("tenant_id".into(), JsonValue::from(tid));
        }
        if let Some(ref dk) = self.domain_kind {
            obj.insert("domain_kind".into(), JsonValue::from(dk.as_str()));
        }
        if let Some(ref em) = self.exposure_mode {
            obj.insert("exposure_mode".into(), JsonValue::from(em.as_str()));
        }
        if self.target_kind.is_some()
            || self.job_id.is_some()
            || self.service_id.is_some()
            || self.port.is_some()
            || self.auth_mode.is_some()
        {
            let mut target = JsonObject::new();
            if let Some(ref tk) = self.target_kind {
                target.insert("kind".into(), JsonValue::from(tk.as_str()));
            }
            if let Some(jid) = self.job_id {
                target.insert("job_id".into(), JsonValue::from(jid.to_string()));
            }
            if let Some(ref sid) = self.service_id {
                target.insert("service_id".into(), JsonValue::from(sid.as_str()));
            }
            if let Some(p) = self.port {
                target.insert("port".into(), JsonValue::from(u64::from(p)));
            }
            if let Some(am) = self.auth_mode {
                target.insert("auth_mode".into(), am.to_json_value());
            }
            obj.insert("target".into(), JsonValue::Object(target));
        }
        if let Some(cid) = self.cert_id {
            obj.insert("cert_id".into(), JsonValue::from(cid));
        }
        if let Some(ref own) = self.ownership_state {
            obj.insert("ownership_state".into(), JsonValue::from(own.as_str()));
        }
        JsonValue::Object(obj)
    }

    pub fn from_json_value(val: &JsonValue) -> Result<Self> {
        let obj = val
            .as_object()
            .ok_or_else(|| Error::Protocol("expected JSON object for ingress lookup".into()))?;
        let routable = obj
            .get("routable")
            .and_then(JsonValue::as_bool)
            .unwrap_or(false);
        let hostname = obj
            .get("hostname")
            .and_then(JsonValue::as_str)
            .unwrap_or("")
            .to_owned();
        let directory_version = obj
            .get("directory_version")
            .and_then(JsonValue::as_u64)
            .unwrap_or(0);
        let tenant_id = obj.get("tenant_id").and_then(JsonValue::as_u64);
        let domain_kind = obj
            .get("domain_kind")
            .and_then(JsonValue::as_str)
            .map(ToOwned::to_owned);
        let exposure_mode = obj
            .get("exposure_mode")
            .and_then(JsonValue::as_str)
            .map(ToOwned::to_owned);
        let target = obj.get("target").and_then(JsonValue::as_object);
        let target_kind = target
            .and_then(|t| t.get("kind"))
            .and_then(JsonValue::as_str)
            .map(ToOwned::to_owned);
        let job_id = target
            .and_then(|t| t.get("job_id"))
            .and_then(JsonValue::as_str)
            .map(parse_job_id)
            .transpose()?;
        let service_id = target
            .and_then(|t| t.get("service_id"))
            .and_then(JsonValue::as_str)
            .map(ToOwned::to_owned);
        let port = target
            .and_then(|t| t.get("port"))
            .and_then(JsonValue::as_u64)
            .and_then(|p| u16::try_from(p).ok());
        let auth_mode = target
            .and_then(|t| t.get("auth_mode"))
            .filter(|v| !matches!(v, JsonValue::Null))
            .map(ServiceAuthMode::from_json_value)
            .transpose()?;
        let cert_id = obj.get("cert_id").and_then(JsonValue::as_u64);
        let ownership_state = obj
            .get("ownership_state")
            .and_then(JsonValue::as_str)
            .map(ToOwned::to_owned);
        Ok(Self {
            routable,
            hostname,
            directory_version,
            tenant_id,
            domain_kind,
            exposure_mode,
            target_kind,
            job_id,
            service_id,
            port,
            auth_mode,
            cert_id,
            ownership_state,
        })
    }
}

/// Custom domain ownership record from `/v1/ingress/domains*`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CustomDomainRecord {
    pub hostname: String,
    pub tenant_id: u64,
    pub ownership_state: String,
    pub txt_token: Option<String>,
    pub owner_since_unix_ms: Option<u64>,
    pub directory_version: u64,
    pub updated_at_unix_ms: u64,
}

impl CustomDomainRecord {
    pub fn to_json_value(&self) -> JsonValue {
        let mut obj = JsonObject::new();
        obj.insert("hostname".into(), JsonValue::from(self.hostname.as_str()));
        obj.insert("tenant_id".into(), JsonValue::from(self.tenant_id));
        obj.insert(
            "ownership_state".into(),
            JsonValue::from(self.ownership_state.as_str()),
        );
        if let Some(ref tok) = self.txt_token {
            obj.insert("txt_token".into(), JsonValue::from(tok.as_str()));
        }
        if let Some(since) = self.owner_since_unix_ms {
            obj.insert("owner_since_unix_ms".into(), JsonValue::from(since));
        }
        obj.insert(
            "directory_version".into(),
            JsonValue::from(self.directory_version),
        );
        obj.insert(
            "updated_at_unix_ms".into(),
            JsonValue::from(self.updated_at_unix_ms),
        );
        JsonValue::Object(obj)
    }

    pub fn from_json_value(val: &JsonValue) -> Result<Self> {
        let obj = val
            .as_object()
            .ok_or_else(|| Error::Protocol("expected JSON object for custom domain".into()))?;
        let hostname = obj
            .get("hostname")
            .and_then(JsonValue::as_str)
            .ok_or_else(|| Error::Protocol("missing `hostname` in custom domain".into()))?
            .to_owned();
        let tenant_id = obj
            .get("tenant_id")
            .and_then(JsonValue::as_u64)
            .unwrap_or(1);
        let ownership_state = obj
            .get("ownership_state")
            .and_then(JsonValue::as_str)
            .unwrap_or("pending_ownership")
            .to_owned();
        let txt_token = obj
            .get("txt_token")
            .and_then(JsonValue::as_str)
            .map(ToOwned::to_owned);
        let owner_since_unix_ms = obj.get("owner_since_unix_ms").and_then(JsonValue::as_u64);
        let directory_version = obj
            .get("directory_version")
            .and_then(JsonValue::as_u64)
            .unwrap_or(0);
        let updated_at_unix_ms = obj
            .get("updated_at_unix_ms")
            .and_then(JsonValue::as_u64)
            .unwrap_or(0);
        Ok(Self {
            hostname,
            tenant_id,
            ownership_state,
            txt_token,
            owner_since_unix_ms,
            directory_version,
            updated_at_unix_ms,
        })
    }
}

// ---------------------------------------------------------------------------
// M6 Control-Plane Types: Service Bearer Tokens
// (`/v1/services/<service_id>/tokens` and `/v1/service-tokens`)
// ---------------------------------------------------------------------------

/// Scope of a service bearer token: either workspace-wide or bound to one service.
#[derive(Clone, Debug, Eq, PartialEq, Hash)]
pub enum ServiceTokenScope {
    Workspace,
    Service(String),
}

impl ServiceTokenScope {
    pub const fn as_str(&self) -> &'static str {
        match self {
            Self::Workspace => "workspace",
            Self::Service(_) => "service",
        }
    }

    pub fn service_id(&self) -> Option<&str> {
        match self {
            Self::Workspace => None,
            Self::Service(sid) => Some(sid.as_str()),
        }
    }
}

/// Non-secret metadata for a service bearer token.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ServiceTokenMetadata {
    pub token_id: String,
    pub tenant_id: u64,
    pub scope: ServiceTokenScope,
    pub label: String,
    pub created_at_unix_ms: u64,
}

impl ServiceTokenMetadata {
    pub fn to_json_value(&self) -> JsonValue {
        let mut obj = JsonObject::new();
        obj.insert("token_id".into(), JsonValue::from(self.token_id.as_str()));
        obj.insert("tenant_id".into(), JsonValue::from(self.tenant_id));
        match &self.scope {
            ServiceTokenScope::Workspace => {
                obj.insert("scope".into(), JsonValue::from("workspace"));
            }
            ServiceTokenScope::Service(sid) => {
                obj.insert("scope".into(), JsonValue::from("service"));
                obj.insert("service_id".into(), JsonValue::from(sid.as_str()));
            }
        }
        obj.insert("label".into(), JsonValue::from(self.label.as_str()));
        obj.insert(
            "created_at_unix_ms".into(),
            JsonValue::from(self.created_at_unix_ms),
        );
        JsonValue::Object(obj)
    }

    pub fn from_json_value(val: &JsonValue) -> Result<Self> {
        let obj = val.as_object().ok_or_else(|| {
            Error::Protocol("expected JSON object for service token metadata".into())
        })?;
        let token_id = obj
            .get("token_id")
            .and_then(JsonValue::as_str)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| Error::Protocol("missing `token_id` in service token metadata".into()))?
            .to_owned();
        let tenant_id = obj
            .get("tenant_id")
            .and_then(JsonValue::as_u64)
            .ok_or_else(|| {
                Error::Protocol("missing `tenant_id` in service token metadata".into())
            })?;
        let scope_str = obj
            .get("scope")
            .and_then(JsonValue::as_str)
            .ok_or_else(|| Error::Protocol("missing `scope` in service token metadata".into()))?;
        let scope = match scope_str {
            "workspace" => ServiceTokenScope::Workspace,
            "service" => {
                let sid = obj
                    .get("service_id")
                    .and_then(JsonValue::as_str)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| {
                        Error::Protocol("missing `service_id` for service-scoped token".into())
                    })?
                    .to_owned();
                ServiceTokenScope::Service(sid)
            }
            other => {
                return Err(Error::Protocol(format!(
                    "unknown service token `scope` `{other}`"
                )));
            }
        };
        let label = obj
            .get("label")
            .and_then(JsonValue::as_str)
            .unwrap_or("")
            .to_owned();
        let created_at_unix_ms = obj
            .get("created_at_unix_ms")
            .and_then(JsonValue::as_u64)
            .unwrap_or(0);
        Ok(Self {
            token_id,
            tenant_id,
            scope,
            label,
            created_at_unix_ms,
        })
    }
}

/// Newly issued service bearer token; the plaintext `token` is returned once and redacted in `Debug`.
#[derive(Clone, Eq, PartialEq)]
pub struct IssuedServiceToken {
    pub metadata: ServiceTokenMetadata,
    pub token: String,
}

impl fmt::Debug for IssuedServiceToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("IssuedServiceToken")
            .field("metadata", &self.metadata)
            .field("token", &"[REDACTED]")
            .finish()
    }
}

impl IssuedServiceToken {
    pub fn to_json_value(&self) -> JsonValue {
        let JsonValue::Object(mut obj) = self.metadata.to_json_value() else {
            unreachable!("service token metadata is always a JSON object");
        };
        obj.insert("token".into(), JsonValue::from(self.token.as_str()));
        JsonValue::Object(obj)
    }

    pub fn from_json_value(val: &JsonValue) -> Result<Self> {
        let obj = val.as_object().ok_or_else(|| {
            Error::Protocol("expected JSON object for issued service token".into())
        })?;
        let metadata = ServiceTokenMetadata::from_json_value(val)?;
        let token = obj
            .get("token")
            .and_then(JsonValue::as_str)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| Error::Protocol("missing `token` in issued service token".into()))?
            .to_owned();
        Ok(Self { metadata, token })
    }
}

/// Response from `GET /v1/services/<service_id>/tokens` or `GET /v1/service-tokens`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ServiceTokenList {
    pub tenant_id: u64,
    pub tokens: Vec<ServiceTokenMetadata>,
}

impl ServiceTokenList {
    pub fn to_json_value(&self) -> JsonValue {
        let mut obj = JsonObject::new();
        obj.insert("tenant_id".into(), JsonValue::from(self.tenant_id));
        obj.insert(
            "tokens".into(),
            JsonValue::Array(
                self.tokens
                    .iter()
                    .map(ServiceTokenMetadata::to_json_value)
                    .collect(),
            ),
        );
        JsonValue::Object(obj)
    }

    pub fn from_json_value(val: &JsonValue) -> Result<Self> {
        let obj = val
            .as_object()
            .ok_or_else(|| Error::Protocol("expected JSON object for service token list".into()))?;
        let tenant_id = obj
            .get("tenant_id")
            .and_then(JsonValue::as_u64)
            .ok_or_else(|| Error::Protocol("missing `tenant_id` in service token list".into()))?;
        let tokens = obj
            .get("tokens")
            .and_then(JsonValue::as_array)
            .ok_or_else(|| Error::Protocol("missing `tokens` array in service token list".into()))?
            .iter()
            .map(ServiceTokenMetadata::from_json_value)
            .collect::<Result<Vec<_>>>()?;
        Ok(Self { tenant_id, tokens })
    }
}

/// Response from `DELETE /v1/services/<service_id>/tokens/<token_id>` or
/// `DELETE /v1/service-tokens/<token_id>`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RevokedServiceToken {
    pub revoked: bool,
    pub token_id: String,
}

impl RevokedServiceToken {
    pub fn to_json_value(&self) -> JsonValue {
        let mut obj = JsonObject::new();
        obj.insert("revoked".into(), JsonValue::from(self.revoked));
        obj.insert("token_id".into(), JsonValue::from(self.token_id.as_str()));
        JsonValue::Object(obj)
    }

    pub fn from_json_value(val: &JsonValue) -> Result<Self> {
        let obj = val.as_object().ok_or_else(|| {
            Error::Protocol("expected JSON object for revoked service token".into())
        })?;
        let revoked = obj
            .get("revoked")
            .and_then(JsonValue::as_bool)
            .unwrap_or(false);
        let token_id = obj
            .get("token_id")
            .and_then(JsonValue::as_str)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| Error::Protocol("missing `token_id` in revoked service token".into()))?
            .to_owned();
        Ok(Self { revoked, token_id })
    }
}

/// Parse `key=value` lines (used for step-0 plain-text content negotiation).
pub fn parse_kv_lines(text: &str) -> BTreeMap<String, String> {
    let mut map = BTreeMap::new();
    for raw in text.lines() {
        let line = raw.trim();
        if line.is_empty() {
            continue;
        }
        if let Some((k, v)) = line.split_once('=') {
            map.insert(k.trim().to_owned(), v.trim().to_owned());
        }
    }
    map
}
