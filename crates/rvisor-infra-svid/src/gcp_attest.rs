//! GCP Compute Engine identity JWT [`NodeAttestor`] (`provider = "gcp"`).
//!
//! Verifies compact JWS identity tokens issued by the GCP metadata server
//! (`http://metadata.google.internal/computeMetadata/v1/instance/service-accounts/default/identity?format=full`),
//! validating header algorithm & `kid`, cryptographic signature (RS256 or EdDSA),
//! `iss`, `aud`, `exp`, `iat`, optional `nbf`, nested `google.compute_engine`
//! claims (`project_id`, `zone`, `instance_id`), project/region allowlists, and
//! optional single-use replay protection.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex};

use ring::digest::{SHA256, digest};
use ring::signature::{ED25519, Ed25519KeyPair, RSA_PKCS1_2048_8192_SHA256, UnparsedPublicKey};

use crate::attest::{AttestationError, NodeAttestor};
use crate::ca::now_unix_secs;
use crate::identity::{SvidId, SvidRole, SvidRoleKind, validate_segment, validate_trust_domain};

/// Default JWT issuer for GCP Compute Engine identity tokens.
pub const DEFAULT_GCP_ISSUER: &str = "https://accounts.google.com";

/// Default allowed clock skew (seconds) for `exp`, `iat`, and `nbf` checks.
pub const DEFAULT_GCP_MAX_CLOCK_SKEW_SECS: i64 = 60;

/// Maximum permitted compact JWS token size (16 KiB).
pub const MAX_GCP_JWT_LEN: usize = 16 * 1024;

const MAX_REPLAY_CACHE_LEN: usize = 4096;
const MAX_JSON_DEPTH: usize = 16;

type ClockFn = Arc<dyn Fn() -> i64 + Send + Sync>;

fn system_clock() -> ClockFn {
    Arc::new(now_unix_secs)
}

/// Supported JWS signing algorithms for [`GcpIdTokenAttestor`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum GcpJwtAlgorithm {
    /// RSASSA-PKCS1-v1_5 using SHA-256 (`"RS256"`), used by GCP production OIDC keys.
    Rs256,
    /// Ed25519 (`"EdDSA"`), convenient for fast deterministic testing alongside RS256.
    EdDsa,
}

impl GcpJwtAlgorithm {
    /// Returns the JWS header `"alg"` string for this algorithm.
    pub const fn as_jwt_alg(self) -> &'static str {
        match self {
            Self::Rs256 => "RS256",
            Self::EdDsa => "EdDSA",
        }
    }
}

/// Public verification key registered with [`GcpIdTokenAttestor`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GcpTrustKey {
    /// Key ID matching the JWT header `"kid"` claim.
    pub kid: String,
    /// Expected JWS signature algorithm.
    pub algorithm: GcpJwtAlgorithm,
    /// Public key bytes in the format expected by `ring::signature::UnparsedPublicKey`:
    /// - For [`GcpJwtAlgorithm::Rs256`]: DER-encoded PKCS#1 `RSAPublicKey` (matching `AwsIidTrustKey::RsaPkcs1Sha256`).
    /// - For [`GcpJwtAlgorithm::EdDsa`]: raw 32-byte Ed25519 public key.
    pub public_key_der: Vec<u8>,
}

impl GcpTrustKey {
    /// Constructs an RS256 verification key from a DER-encoded PKCS#1 `RSAPublicKey`.
    pub fn rs256(kid: impl Into<String>, public_key_der: impl Into<Vec<u8>>) -> Self {
        Self {
            kid: kid.into(),
            algorithm: GcpJwtAlgorithm::Rs256,
            public_key_der: public_key_der.into(),
        }
    }

    /// Constructs an EdDSA verification key from a raw 32-byte Ed25519 public key.
    pub fn eddsa(kid: impl Into<String>, public_key: [u8; 32]) -> Self {
        Self {
            kid: kid.into(),
            algorithm: GcpJwtAlgorithm::EdDsa,
            public_key_der: public_key.to_vec(),
        }
    }
}

