use std::collections::BTreeMap;
use std::collections::hash_map::RandomState;
use std::hash::{BuildHasher, Hasher};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use rvisor_protocol::{
    Attempt, CreateMode, Digest, ExitReason, JobId, JobTier, PlacementEpoch, PreemptionOutcome,
    RequestId, ShapeClassId, WorkerId,
};

use crate::error::{Error, Result};
use crate::json::{JsonObject, JsonValue};

/// Canonical API URL environment variable.
pub const ENV_API_URL: &str = "RVISOR_API_URL";
/// First fallback API URL environment variable.
pub const ENV_GATEWAY_URL: &str = "RVISOR_GATEWAY_URL";
/// Second fallback API URL environment variable.
pub const ENV_PLATFORM_GATEWAY_URL: &str = "RVISOR_PLATFORM_GATEWAY_URL";
/// Optional API key environment variable sent as `Authorization: Bearer <key>`.
pub const ENV_API_KEY: &str = "RVISOR_API_KEY";

/// Format a [`JobId`] in canonical `<shard>:<sequence>` form.
pub fn format_job_id(id: JobId) -> String {
    format!("{}:{}", id.shard, id.sequence)
}

/// Parse a `<shard>:<sequence>` string into a [`JobId`].
pub fn parse_job_id(input: &str) -> Result<JobId> {
    let trimmed = input.trim();
    let (shard_s, seq_s) = trimmed.split_once(':').ok_or_else(|| {
        Error::InvalidInput(format!(
            "invalid job_id `{trimmed}`: expected `<shard>:<sequence>`"
        ))
    })?;
    let shard = shard_s
        .parse::<u16>()
        .map_err(|_| Error::InvalidInput(format!("invalid sandbox shard `{shard_s}`")))?;
    let sequence = seq_s
        .parse::<u64>()
        .map_err(|_| Error::InvalidInput(format!("invalid sandbox sequence `{seq_s}`")))?;
    Ok(JobId::new(shard, sequence))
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

/// Convert [`CreateMode`] to its wire string.
pub const fn create_mode_str(mode: CreateMode) -> &'static str {
    match mode {
        CreateMode::Create => "create",
        CreateMode::Resume => "resume",
    }
}

/// Parse [`CreateMode`] from its wire string.
pub fn parse_create_mode(s: &str) -> Result<CreateMode> {
    match s.trim().to_ascii_lowercase().as_str() {
        "create" => Ok(CreateMode::Create),
        "resume" => Ok(CreateMode::Resume),
        other => Err(Error::InvalidInput(format!(
            "invalid mode `{other}`: expected `create` or `resume`"
        ))),
    }
}

/// Convert [`JobTier`] to its wire string.
pub const fn job_tier_str(tier: JobTier) -> &'static str {
    match tier {
        JobTier::OnDemand => "on-demand",
        JobTier::Spot => "spot",
    }
}

