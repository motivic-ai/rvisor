//! Signed release manifests, `SHA256SUMS` verification, and release source resolution.

use std::fs::File;
use std::io::{self, Read};
use std::path::{Path, PathBuf};

use ring::digest::{Context, SHA256};
use ring::rand::SystemRandom;
use ring::signature::{ED25519, Ed25519KeyPair, KeyPair, UnparsedPublicKey};
use rvisor_common::{base64, hex};

use crate::json::{JsonObject, JsonValue, parse_json};

/// Supported release target architectures.
pub const SUPPORTED_ARCHES: [&str; 2] = ["x86_64", "arm64"];

/// Single artifact entry in a [`ReleaseManifest`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ReleaseArtifact {
    pub name: String,
    pub filename: String,
    pub sha256: String,
    pub size_bytes: u64,
}

impl ReleaseArtifact {
    pub fn to_json_value(&self) -> JsonValue {
        let mut obj = JsonObject::new();
        obj.insert("name".into(), JsonValue::from(self.name.as_str()));
        obj.insert("filename".into(), JsonValue::from(self.filename.as_str()));
        obj.insert("sha256".into(), JsonValue::from(self.sha256.as_str()));
        obj.insert("size_bytes".into(), JsonValue::from(self.size_bytes));
        JsonValue::Object(obj)
    }

    pub fn from_json_value(val: &JsonValue) -> Result<Self, String> {
        let obj = val
            .as_object()
            .ok_or_else(|| "release artifact must be a JSON object".to_owned())?;
        let name = req_str(obj, "name")?;
        let filename = req_str(obj, "filename")?;
        let sha256 = req_str(obj, "sha256")?;
        validate_sha256_hex(&sha256)?;
        let size_bytes = obj
            .get("size_bytes")
            .and_then(JsonValue::as_u64)
            .ok_or_else(|| "release artifact missing u64 `size_bytes`".to_owned())?;
        Ok(Self {
            name,
            filename,
            sha256,
            size_bytes,
        })
    }
}

/// Signed release manifest (`manifest.json`) for one `(version, arch)` bundle.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ReleaseManifest {
    pub version: String,
    pub arch: String,
    pub artifacts: Vec<ReleaseArtifact>,
    pub created_at_unix_ms: u64,
    pub signature_ed25519_b64: String,
    pub public_key_ed25519_b64: String,
}

/// Validate that `val` is a single safe path/key segment (no `/`, `\`, `.`, `..`, whitespace, or control chars).
pub fn validate_path_segment(val: &str, label: &str) -> Result<(), String> {
    if val.is_empty() || val == "." || val == ".." {
        return Err(format!("{label} `{val}` must be a plain single segment"));
    }
    if val
        .bytes()
        .any(|b| b == b'/' || b == b'\\' || b.is_ascii_whitespace() || b < 0x20 || b == 0x7f)
    {
        return Err(format!(
            "{label} `{val}` contains disallowed path or control characters"
        ));
    }
    Ok(())
}

impl ReleaseManifest {
    /// Validate architecture and field invariants (independent of signature).
    pub fn validate_fields(&self) -> Result<(), String> {
        validate_path_segment(&self.version, "release manifest `version`")?;
        validate_arch(&self.arch)?;
        if self.artifacts.is_empty() {
            return Err("release manifest must contain at least one artifact".to_owned());
        }
        let mut seen_filenames = std::collections::BTreeSet::new();
        for art in &self.artifacts {
            if art.name.trim().is_empty() {
                return Err("release artifact `name` must not be empty".to_owned());
            }
            validate_path_segment(&art.filename, "release artifact `filename`")?;
            if !seen_filenames.insert(art.filename.as_str()) {
                return Err(format!(
                    "duplicate release artifact filename `{}`",
                    art.filename
                ));
            }
            validate_sha256_hex(&art.sha256)?;
        }
        Ok(())
    }