/// Configuration for [`GcpIdTokenAttestor`].
#[derive(Debug, Clone)]
pub struct GcpIdTokenConfig {
    /// Target SPIFFE trust domain for attested GCP nodes.
    pub trust_domain: String,
    /// Expected JWT `"aud"` claim (for example, `"https://control.rvisor.internal"`).
    pub expected_audience: String,
    /// Expected JWT `"iss"` claim (defaults to `"https://accounts.google.com"`).
    pub expected_issuer: String,
    /// Allowed GCP project IDs. Must be non-empty (fail closed).
    pub allowed_projects: Vec<String>,
    /// Optional explicit mapping from GCP zone (e.g. `"us-central1-a"`) to rvisor region
    /// (e.g. `"us-central"`). Zones not present here derive their region by stripping
    /// the trailing `-<zone-letter>` suffix.
    pub zone_to_region: HashMap<String, String>,
    /// Optional allowlist of derived rvisor regions. If non-empty, the derived region
    /// must be present in this list.
    pub allowed_regions: Vec<String>,
    /// Maximum allowed clock skew in seconds for `exp`, `iat`, and `nbf` (default `60`).
    pub max_clock_skew_secs: i64,
    /// Canonical workload role assigned to attested instances (default [`SvidRoleKind::Worker`]).
    pub role: SvidRoleKind,
    /// Trusted public keys keyed by `(kid, algorithm)`. Must be non-empty.
    pub trust_keys: Vec<GcpTrustKey>,
    /// When `true` (default), rejects replayed tokens or duplicate `jti` values.
    pub reject_replays: bool,
}

impl Default for GcpIdTokenConfig {
    fn default() -> Self {
        Self {
            trust_domain: String::new(),
            expected_audience: String::new(),
            expected_issuer: DEFAULT_GCP_ISSUER.to_owned(),
            allowed_projects: Vec::new(),
            zone_to_region: HashMap::new(),
            allowed_regions: Vec::new(),
            max_clock_skew_secs: DEFAULT_GCP_MAX_CLOCK_SKEW_SECS,
            role: SvidRoleKind::Worker,
            trust_keys: Vec::new(),
            reject_replays: true,
        }
    }
}

struct ReplayCache {
    seen: HashSet<[u8; 32]>,
    order: VecDeque<[u8; 32]>,
}

impl ReplayCache {
    fn new() -> Self {
        Self {
            seen: HashSet::new(),
            order: VecDeque::new(),
        }
    }

    fn check_and_insert(&mut self, key: [u8; 32]) -> bool {
        if self.seen.contains(&key) {
            return false;
        }
        if self.seen.len() >= MAX_REPLAY_CACHE_LEN
            && let Some(oldest) = self.order.pop_front()
        {
            self.seen.remove(&oldest);
        }
        self.seen.insert(key);
        self.order.push_back(key);
        true
    }
}

/// GCP Compute Engine identity JWT [`NodeAttestor`] (`provider = "gcp"`).
pub struct GcpIdTokenAttestor {
    config: GcpIdTokenConfig,
    clock: ClockFn,
    replay_cache: Mutex<ReplayCache>,
}

impl GcpIdTokenAttestor {
    /// Creates a new [`GcpIdTokenAttestor`] after validating fail-closed configuration invariants.
    pub fn new(config: GcpIdTokenConfig) -> Result<Self, AttestationError> {
        validate_trust_domain(&config.trust_domain)
            .map_err(|e| AttestationError::InvalidEvidence(e.to_string()))?;

        if config.expected_audience.is_empty()
            || config.expected_issuer.is_empty()
            || config.allowed_projects.is_empty()
            || config.trust_keys.is_empty()
        {
            return Err(AttestationError::Unconfigured);
        }
        if config.max_clock_skew_secs < 0 {
            return Err(AttestationError::InvalidEvidence(
                "max_clock_skew_secs must be non-negative".into(),
            ));
        }
        if config.role == SvidRoleKind::Log {
            return Err(AttestationError::InvalidEvidence(
                "SvidRoleKind::Log requires a shard and cannot be minted from GCP instance identity alone".into(),
            ));
        }
        for key in &config.trust_keys {
            if key.kid.is_empty() {
                return Err(AttestationError::InvalidEvidence(
                    "GcpTrustKey kid must not be empty".into(),
                ));
            }
            if key.public_key_der.is_empty() {
                return Err(AttestationError::InvalidEvidence(format!(
                    "GcpTrustKey {:?} has empty public key",
                    key.kid
                )));
            }
            if key.algorithm == GcpJwtAlgorithm::EdDsa && key.public_key_der.len() != 32 {
                return Err(AttestationError::InvalidEvidence(format!(
                    "GcpTrustKey {:?} EdDSA public key must be 32 bytes",
                    key.kid
                )));
            }
        }

        Ok(Self {
            config,
            clock: system_clock(),
            replay_cache: Mutex::new(ReplayCache::new()),
        })
    }

