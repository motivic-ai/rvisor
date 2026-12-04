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
use rvisor_common::json::{
    Map, Value, opt_i64, opt_str, parse_str as parse_json_str, req_i64, req_object, req_str,
};

use crate::attest::{AttestationError, NodeAttestor};
use crate::base64url;
use crate::ca::now_unix_secs;
use crate::identity::{SvidId, SvidRole, SvidRoleKind, validate_segment, validate_trust_domain};

/// Default JWT issuer for GCP Compute Engine identity tokens.
pub const DEFAULT_GCP_ISSUER: &str = "https://accounts.google.com";

/// Default allowed clock skew (seconds) for `exp`, `iat`, and `nbf` checks.
pub const DEFAULT_GCP_MAX_CLOCK_SKEW_SECS: i64 = 60;

/// Maximum permitted compact JWS token size (16 KiB).
pub const MAX_GCP_JWT_LEN: usize = 16 * 1024;

const MAX_REPLAY_CACHE_LEN: usize = 4096;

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
        let header_bytes = base64url::decode(b64_header)
            .map_err(|e| AttestationError::InvalidEvidence(e.to_string()))?;
        let header_str = std::str::from_utf8(&header_bytes).map_err(|_| {
            AttestationError::InvalidEvidence("GCP JWT header is not valid UTF-8".into())
        })?;
        let header_val = parse_json(header_str)?;
        let header_obj = header_val.as_object().ok_or_else(|| {
            AttestationError::InvalidEvidence("GCP JWT header must be a JSON object".into())
        })?;
        let alg = req_str(header_obj, "alg").map_err(json_err)?;
        let kid = req_str(header_obj, "kid").map_err(json_err)?;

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
        let sig_bytes = base64url::decode(b64_sig)
            .map_err(|e| AttestationError::InvalidEvidence(e.to_string()))?;
        let signing_input_len = b64_header.len() + 1 + b64_payload.len();
        self.verify_signature(trust_key, &evidence[..signing_input_len], &sig_bytes)?;

        // Decode and parse JWT payload
        let payload_bytes = base64url::decode(b64_payload)
            .map_err(|e| AttestationError::InvalidEvidence(e.to_string()))?;
        let payload_str = std::str::from_utf8(&payload_bytes).map_err(|_| {
            AttestationError::InvalidEvidence("GCP JWT payload is not valid UTF-8".into())
        })?;
        let payload_val = parse_json(payload_str)?;
        let payload_obj = payload_val.as_object().ok_or_else(|| {
            AttestationError::InvalidEvidence("GCP JWT payload must be a JSON object".into())
        })?;

        let iss = req_str(payload_obj, "iss").map_err(json_err)?;
        if iss != self.config.expected_issuer {
            return Err(AttestationError::InvalidEvidence(format!(
                "GCP JWT issuer {iss:?} does not match expected {:?}",
                self.config.expected_issuer
            )));
        }

        let aud = req_str(payload_obj, "aud").map_err(json_err)?;
        if aud != self.config.expected_audience {
            return Err(AttestationError::InvalidEvidence(format!(
                "GCP JWT audience {aud:?} does not match expected {:?}",
                self.config.expected_audience
            )));
        }

        let exp = req_i64(payload_obj, "exp").map_err(json_err)?;
        let iat = req_i64(payload_obj, "iat").map_err(json_err)?;
        let nbf = opt_i64(payload_obj, "nbf").map_err(json_err)?;
        let jti = opt_str(payload_obj, "jti").map_err(json_err)?;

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
        let google_obj = req_object(payload_obj, "google").map_err(|_| {
            AttestationError::InvalidEvidence("GCP JWT missing google object claim".into())
        })?;
        let gce_obj = req_object(google_obj, "compute_engine").map_err(|_| {
            AttestationError::InvalidEvidence(
                "GCP JWT missing google.compute_engine object claim".into(),
            )
        })?;

        let project_id = req_str(gce_obj, "project_id").map_err(json_err)?;
        if self.config.allowed_projects.is_empty()
            || !self.config.allowed_projects.iter().any(|p| p == project_id)
        {
            return Err(AttestationError::InvalidEvidence(format!(
                "GCP project_id {project_id:?} is not allowed"
            )));
        }

        let zone = req_str(gce_obj, "zone").map_err(json_err)?;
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
    let b64_header = base64url::encode(header_json.as_bytes());
    let b64_payload = base64url::encode(payload_json.as_bytes());
    let signing_input = format!("{b64_header}.{b64_payload}");
    let sig = key.sign(signing_input.as_bytes());
    let b64_sig = base64url::encode(sig.as_ref());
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