    /// Canonical UTF-8 bytes signed by Ed25519 (excludes signature fields).
    pub fn canonical_signing_bytes(&self) -> Vec<u8> {
        let mut sorted = self.artifacts.clone();
        sorted.sort_by(|a, b| {
            a.filename
                .cmp(&b.filename)
                .then_with(|| a.name.cmp(&b.name))
        });
        let mut obj = JsonObject::new();
        obj.insert("version".into(), JsonValue::from(self.version.as_str()));
        obj.insert("arch".into(), JsonValue::from(self.arch.as_str()));
        obj.insert(
            "created_at_unix_ms".into(),
            JsonValue::from(self.created_at_unix_ms),
        );
        obj.insert(
            "artifacts".into(),
            JsonValue::Array(sorted.iter().map(ReleaseArtifact::to_json_value).collect()),
        );
        JsonValue::Object(obj).to_json_string().into_bytes()
    }

    /// Sign this manifest in-place using a PKCS#8 Ed25519 private key.
    pub fn sign(&mut self, pkcs8_key: &[u8]) -> Result<(), String> {
        self.validate_fields()?;
        let key_pair = Ed25519KeyPair::from_pkcs8(pkcs8_key)
            .map_err(|e| format!("invalid Ed25519 PKCS#8 signing key: {e}"))?;
        let payload = self.canonical_signing_bytes();
        let sig = key_pair.sign(&payload);
        self.public_key_ed25519_b64 = base64::encode_std(key_pair.public_key().as_ref());
        self.signature_ed25519_b64 = base64::encode_std(sig.as_ref());
        Ok(())
    }

    /// Verify the Ed25519 signature against `expected_public_key_b64` (if provided)
    /// and against the manifest's embedded public key.
    pub fn verify(&self, expected_public_key_b64: Option<&str>) -> Result<(), String> {
        self.validate_fields()?;
        if self.public_key_ed25519_b64.is_empty() || self.signature_ed25519_b64.is_empty() {
            return Err("release manifest is unsigned".to_owned());
        }
        if let Some(expected) = expected_public_key_b64
            && self.public_key_ed25519_b64 != expected.trim()
        {
            return Err("release manifest public key does not match expected key".to_owned());
        }
        let pub_bytes = base64::decode_std(&self.public_key_ed25519_b64)
            .map_err(|e| format!("invalid base64 public key: {e}"))?;
        let sig_bytes = base64::decode_std(&self.signature_ed25519_b64)
            .map_err(|e| format!("invalid base64 signature: {e}"))?;
        let verifier = UnparsedPublicKey::new(&ED25519, pub_bytes);
        let payload = self.canonical_signing_bytes();
        verifier
            .verify(&payload, &sig_bytes)
            .map_err(|_| "Ed25519 signature verification failed".to_owned())
    }

    /// Serialize to a pretty-printed JSON document.
    pub fn to_json_pretty(&self) -> String {
        let mut obj = JsonObject::new();
        obj.insert("version".into(), JsonValue::from(self.version.as_str()));
        obj.insert("arch".into(), JsonValue::from(self.arch.as_str()));
        obj.insert(
            "created_at_unix_ms".into(),
            JsonValue::from(self.created_at_unix_ms),
        );
        obj.insert(
            "artifacts".into(),
            JsonValue::Array(
                self.artifacts
                    .iter()
                    .map(ReleaseArtifact::to_json_value)
                    .collect(),
            ),
        );
        obj.insert(
            "signature_ed25519_b64".into(),
            JsonValue::from(self.signature_ed25519_b64.as_str()),
        );
        obj.insert(
            "public_key_ed25519_b64".into(),
            JsonValue::from(self.public_key_ed25519_b64.as_str()),
        );
        JsonValue::Object(obj).to_json_pretty()
    }