    /// Overrides the clock used for `exp`, `iat`, and `nbf` validation (for deterministic tests).
    pub fn with_clock(mut self, clock: impl Fn() -> i64 + Send + Sync + 'static) -> Self {
        self.clock = Arc::new(clock);
        self
    }

    fn verify_signature(
        &self,
        key: &GcpTrustKey,
        signing_input: &[u8],
        signature: &[u8],
    ) -> Result<(), AttestationError> {
        match key.algorithm {
            GcpJwtAlgorithm::Rs256 => {
                UnparsedPublicKey::new(&RSA_PKCS1_2048_8192_SHA256, &key.public_key_der)
                    .verify(signing_input, signature)
                    .map_err(|_| {
                        AttestationError::InvalidEvidence("GCP JWT RS256 signature invalid".into())
                    })
            }
            GcpJwtAlgorithm::EdDsa => UnparsedPublicKey::new(&ED25519, &key.public_key_der)
                .verify(signing_input, signature)
                .map_err(|_| {
                    AttestationError::InvalidEvidence("GCP JWT EdDSA signature invalid".into())
                }),
        }
    }

    fn resolve_region(&self, zone: &str) -> Result<String, AttestationError> {
        let region = if let Some(mapped) = self.config.zone_to_region.get(zone) {
            mapped.clone()
        } else {
            derive_region_from_zone(zone)?
        };

        validate_segment(&region).map_err(|e| {
            AttestationError::InvalidEvidence(format!("invalid derived GCP region {region:?}: {e}"))
        })?;

        if !self.config.allowed_regions.is_empty() && !self.config.allowed_regions.contains(&region)
        {
            return Err(AttestationError::InvalidEvidence(format!(
                "GCP region {region:?} is not in allowed_regions"
            )));
        }

        Ok(region)
    }

    fn build_role(
        &self,
        region: String,
        instance_id: String,
    ) -> Result<SvidRole, AttestationError> {
        let role = match self.config.role {
            SvidRoleKind::Worker => SvidRole::worker(region, instance_id),
            SvidRoleKind::Switch => SvidRole::switch(region, instance_id),
            SvidRoleKind::Edge => SvidRole::edge(region, instance_id),
            SvidRoleKind::Api => SvidRole::api(region, instance_id),
            SvidRoleKind::Scheduler => SvidRole::scheduler(region, instance_id),
            SvidRoleKind::Membership => SvidRole::membership(region, instance_id),
            SvidRoleKind::Autoscaler => SvidRole::autoscaler(region, instance_id),
            SvidRoleKind::Log => {
                return Err(AttestationError::InvalidEvidence(
                    "SvidRoleKind::Log is not supported for GCP instance attestation".into(),
                ));
            }
        };
        Ok(role)
    }
}

impl NodeAttestor for GcpIdTokenAttestor {
    fn provider(&self) -> &str {
        "gcp"
    }

