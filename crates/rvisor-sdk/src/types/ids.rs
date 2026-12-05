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

/// Canonical public API URL environment variable.
pub const ENV_API_URL: &str = "RVISOR_API_URL";
/// Canonical internal admin API URL environment variable (`--internal-listen`).
pub const ENV_INTERNAL_URL: &str = "RVISOR_INTERNAL_URL";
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
    rvisor_common::hex::encode_lower(bytes)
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
    rvisor_common::hex::decode_array::<N>(trimmed)
        .map_err(|_| Error::InvalidInput(format!("{field} contains non-hex character")))
}

/// Parse a 32-character hex [`RequestId`].
pub fn parse_request_id(input: &str) -> Result<RequestId> {
    decode_hex::<16>(input, "request_id")
}

/// Parse a 64-character hex [`Digest`].
pub fn parse_digest(input: &str) -> Result<Digest> {
    decode_hex::<32>(input, "digest")
}

/// Validate an opaque snapshot identifier (`snap-<20 Crockford base32>`) for path interpolation
/// (`POST /v1/snapshots/<snap_id>/clone`, `DELETE /v1/snapshots/<snap_id>`).
pub fn validate_snapshot_id(input: &str) -> Result<String> {
    rvisor_common::id::validate_opaque_id(rvisor_common::id::ID_PREFIX_SNAP, input)
        .map_err(|err| Error::InvalidInput(format!("invalid snapshot_id `{input}`: {err}")))?;
    Ok(input.to_owned())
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

/// Convert [`JobRuntime`] to its wire string.
pub const fn job_runtime_str(runtime: JobRuntime) -> &'static str {
    runtime.as_str()
}

/// Parse [`JobRuntime`] from its wire string (`"warden"`, `"bare"`, or `"vivid"`).
pub fn parse_job_runtime(s: &str) -> Result<JobRuntime> {
    match s.trim().to_ascii_lowercase().as_str() {
        "warden" => Ok(JobRuntime::Warden),
        "bare" => Ok(JobRuntime::Bare),
        "vivid" => Ok(JobRuntime::Vivid),
        other => Err(Error::InvalidInput(format!(
            "invalid runtime `{other}`: expected `warden`, `bare`, or `vivid`"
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

/// Deterministically derive the canonical opaque snapshot ID (`snap-<20 Crockford base32>`)
/// from a 32-byte manifest digest, matching `rvisor-infra-api`'s `format_snapshot_id`.
pub(crate) fn format_snapshot_id(digest: &[u8; 32]) -> String {
    let mut ctx = ring::digest::Context::new(&ring::digest::SHA256);
    ctx.update(b"rvisor.snapshot-id.v1\0");
    ctx.update(digest);
    let hash = ctx.finish();
    let mut bytes = [0u8; 16];
    bytes.copy_from_slice(&hash.as_ref()[..16]);
    rvisor_common::id::format_opaque_id_from_bytes(rvisor_common::id::ID_PREFIX_SNAP, &bytes)
}

// ---------------------------------------------------------------------------
// M5 Control-Plane Types: Aliases (`/v1/aliases*`), Tenants (`/v1/tenants*`),
// and Shared-Address Ingress (`/v1/ingress/*`)
// ---------------------------------------------------------------------------