    /// Parse from a JSON string.
    pub fn from_json_str(raw: &str) -> Result<Self, String> {
        let val = parse_json(raw).map_err(|e| format!("invalid manifest JSON: {e}"))?;
        let obj = val
            .as_object()
            .ok_or_else(|| "manifest JSON must be an object".to_owned())?;
        let version = req_str(obj, "version")?;
        let arch = req_str(obj, "arch")?;
        let created_at_unix_ms = obj
            .get("created_at_unix_ms")
            .and_then(JsonValue::as_u64)
            .ok_or_else(|| "manifest missing u64 `created_at_unix_ms`".to_owned())?;
        let arr = obj
            .get("artifacts")
            .and_then(JsonValue::as_array)
            .ok_or_else(|| "manifest missing array `artifacts`".to_owned())?;
        let mut artifacts = Vec::with_capacity(arr.len());
        for item in arr {
            artifacts.push(ReleaseArtifact::from_json_value(item)?);
        }
        let signature_ed25519_b64 = obj
            .get("signature_ed25519_b64")
            .and_then(JsonValue::as_str)
            .unwrap_or_default()
            .to_owned();
        let public_key_ed25519_b64 = obj
            .get("public_key_ed25519_b64")
            .and_then(JsonValue::as_str)
            .unwrap_or_default()
            .to_owned();
        let manifest = Self {
            version,
            arch,
            artifacts,
            created_at_unix_ms,
            signature_ed25519_b64,
            public_key_ed25519_b64,
        };
        manifest.validate_fields()?;
        Ok(manifest)
    }
}

/// Generate a fresh Ed25519 keypair, returning `(pkcs8_der_bytes, public_key_b64)`.
pub fn generate_ed25519_keypair() -> Result<(Vec<u8>, String), String> {
    let rng = SystemRandom::new();
    let pkcs8 = Ed25519KeyPair::generate_pkcs8(&rng)
        .map_err(|_| "failed to generate Ed25519 keypair".to_owned())?;
    let kp = Ed25519KeyPair::from_pkcs8(pkcs8.as_ref())
        .map_err(|e| format!("failed to load generated Ed25519 keypair: {e}"))?;
    let pub_b64 = base64::encode_std(kp.public_key().as_ref());
    Ok((pkcs8.as_ref().to_vec(), pub_b64))
}

/// Compute lowercase hex SHA-256 of an in-memory byte slice.
pub fn sha256_bytes(data: &[u8]) -> String {
    let digest = ring::digest::digest(&SHA256, data);
    hex::encode_lower(digest.as_ref())
}

/// Compute lowercase hex SHA-256 and byte length of a file on disk.
pub fn sha256_file(path: &Path) -> io::Result<(String, u64)> {
    let mut file = File::open(path)?;
    let mut ctx = Context::new(&SHA256);
    let mut buf = [0u8; 64 * 1024];
    let mut total = 0u64;
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        ctx.update(&buf[..n]);
        total += n as u64;
    }
    let digest = ctx.finish();
    Ok((hex::encode_lower(digest.as_ref()), total))
}

/// Verify that `path` matches `expected_sha256` (lowercase or uppercase 64-hex).
pub fn verify_sha256_file(path: &Path, expected_sha256: &str) -> Result<(), String> {
    validate_sha256_hex(expected_sha256)?;
    let (actual, _) =
        sha256_file(path).map_err(|e| format!("failed to hash `{}`: {e}", path.display()))?;
    if !actual.eq_ignore_ascii_case(expected_sha256) {
        return Err(format!(
            "SHA-256 mismatch for `{}`: expected {}, got {actual}",
            path.display(),
            expected_sha256.to_ascii_lowercase()
        ));
    }
    Ok(())
}

/// Render a deterministic GNU `sha256sum`-compatible `SHA256SUMS` file sorted by filename.
pub fn render_sha256sums(artifacts: &[ReleaseArtifact]) -> String {
    let mut sorted = artifacts.to_vec();
    sorted.sort_by(|a, b| a.filename.cmp(&b.filename));
    let mut out = String::new();
    for art in &sorted {
        out.push_str(&art.sha256.to_ascii_lowercase());
        out.push_str("  ");
        out.push_str(&art.filename);
        out.push('\n');
    }
    out
}

/// Verify every entry in a `SHA256SUMS` text against files inside `dir`.
pub fn verify_sha256sums(dir: &Path, sha256sums: &str) -> Result<usize, String> {
    let mut verified = 0usize;
    for (idx, line) in sha256sums.lines().enumerate() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let Some((digest, rest)) = trimmed.split_once("  ") else {
            return Err(format!("malformed SHA256SUMS line {}", idx + 1));
        };
        let filename = rest.trim();
        validate_path_segment(filename, &format!("SHA256SUMS line {} filename", idx + 1))?;
        verify_sha256_file(&dir.join(filename), digest)?;
        verified += 1;
    }
    if verified == 0 {
        return Err("SHA256SUMS contains no entries".to_owned());
    }
    Ok(verified)
}