    fn attest(&self, evidence: &[u8]) -> Result<SvidId, AttestationError> {
        if evidence.is_empty() {
            return Err(AttestationError::InvalidEvidence("empty GCP JWT".into()));
        }
        if evidence.len() > MAX_GCP_JWT_LEN {
            return Err(AttestationError::InvalidEvidence(format!(
                "GCP JWT exceeds maximum size ({} > {MAX_GCP_JWT_LEN} bytes)",
                evidence.len()
            )));
        }
        let token = std::str::from_utf8(evidence)
            .map_err(|_| AttestationError::InvalidEvidence("GCP JWT is not valid UTF-8".into()))?;

        let mut parts = token.split('.');
        let b64_header = parts.next().unwrap_or("");
        let b64_payload = parts.next().ok_or_else(|| {
            AttestationError::InvalidEvidence("GCP JWT missing payload segment".into())
        })?;
        let b64_sig = parts.next().ok_or_else(|| {
            AttestationError::InvalidEvidence("GCP JWT missing signature segment".into())
        })?;
        if parts.next().is_some() {
            return Err(AttestationError::InvalidEvidence(
                "GCP JWT must have exactly 3 dot-separated segments".into(),
            ));
        }
        if b64_header.is_empty() || b64_payload.is_empty() || b64_sig.is_empty() {
            return Err(AttestationError::InvalidEvidence(
                "GCP JWT contains empty segment".into(),
            ));
        }

        // Decode and parse JWT header
        let header_bytes = base64url_decode(b64_header)?;
        let header_str = std::str::from_utf8(&header_bytes).map_err(|_| {
            AttestationError::InvalidEvidence("GCP JWT header is not valid UTF-8".into())
        })?;
        let header_val = parse_json(header_str)?;
        let header_obj = header_val.as_object().ok_or_else(|| {
            AttestationError::InvalidEvidence("GCP JWT header must be a JSON object".into())
        })?;
        let alg = require_str_field(header_obj, "alg")?;
        let kid = require_str_field(header_obj, "kid")?;

        // Match registered trust key by (kid, alg)
        let trust_key = self
            .config
            .trust_keys
            .iter()
            .find(|k| k.kid == kid && k.algorithm.as_jwt_alg() == alg)
            .ok_or_else(|| {
                AttestationError::InvalidEvidence(format!(
                    "no trusted GCP key matching kid={kid:?} and alg={alg:?}"
                ))
            })?;

        // Verify signature over raw ASCII "<b64_header>.<b64_payload>"
        let sig_bytes = base64url_decode(b64_sig)?;
        let signing_input_len = b64_header.len() + 1 + b64_payload.len();
        self.verify_signature(trust_key, &evidence[..signing_input_len], &sig_bytes)?;

        // Decode and parse JWT payload
        let payload_bytes = base64url_decode(b64_payload)?;
        let payload_str = std::str::from_utf8(&payload_bytes).map_err(|_| {
            AttestationError::InvalidEvidence("GCP JWT payload is not valid UTF-8".into())
        })?;
        let payload_val = parse_json(payload_str)?;
        let payload_obj = payload_val.as_object().ok_or_else(|| {
            AttestationError::InvalidEvidence("GCP JWT payload must be a JSON object".into())
        })?;

        let iss = require_str_field(payload_obj, "iss")?;
        if iss != self.config.expected_issuer {
            return Err(AttestationError::InvalidEvidence(format!(
                "GCP JWT issuer {iss:?} does not match expected {:?}",
                self.config.expected_issuer
            )));
        }

        let aud = require_str_field(payload_obj, "aud")?;
        if aud != self.config.expected_audience {
            return Err(AttestationError::InvalidEvidence(format!(
                "GCP JWT audience {aud:?} does not match expected {:?}",
                self.config.expected_audience
            )));
        }

        let exp = require_i64_field(payload_obj, "exp")?;
        let iat = require_i64_field(payload_obj, "iat")?;
        let nbf = optional_i64_field(payload_obj, "nbf")?;
        let jti = optional_str_field(payload_obj, "jti")?;

        let now = (self.clock)();
        let skew = self.config.max_clock_skew_secs;

        if exp < iat {
            return Err(AttestationError::InvalidEvidence(
                "GCP JWT exp precedes iat".into(),
            ));
        }
        if now > exp.saturating_add(skew) {
            return Err(AttestationError::InvalidEvidence(
                "GCP JWT has expired".into(),
            ));
        }
        if iat > now.saturating_add(skew) {
            return Err(AttestationError::InvalidEvidence(
                "GCP JWT iat is in the future".into(),
            ));
        }
        if let Some(nbf_ts) = nbf
            && nbf_ts > now.saturating_add(skew)
        {
            return Err(AttestationError::InvalidEvidence(
                "GCP JWT is not yet valid (nbf)".into(),
            ));
        }

        // Extract nested google.compute_engine.{project_id, zone, instance_id}
        let google_obj = payload_obj
            .get("google")
            .and_then(JsonValue::as_object)
            .ok_or_else(|| {
                AttestationError::InvalidEvidence("GCP JWT missing google object claim".into())
            })?;
        let gce_obj = google_obj
            .get("compute_engine")
            .and_then(JsonValue::as_object)
            .ok_or_else(|| {
                AttestationError::InvalidEvidence(
                    "GCP JWT missing google.compute_engine object claim".into(),
                )
            })?;

        let project_id = require_str_field(gce_obj, "project_id")?;
        if self.config.allowed_projects.is_empty()
            || !self.config.allowed_projects.iter().any(|p| p == project_id)
        {
            return Err(AttestationError::InvalidEvidence(format!(
                "GCP project_id {project_id:?} is not allowed"
            )));
        }

        let zone = require_str_field(gce_obj, "zone")?;
        let region = self.resolve_region(zone)?;

        let instance_id = extract_instance_id(gce_obj)?;
        validate_segment(&instance_id).map_err(|e| {
            AttestationError::InvalidEvidence(format!(
                "invalid GCP instance_id {instance_id:?}: {e}"
            ))
        })?;

        let role = self.build_role(region, instance_id)?;
        let svid_id = SvidId::from_role(&self.config.trust_domain, &role)
            .map_err(|e| AttestationError::InvalidEvidence(e.to_string()))?;

        // Replay protection (after signature and all claims are validated)
        if self.config.reject_replays {
            let replay_key = compute_replay_key(evidence, jti);
            let mut cache = self
                .replay_cache
                .lock()
                .expect("GcpIdTokenAttestor replay cache poisoned");
            if !cache.check_and_insert(replay_key) {
                return Err(AttestationError::InvalidEvidence(
                    "replayed GCP identity JWT".into(),
                ));
            }
        }

        Ok(svid_id)
    }
}