/// Verify that an already syntax-validated RFC 8259 JSON string contains no duplicate object keys
/// at any nesting depth (including keys that collide after JSON string unescaping such as `\u0061`).
pub(crate) fn reject_duplicate_json_keys(input: &str) -> Result<(), String> {
    enum Frame {
        Array,
        Object {
            keys: std::collections::HashSet<String>,
            expect_key: bool,
        },
    }

    let bytes = input.as_bytes();
    let mut stack: Vec<Frame> = Vec::new();
    let mut i = 0usize;
    while i < bytes.len() {
        match bytes[i] {
            b'{' => {
                stack.push(Frame::Object {
                    keys: std::collections::HashSet::new(),
                    expect_key: true,
                });
                i += 1;
            }
            b'[' => {
                stack.push(Frame::Array);
                i += 1;
            }
            b'}' | b']' => {
                stack.pop();
                i += 1;
            }
            b',' => {
                if let Some(Frame::Object { expect_key, .. }) = stack.last_mut() {
                    *expect_key = true;
                }
                i += 1;
            }
            b':' => {
                if let Some(Frame::Object { expect_key, .. }) = stack.last_mut() {
                    *expect_key = false;
                }
                i += 1;
            }
            b'"' => {
                let start = i;
                i += 1;
                let mut escaped = false;
                while i < bytes.len() {
                    let b = bytes[i];
                    i += 1;
                    if escaped {
                        escaped = false;
                    } else if b == b'\\' {
                        escaped = true;
                    } else if b == b'"' {
                        break;
                    }
                }
                if let Some(Frame::Object { keys, expect_key }) = stack.last_mut()
                    && *expect_key
                {
                    let raw = &input[start..i];
                    let Value::String(decoded) =
                        parse_json_str(raw, raw.len()).map_err(|e| e.to_string())?
                    else {
                        return Err(format!("expected JSON key string, got {raw:?}"));
                    };
                    if !keys.insert(decoded.clone()) {
                        return Err(format!("duplicate JSON object key {decoded:?}"));
                    }
                    *expect_key = false;
                }
            }
            _ => i += 1,
        }
    }
    Ok(())
}

fn parse_json(input: &str) -> Result<Value, AttestationError> {
    let val = parse_json_str(input, MAX_GCP_JWT_LEN).map_err(json_err)?;
    reject_duplicate_json_keys(input)
        .map_err(|msg| AttestationError::InvalidEvidence(format!("GCP JWT {msg}")))?;
    Ok(val)
}

fn json_err(err: rvisor_common::json::JsonError) -> AttestationError {
    AttestationError::InvalidEvidence(format!("GCP JWT {err}"))
}

fn extract_instance_id(gce_obj: &Map<String, Value>) -> Result<String, AttestationError> {
    match gce_obj.get("instance_id") {
        Some(Value::String(s)) if !s.is_empty() => Ok(s.clone()),
        Some(Value::Number(n)) if n.as_u64().is_some() => Ok(n.as_u64().unwrap().to_string()),
        Some(_) => Err(AttestationError::InvalidEvidence(
            "GCP JWT claim google.compute_engine.instance_id must be a non-empty string or non-negative integer".into(),
        )),
        None => Err(AttestationError::InvalidEvidence(
            "GCP JWT missing required claim google.compute_engine.instance_id".into(),
        )),
    }
}
