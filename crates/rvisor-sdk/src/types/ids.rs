use std::collections::hash_map::RandomState;
use std::hash::{BuildHasher, Hasher};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use rvisor_protocol::{
    Digest, ExitReason, JobId, JobRuntime, JobTier, PreemptionOutcome, RequestId, WorkerId,
    parse_worker_id,
};

use crate::error::{Error, Result};
use crate::json::JsonValue;

/// Canonical API URL environment variable.
pub const ENV_API_URL: &str = "RVISOR_API_URL";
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

pub(crate) fn worker_id_from_json(value: &JsonValue) -> Result<WorkerId> {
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