/// Signs a compact JWS (`<b64url(header)>.<b64url(payload)>.<b64url(sig)>`) with Ed25519
/// (`"alg": "EdDSA"`), intended for deterministic tests and local dev fixtures.
pub fn sign_gcp_jwt_eddsa(kid: &str, payload_json: &str, key: &Ed25519KeyPair) -> String {
    let header_json = format!(r#"{{"alg":"EdDSA","kid":"{kid}","typ":"JWT"}}"#);
    let b64_header = base64url_encode(header_json.as_bytes());
    let b64_payload = base64url_encode(payload_json.as_bytes());
    let signing_input = format!("{b64_header}.{b64_payload}");
    let sig = key.sign(signing_input.as_bytes());
    let b64_sig = base64url_encode(sig.as_ref());
    format!("{signing_input}.{b64_sig}")
}

fn compute_replay_key(raw_token: &[u8], jti: Option<&str>) -> [u8; 32] {
    let d = if let Some(jti) = jti {
        let mut buf = Vec::with_capacity(4 + jti.len());
        buf.extend_from_slice(b"jti:");
        buf.extend_from_slice(jti.as_bytes());
        digest(&SHA256, &buf)
    } else {
        digest(&SHA256, raw_token)
    };
    let mut out = [0u8; 32];
    out.copy_from_slice(d.as_ref());
    out
}

fn derive_region_from_zone(zone: &str) -> Result<String, AttestationError> {
    let (region, suffix) = zone.rsplit_once('-').ok_or_else(|| {
        AttestationError::InvalidEvidence(format!(
            "cannot derive GCP region from zone {zone:?}: missing '-<zone-letter>' suffix"
        ))
    })?;
    if region.is_empty() || suffix.len() != 1 || !suffix.as_bytes()[0].is_ascii_lowercase() {
        return Err(AttestationError::InvalidEvidence(format!(
            "cannot derive GCP region from zone {zone:?}: invalid zone suffix {suffix:?}"
        )));
    }
    Ok(region.to_owned())
}

fn require_str_field<'a>(
    obj: &'a HashMap<String, JsonValue>,
    key: &str,
) -> Result<&'a str, AttestationError> {
    match obj.get(key) {
        Some(JsonValue::String(s)) => Ok(s.as_str()),
        Some(_) => Err(AttestationError::InvalidEvidence(format!(
            "GCP JWT claim {key:?} must be a string"
        ))),
        None => Err(AttestationError::InvalidEvidence(format!(
            "GCP JWT missing required claim {key:?}"
        ))),
    }
}

fn optional_str_field<'a>(
    obj: &'a HashMap<String, JsonValue>,
    key: &str,
) -> Result<Option<&'a str>, AttestationError> {
    match obj.get(key) {
        None | Some(JsonValue::Null) => Ok(None),
        Some(JsonValue::String(s)) => Ok(Some(s.as_str())),
        Some(_) => Err(AttestationError::InvalidEvidence(format!(
            "GCP JWT claim {key:?} must be a string"
        ))),
    }
}

fn require_i64_field(obj: &HashMap<String, JsonValue>, key: &str) -> Result<i64, AttestationError> {
    match obj.get(key) {
        Some(JsonValue::Int(v)) => Ok(*v),
        Some(_) => Err(AttestationError::InvalidEvidence(format!(
            "GCP JWT claim {key:?} must be an integer"
        ))),
        None => Err(AttestationError::InvalidEvidence(format!(
            "GCP JWT missing required claim {key:?}"
        ))),
    }
}