/// Parse [`JobTier`] from its wire string.
pub fn parse_job_tier(s: &str) -> Result<JobTier> {
    match s.trim().to_ascii_lowercase().as_str() {
        "on-demand" => Ok(JobTier::OnDemand),
        "spot" => Ok(JobTier::Spot),
        other => Err(Error::InvalidInput(format!(
            "invalid tier `{other}`: expected `on-demand` or `spot`"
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

/// Request payload for `POST /v1/sandboxes`.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct CreateSandboxRequest {
    pub request_id: Option<RequestId>,
    pub mode: CreateMode,
    pub job_id: Option<JobId>,
    pub manifest_digest: Option<Digest>,
    pub spec_digest: Option<Digest>,
    pub image_digest: Option<Digest>,
    pub image: Option<String>,
    pub tier: JobTier,
    pub preemption_outcome: PreemptionOutcome,
    pub cpu_millis: Option<u32>,
    pub memory_mib: Option<u32>,
    pub shape_class: Option<ShapeClassId>,
    pub deadline_unix_ms: Option<u64>,
    pub wait_ready: Option<bool>,
}

impl CreateSandboxRequest {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn resume(job_id: JobId) -> Self {
        Self {
            mode: CreateMode::Resume,
            job_id: Some(job_id),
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

    pub fn with_tier(mut self, tier: JobTier) -> Self {
        self.tier = tier;
        self
    }

    pub fn with_preemption_outcome(mut self, outcome: PreemptionOutcome) -> Self {
        self.preemption_outcome = outcome;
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

    pub(crate) fn to_json_value(&self, request_id: RequestId) -> Result<JsonValue> {
        if matches!(self.mode, CreateMode::Resume) && self.job_id.is_none() {
            return Err(Error::InvalidInput(
                "job_id is required when mode is `resume`".into(),
            ));
        }

        let mut obj = JsonObject::new();
        obj.insert(
            "request_id".into(),
            JsonValue::from(encode_hex(&request_id)),
        );
        obj.insert("mode".into(), JsonValue::from(create_mode_str(self.mode)));
        if let Some(id) = self.job_id {
            obj.insert("job_id".into(), JsonValue::from(format_job_id(id)));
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
        obj.insert("tier".into(), JsonValue::from(job_tier_str(self.tier)));
        obj.insert(
            "preemption_outcome".into(),
            JsonValue::from(preemption_outcome_str(self.preemption_outcome)),
        );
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
    pub worker_id: Option<WorkerId>,
    pub attempt: Option<Attempt>,
    pub epoch: Option<PlacementEpoch>,
    pub control_endpoint: Option<String>,
    pub tier: Option<JobTier>,
    pub preemption_outcome: Option<PreemptionOutcome>,
    pub image: Option<String>,
    pub exit: Option<SandboxExit>,
}

impl SandboxInfo {
    /// Canonical `<shard>:<sequence>` ID string.
    pub fn id_string(&self) -> String {
        format_job_id(self.job_id)
    }

    /// Returns `true` if this sandbox has reached a terminal exited state.
    pub fn is_exited(&self) -> bool {
        self.exit.is_some()
            || self.state.eq_ignore_ascii_case("exited")
            || self.state.eq_ignore_ascii_case("failed")
    }

    pub fn to_json_value(&self) -> JsonValue {
        let mut obj = JsonObject::new();
        obj.insert("job_id".into(), JsonValue::from(self.id_string()));
        obj.insert("state".into(), JsonValue::from(self.state.as_str()));
        if let Some(w) = self.worker_id {
            obj.insert("worker_id".into(), JsonValue::from(w));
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
        if let Some(p) = self.preemption_outcome {
            obj.insert(
                "preemption_outcome".into(),
                JsonValue::from(preemption_outcome_str(p)),
            );
        }
        if let Some(ref img) = self.image {
            obj.insert("image".into(), JsonValue::from(img.as_str()));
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
            .or_else(|| obj.get("sandbox_id"))
            .and_then(JsonValue::as_str)
            .ok_or_else(|| Error::Protocol("missing `job_id` in sandbox response".into()))?;
        let job_id = parse_job_id(id_str)
            .map_err(|e| Error::Protocol(format!("invalid job_id `{id_str}`: {e}")))?;
        let state = obj
            .get("state")
            .and_then(JsonValue::as_str)
            .unwrap_or("unknown")
            .to_owned();
        let worker_id = obj.get("worker_id").and_then(JsonValue::as_u64);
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
        let exit = match obj.get("exit") {
            Some(v) if !v.is_null() => Some(SandboxExit::from_json_value(v)?),
            _ => None,
        };
        Ok(Self {
            job_id,
            state,
            worker_id,
            attempt,
            epoch,
            control_endpoint,
            tier,
            preemption_outcome,
            image,
            exit,
        })
    }

    /// Parse step-0 plain-text `key=value\n` representation.
    pub fn from_kv_text(text: &str) -> Result<Self> {
        let map = parse_kv_lines(text);
        let id_str = map
            .get("job_id")
            .or_else(|| map.get("sandbox_id"))
            .ok_or_else(|| {
                Error::Protocol("missing `job_id=` in plain-text sandbox response".into())
            })?;
        let job_id = parse_job_id(id_str)
            .map_err(|e| Error::Protocol(format!("invalid job_id `{id_str}`: {e}")))?;
        let state = map
            .get("state")
            .cloned()
            .unwrap_or_else(|| "unknown".to_owned());
        let worker_id = map.get("worker_id").and_then(|s| s.parse::<u64>().ok());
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
        let preemption_outcome = match map.get("preemption_outcome") {
            Some(s) => {
                Some(parse_preemption_outcome(s).map_err(|e| Error::Protocol(e.to_string()))?)
            }
            None => None,
        };
        let image = map.get("image").cloned();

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
            worker_id,
            attempt,
            epoch,
            control_endpoint,
            tier,
            preemption_outcome,
            image,
            exit,
        })
    }

    /// Format as step-0 plain-text `key=value\n` lines.
    pub fn to_kv_text(&self) -> String {
        use std::fmt::Write as _;
        let mut out = String::new();
        let _ = writeln!(out, "job_id={}", self.id_string());
        let _ = writeln!(out, "state={}", self.state);
        if let Some(w) = self.worker_id {
            let _ = writeln!(out, "worker_id={w}");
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
        if let Some(p) = self.preemption_outcome {
            let _ = writeln!(out, "preemption_outcome={}", preemption_outcome_str(p));
        }
        if let Some(ref img) = self.image {
            let _ = writeln!(out, "image={img}");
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
        obj.insert("job_id".into(), JsonValue::from(format_job_id(self.job_id)));
        obj.insert("status".into(), JsonValue::from(self.status.as_str()));
        JsonValue::Object(obj)
    }

    pub fn from_json_value(val: &JsonValue, fallback_id: JobId) -> Result<Self> {
        let obj = val
            .as_object()
            .ok_or_else(|| Error::Protocol("expected JSON object for terminate response".into()))?;
        let job_id = match obj
            .get("job_id")
            .or_else(|| obj.get("sandbox_id"))
            .and_then(JsonValue::as_str)
        {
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
    pub cpu_millis_total: Option<u32>,
    pub cpu_millis_available: Option<u32>,
    pub memory_mib_total: Option<u32>,
    pub memory_mib_available: Option<u32>,
    pub active_sandboxes: Option<u32>,
    pub capacity: Option<u32>,
    pub lease_term: Option<u64>,
    pub identity: Option<String>,
}

impl WorkerInfo {
    pub fn to_json_value(&self) -> JsonValue {
        let mut obj = JsonObject::new();
        obj.insert("worker_id".into(), JsonValue::from(self.worker_id));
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
        if let Some(v) = self.active_sandboxes {
            obj.insert("active_sandboxes".into(), JsonValue::from(v));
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
            .and_then(JsonValue::as_u64)
            .ok_or_else(|| Error::Protocol("missing `worker_id` in worker object".into()))?;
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
        let active_sandboxes = obj
            .get("active_jobs")
            .or_else(|| obj.get("active_sandboxes"))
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
            cpu_millis_total,
            cpu_millis_available,
            memory_mib_total,
            memory_mib_available,
            active_sandboxes,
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
        Ok(Self {
            exit_code,
            stdout,
            stderr,
            snapshot_id,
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

/// Response from `POST /v1/sandboxes/<id>/snapshot`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SnapshotResponse {
    pub snapshot_id: String,
    pub manifest_digest: String,
}

impl SnapshotResponse {
    pub fn to_json_value(&self) -> JsonValue {
        let mut obj = JsonObject::new();
        obj.insert(
            "snapshot_id".into(),
            JsonValue::from(self.snapshot_id.as_str()),
        );
        obj.insert(
            "manifest_digest".into(),
            JsonValue::from(self.manifest_digest.as_str()),
        );
        JsonValue::Object(obj)
    }

    pub fn from_json_value(val: &JsonValue) -> Result<Self> {
        let obj = val
            .as_object()
            .ok_or_else(|| Error::Protocol("expected JSON object for snapshot response".into()))?;
        let snapshot_id = obj
            .get("snapshot_id")
            .and_then(JsonValue::as_str)
            .ok_or_else(|| Error::Protocol("missing `snapshot_id` in snapshot response".into()))?
            .to_owned();
        let manifest_digest = obj
            .get("manifest_digest")
            .and_then(JsonValue::as_str)
            .ok_or_else(|| {
                Error::Protocol("missing `manifest_digest` in snapshot response".into())
            })?
            .to_owned();
        Ok(Self {
            snapshot_id,
            manifest_digest,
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
}

impl Default for WaitOptions {
    fn default() -> Self {
        Self {
            poll_interval: Duration::from_millis(50),
            timeout: None,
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