/// Where fleet nodes fetch release artifacts from.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ReleaseSource {
    S3 {
        bucket: String,
        prefix: String,
        region: String,
        endpoint: Option<String>,
    },
    LocalDir(PathBuf),
    HttpsUrl(String),
}

/// Resolved release source configuration, including optional control-plane artifact seeding.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ReleaseSourceConfig {
    pub source: ReleaseSource,
    pub seed_from_cp: bool,
}

impl ReleaseSource {
    /// Parse a release source URI (`s3://bucket[/prefix]`, `https://...`, `http://...`, or local path).
    pub fn parse(raw: &str, region: Option<&str>, endpoint: Option<&str>) -> Result<Self, String> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err("release source must not be empty".to_owned());
        }
        if let Some(rest) = trimmed.strip_prefix("s3://") {
            let (bucket, prefix) = match rest.split_once('/') {
                Some((b, p)) => (b, p.trim_matches('/')),
                None => (rest, ""),
            };
            if bucket.is_empty()
                || bucket.contains(' ')
                || bucket.contains('?')
                || bucket.contains('#')
            {
                return Err(format!("invalid S3 bucket in `{trimmed}`"));
            }
            let region = region
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("us-east-1")
                .to_owned();
            let endpoint = endpoint
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned);
            Ok(Self::S3 {
                bucket: bucket.to_owned(),
                prefix: prefix.to_owned(),
                region,
                endpoint,
            })
        } else if trimmed.starts_with("https://") || trimmed.starts_with("http://") {
            Ok(Self::HttpsUrl(trimmed.trim_end_matches('/').to_owned()))
        } else {
            Ok(Self::LocalDir(PathBuf::from(trimmed)))
        }
    }

    /// Canonical string representation suitable for `fleet.toml`.
    pub fn to_uri_string(&self) -> String {
        match self {
            Self::S3 { bucket, prefix, .. } => {
                if prefix.is_empty() {
                    format!("s3://{bucket}")
                } else {
                    format!("s3://{bucket}/{prefix}")
                }
            }
            Self::LocalDir(path) => path.display().to_string(),
            Self::HttpsUrl(url) => url.clone(),
        }
    }

    /// Object key prefix for `(version, arch)` under S3 or URL path.
    pub fn release_subpath(&self, version: &str, arch: &str) -> String {
        match self {
            Self::S3 { prefix, .. } => {
                if prefix.is_empty() {
                    format!("releases/{version}/{arch}")
                } else {
                    format!("{prefix}/releases/{version}/{arch}")
                }
            }
            Self::LocalDir(_) | Self::HttpsUrl(_) => format!("releases/{version}/{arch}"),
        }
    }
}

/// Validate that `arch` is a supported release architecture (`x86_64` or `arm64`).
pub fn validate_arch(arch: &str) -> Result<(), String> {
    if SUPPORTED_ARCHES.contains(&arch) {
        Ok(())
    } else {
        Err(format!(
            "unsupported release arch `{arch}` (expected `x86_64` or `arm64`)"
        ))
    }
}

/// Normalize Rust/uname architecture strings (`aarch64` -> `arm64`, `amd64` -> `x86_64`).
pub fn normalize_arch(raw: &str) -> Result<&'static str, String> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "x86_64" | "amd64" => Ok("x86_64"),
        "arm64" | "aarch64" => Ok("arm64"),
        other => Err(format!(
            "unsupported architecture `{other}` (expected `x86_64` or `arm64`)"
        )),
    }
}

fn validate_sha256_hex(s: &str) -> Result<(), String> {
    if s.len() != 64 || !s.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(format!("invalid SHA-256 hex digest `{s}`"));
    }
    Ok(())
}

fn req_str(obj: &JsonObject, key: &str) -> Result<String, String> {
    obj.get(key)
        .and_then(JsonValue::as_str)
        .map(str::to_owned)
        .ok_or_else(|| format!("missing string field `{key}`"))
}