fn optional_i64_field(
    obj: &HashMap<String, JsonValue>,
    key: &str,
) -> Result<Option<i64>, AttestationError> {
    match obj.get(key) {
        None | Some(JsonValue::Null) => Ok(None),
        Some(JsonValue::Int(v)) => Ok(Some(*v)),
        Some(_) => Err(AttestationError::InvalidEvidence(format!(
            "GCP JWT claim {key:?} must be an integer"
        ))),
    }
}

fn extract_instance_id(gce_obj: &HashMap<String, JsonValue>) -> Result<String, AttestationError> {
    match gce_obj.get("instance_id") {
        Some(JsonValue::String(s)) if !s.is_empty() => Ok(s.clone()),
        Some(JsonValue::Int(v)) if *v >= 0 => Ok(v.to_string()),
        Some(JsonValue::Uint(v)) => Ok(v.to_string()),
        Some(_) => Err(AttestationError::InvalidEvidence(
            "GCP JWT claim google.compute_engine.instance_id must be a non-empty string or non-negative integer".into(),
        )),
        None => Err(AttestationError::InvalidEvidence(
            "GCP JWT missing required claim google.compute_engine.instance_id".into(),
        )),
    }
}

// ============================================================================
// RFC 4648 URL-safe base64 (no padding)
// ============================================================================

const B64URL_ALPHABET: &[u8; 64] =
    b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";

fn base64url_encode(input: &[u8]) -> String {
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0];
        let b1 = if chunk.len() > 1 { chunk[1] } else { 0 };
        let b2 = if chunk.len() > 2 { chunk[2] } else { 0 };

        out.push(B64URL_ALPHABET[(b0 >> 2) as usize] as char);
        out.push(B64URL_ALPHABET[(((b0 & 0x03) << 4) | (b1 >> 4)) as usize] as char);
        if chunk.len() > 1 {
            out.push(B64URL_ALPHABET[(((b1 & 0x0f) << 2) | (b2 >> 6)) as usize] as char);
        }
        if chunk.len() > 2 {
            out.push(B64URL_ALPHABET[(b2 & 0x3f) as usize] as char);
        }
    }
    out
}

fn base64url_decode(input: &str) -> Result<Vec<u8>, AttestationError> {
    let bytes = input.as_bytes();
    if bytes.len() % 4 == 1 {
        return Err(AttestationError::InvalidEvidence(
            "invalid base64url length (mod 4 == 1)".into(),
        ));
    }
    let mut out = Vec::with_capacity((bytes.len() * 3) / 4);
    for chunk in bytes.chunks(4) {
        let mut vals = [0u8; 4];
        for (i, &b) in chunk.iter().enumerate() {
            vals[i] = decode_b64url_char(b)?;
        }
        out.push((vals[0] << 2) | (vals[1] >> 4));
        if chunk.len() == 2 {
            if vals[1] & 0x0f != 0 {
                return Err(AttestationError::InvalidEvidence(
                    "non-canonical base64url trailing bits".into(),
                ));
            }
        } else if chunk.len() == 3 {
            if vals[2] & 0x03 != 0 {
                return Err(AttestationError::InvalidEvidence(
                    "non-canonical base64url trailing bits".into(),
                ));
            }
            out.push((vals[1] << 4) | (vals[2] >> 2));
        } else {
            out.push((vals[1] << 4) | (vals[2] >> 2));
            out.push((vals[2] << 6) | vals[3]);
        }
    }
    Ok(out)
}

fn decode_b64url_char(b: u8) -> Result<u8, AttestationError> {
    match b {
        b'A'..=b'Z' => Ok(b - b'A'),
        b'a'..=b'z' => Ok(b - b'a' + 26),
        b'0'..=b'9' => Ok(b - b'0' + 52),
        b'-' => Ok(62),
        b'_' => Ok(63),
        _ => Err(AttestationError::InvalidEvidence(format!(
            "invalid base64url byte 0x{b:02x}"
        ))),
    }
}

// ============================================================================
// Minimal, strict, zero-dependency JSON parser for JWT header & payload
// ============================================================================

#[derive(Debug, Clone, PartialEq)]
enum JsonValue {
    Null,
    Bool(bool),
    Int(i64),
    Uint(u64),
    Float,
    String(String),
    Array(Vec<JsonValue>),
    Object(HashMap<String, JsonValue>),
}

impl JsonValue {
    fn as_object(&self) -> Option<&HashMap<String, JsonValue>> {
        match self {
            Self::Object(map) => Some(map),
            _ => None,
        }
    }
}

struct JsonParser<'a> {
    input: &'a str,
    bytes: &'a [u8],
    pos: usize,
}

fn parse_json(input: &str) -> Result<JsonValue, AttestationError> {
    let mut parser = JsonParser {
        input,
        bytes: input.as_bytes(),
        pos: 0,
    };
    parser.skip_ws();
    let val = parser.parse_value(0)?;
    parser.skip_ws();
    if parser.pos != parser.bytes.len() {
        return Err(AttestationError::InvalidEvidence(
            "trailing garbage after JSON value".into(),
        ));
    }
    Ok(val)
}

impl<'a> JsonParser<'a> {
    fn skip_ws(&mut self) {
        while self.pos < self.bytes.len()
            && matches!(self.bytes[self.pos], b' ' | b'\t' | b'\r' | b'\n')
        {
            self.pos += 1;
        }
    }

    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    fn parse_value(&mut self, depth: usize) -> Result<JsonValue, AttestationError> {
        if depth > MAX_JSON_DEPTH {
            return Err(AttestationError::InvalidEvidence(
                "JSON nesting depth limit exceeded".into(),
            ));
        }
        self.skip_ws();
        let b = self.peek().ok_or_else(|| {
            AttestationError::InvalidEvidence("unexpected EOF in JSON value".into())
        })?;
        match b {
            b'{' => self.parse_object(depth + 1),
            b'[' => self.parse_array(depth + 1),
            b'"' => self.parse_string().map(JsonValue::String),
            b't' => self.expect_literal(b"true", JsonValue::Bool(true)),
            b'f' => self.expect_literal(b"false", JsonValue::Bool(false)),
            b'n' => self.expect_literal(b"null", JsonValue::Null),
            b'-' | b'0'..=b'9' => self.parse_number(),
            other => Err(AttestationError::InvalidEvidence(format!(
                "unexpected byte 0x{other:02x} in JSON"
            ))),
        }
    }

    fn expect_literal(
        &mut self,
        lit: &[u8],
        val: JsonValue,
    ) -> Result<JsonValue, AttestationError> {
        if self.bytes[self.pos..].starts_with(lit) {
            self.pos += lit.len();
            Ok(val)
        } else {
            Err(AttestationError::InvalidEvidence(
                "invalid JSON literal".into(),
            ))
        }
    }

    fn parse_object(&mut self, depth: usize) -> Result<JsonValue, AttestationError> {
        self.pos += 1; // '{'
        self.skip_ws();
        let mut map = HashMap::new();
        if self.peek() == Some(b'}') {
            self.pos += 1;
            return Ok(JsonValue::Object(map));
        }
        loop {
            self.skip_ws();
            let key = self.parse_string()?;
            self.skip_ws();
            if self.peek() != Some(b':') {
                return Err(AttestationError::InvalidEvidence(
                    "expected ':' in JSON object".into(),
                ));
            }
            self.pos += 1;
            let val = self.parse_value(depth)?;
            if map.insert(key, val).is_some() {
                return Err(AttestationError::InvalidEvidence(
                    "duplicate key in JSON object".into(),
                ));
            }
            self.skip_ws();
            match self.peek() {
                Some(b',') => {
                    self.pos += 1;
                }
                Some(b'}') => {
                    self.pos += 1;
                    return Ok(JsonValue::Object(map));
                }
                _ => {
                    return Err(AttestationError::InvalidEvidence(
                        "expected ',' or '}' in JSON object".into(),
                    ));
                }
            }
        }
    }

    fn parse_array(&mut self, depth: usize) -> Result<JsonValue, AttestationError> {
        self.pos += 1; // '['
        self.skip_ws();
        let mut items = Vec::new();
        if self.peek() == Some(b']') {
            self.pos += 1;
            return Ok(JsonValue::Array(items));
        }
        loop {
            let val = self.parse_value(depth)?;
            items.push(val);
            self.skip_ws();
            match self.peek() {
                Some(b',') => {
                    self.pos += 1;
                }
                Some(b']') => {
                    self.pos += 1;
                    return Ok(JsonValue::Array(items));
                }
                _ => {
                    return Err(AttestationError::InvalidEvidence(
                        "expected ',' or ']' in JSON array".into(),
                    ));
                }
            }
        }
    }

    fn parse_string(&mut self) -> Result<String, AttestationError> {
        if self.peek() != Some(b'"') {
            return Err(AttestationError::InvalidEvidence(
                "expected '\"' starting JSON string".into(),
            ));
        }
        self.pos += 1;
        let mut out = String::new();
        let mut chunk_start = self.pos;
        while self.pos < self.bytes.len() {
            let b = self.bytes[self.pos];
            match b {
                b'"' => {
                    out.push_str(&self.input[chunk_start..self.pos]);
                    self.pos += 1;
                    return Ok(out);
                }
                b'\\' => {
                    out.push_str(&self.input[chunk_start..self.pos]);
                    self.pos += 1;
                    let esc = self.peek().ok_or_else(|| {
                        AttestationError::InvalidEvidence("unterminated JSON escape".into())
                    })?;
                    self.pos += 1;
                    match esc {
                        b'"' => out.push('"'),
                        b'\\' => out.push('\\'),
                        b'/' => out.push('/'),
                        b'b' => out.push('\u{0008}'),
                        b'f' => out.push('\u{000c}'),
                        b'n' => out.push('\n'),
                        b'r' => out.push('\r'),
                        b't' => out.push('\t'),
                        b'u' => {
                            let code = self.parse_hex4()?;
                            let ch = char::from_u32(u32::from(code)).ok_or_else(|| {
                                AttestationError::InvalidEvidence(
                                    "unsupported JSON unicode surrogate escape".into(),
                                )
                            })?;
                            out.push(ch);
                        }
                        _ => {
                            return Err(AttestationError::InvalidEvidence(
                                "unsupported JSON escape sequence".into(),
                            ));
                        }
                    }
                    chunk_start = self.pos;
                }
                c if c < 0x20 => {
                    return Err(AttestationError::InvalidEvidence(
                        "unescaped control character in JSON string".into(),
                    ));
                }
                _ => {
                    self.pos += 1;
                }
            }
        }
        Err(AttestationError::InvalidEvidence(
            "unterminated JSON string".into(),
        ))
    }

    fn parse_hex4(&mut self) -> Result<u16, AttestationError> {
        if self.pos + 4 > self.bytes.len() {
            return Err(AttestationError::InvalidEvidence(
                "truncated JSON \\uXXXX escape".into(),
            ));
        }
        let hex_str = &self.input[self.pos..self.pos + 4];
        self.pos += 4;
        u16::from_str_radix(hex_str, 16)
            .map_err(|_| AttestationError::InvalidEvidence("invalid JSON \\uXXXX hex".into()))
    }

    fn parse_number(&mut self) -> Result<JsonValue, AttestationError> {
        let start = self.pos;
        if self.peek() == Some(b'-') {
            self.pos += 1;
        }
        match self.peek() {
            Some(b'0') => {
                self.pos += 1;
            }
            Some(b'1'..=b'9') => {
                self.pos += 1;
                while matches!(self.peek(), Some(b'0'..=b'9')) {
                    self.pos += 1;
                }
            }
            _ => {
                return Err(AttestationError::InvalidEvidence(
                    "invalid JSON number".into(),
                ));
            }
        }
        let mut is_float = false;
        if self.peek() == Some(b'.') {
            is_float = true;
            self.pos += 1;
            if !matches!(self.peek(), Some(b'0'..=b'9')) {
                return Err(AttestationError::InvalidEvidence(
                    "invalid JSON fraction".into(),
                ));
            }
            while matches!(self.peek(), Some(b'0'..=b'9')) {
                self.pos += 1;
            }
        }
        if matches!(self.peek(), Some(b'e' | b'E')) {
            is_float = true;
            self.pos += 1;
            if matches!(self.peek(), Some(b'+' | b'-')) {
                self.pos += 1;
            }
            if !matches!(self.peek(), Some(b'0'..=b'9')) {
                return Err(AttestationError::InvalidEvidence(
                    "invalid JSON exponent".into(),
                ));
            }
            while matches!(self.peek(), Some(b'0'..=b'9')) {
                self.pos += 1;
            }
        }
        let slice = &self.input[start..self.pos];
        if is_float {
            Ok(JsonValue::Float)
        } else if let Ok(v) = slice.parse::<i64>() {
            Ok(JsonValue::Int(v))
        } else if let Ok(v) = slice.parse::<u64>() {
            Ok(JsonValue::Uint(v))
        } else {
            Err(AttestationError::InvalidEvidence(
                "JSON integer out of range".into(),
            ))
        }
    }
}
