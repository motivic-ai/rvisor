//! Offline Machine Catalog JSON import/export & validation, plus Ed25519-signed AMI artifact
//! bundles and the atomic AMI rollout admission gate.

mod parse;
mod validate;

#[cfg(test)]
mod tests;

use std::fmt;

use ring::rand::SystemRandom;
use ring::signature::{ED25519, Ed25519KeyPair, KeyPair, UnparsedPublicKey};

use crate::hillclimb::{HillclimbError, HillclimbPolicy, HillclimbVerdict, evaluate_ami_candidate};
use crate::manifest::{AmiManifest, AmiManifestError, BootStageBudget, BootTrace};
use crate::registry::{
    ARCH_AARCH64, ARCH_X86_64, CloudProvider, MachineCatalogEntry, MachineRegistry, RegistryError,
    cpu_caps,
};
use crate::version::{BinaryVersion, VersionRolloutWindow, VersionSkewError};

pub use validate::validate_profile;

/// Supported schema version for [`MachineCatalogSnapshot`] JSON serialization.
pub const CATALOG_SCHEMA_VERSION: u32 = 1;

/// Maximum accepted byte length for [`MachineCatalogSnapshot::from_json`] inputs (4 MiB).
pub const MAX_CATALOG_JSON_BYTES: usize = 4 * 1024 * 1024;

/// Maximum number of profiles allowed in a single [`MachineCatalogSnapshot`].
pub const MAX_CATALOG_PROFILES: usize = 16_384;

/// Minimum allowed RAM per machine profile in MiB.
pub const MIN_MEMORY_MIB: u64 = 256;

/// Domain separation prefix for [`SignedAmiBundle`] Ed25519 signatures.
const AMI_BUNDLE_SIGNATURE_DOMAIN: &[u8] = b"rvisor-ami-bundle-v1\0";

/// Bitmask of all defined x86-64 [`cpu_caps`] flags (bits `0..=7`).
pub const KNOWN_X86_CPU_CAPS_MASK: u64 = cpu_caps::X86_SSE4_2
    | cpu_caps::X86_AES_NI
    | cpu_caps::X86_PCLMULQDQ
    | cpu_caps::X86_AVX2
    | cpu_caps::X86_AVX512F
    | cpu_caps::X86_AVX512_VNNI
    | cpu_caps::X86_AVX512_BF16
    | cpu_caps::X86_AMX_TILE;

/// Bitmask of all defined aarch64 [`cpu_caps`] flags (bits `32..=38`).
pub const KNOWN_ARM64_CPU_CAPS_MASK: u64 = cpu_caps::ARM64_NEON
    | cpu_caps::ARM64_CRYPTO_AES
    | cpu_caps::ARM64_LSE
    | cpu_caps::ARM64_DOTPROD
    | cpu_caps::ARM64_BF16
    | cpu_caps::ARM64_SVE
    | cpu_caps::ARM64_SVE2;

/// Versioned offline snapshot of the frozen Machine Catalog suitable for deterministic JSON
/// export, import, and validation.
#[derive(Debug, Clone, PartialEq)]
pub struct MachineCatalogSnapshot {
    /// Snapshot schema version (must equal [`CATALOG_SCHEMA_VERSION`]).
    pub schema_version: u32,
    /// Unix timestamp (seconds) when this snapshot was generated.
    pub generated_at_unix_secs: u64,
    /// Full catalog entries included in this snapshot.
    pub profiles: Vec<MachineCatalogEntry>,
}

/// Error returned when validating, parsing, or importing a [`MachineCatalogSnapshot`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CatalogError {
    /// Snapshot schema version did not match [`CATALOG_SCHEMA_VERSION`].
    UnsupportedSchemaVersion { expected: u32, observed: u32 },
    /// Snapshot contained zero profiles.
    EmptyCatalog,
    /// Snapshot exceeded [`MAX_CATALOG_PROFILES`].
    TooManyProfiles { count: usize, max: usize },
    /// Two entries declared the same `machine_type` (or `(provider, machine_type)` key).
    DuplicateMachineType {
        provider: CloudProvider,
        machine_type: String,
    },
    /// A catalog entry violated a structural or topology invariant.
    InvalidProfile {
        machine_type: String,
        reason: &'static str,
    },
    /// A catalog entry set `cpu_caps_mask` bits belonging to a different architecture.
    CrossArchCpuCaps {
        machine_type: String,
        arch: String,
        unexpected_bits: u64,
    },
    /// A catalog entry set undefined `cpu_caps_mask` bits outside the known ISA mask.
    UnknownCpuCapsBits {
        machine_type: String,
        arch: String,
        unknown_bits: u64,
    },
    /// JSON input exceeded [`MAX_CATALOG_JSON_BYTES`].
    InputTooLarge { bytes: usize, max_bytes: usize },
    /// JSON syntax or schema parsing failed.
    JsonParse { offset: usize, detail: String },
    /// Constructing a [`MachineRegistry`] from the validated snapshot failed.
    Registry(RegistryError),
}

impl fmt::Display for CatalogError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnsupportedSchemaVersion { expected, observed } => write!(
                f,
                "unsupported machine catalog schema_version {observed} (expected {expected})"
            ),
            Self::EmptyCatalog => f.write_str("machine catalog snapshot must not be empty"),
            Self::TooManyProfiles { count, max } => {
                write!(f, "machine catalog has {count} profiles (max {max})")
            }
            Self::DuplicateMachineType {
                provider,
                machine_type,
            } => write!(
                f,
                "duplicate machine catalog entry '{machine_type}' (provider '{provider}')"
            ),
            Self::InvalidProfile {
                machine_type,
                reason,
            } => write!(f, "invalid machine profile '{machine_type}': {reason}"),
            Self::CrossArchCpuCaps {
                machine_type,
                arch,
                unexpected_bits,
            } => write!(
                f,
                "machine profile '{machine_type}' ({arch}) sets cross-arch cpu_caps bits 0x{unexpected_bits:016x}"
            ),
            Self::UnknownCpuCapsBits {
                machine_type,
                arch,
                unknown_bits,
            } => write!(
                f,
                "machine profile '{machine_type}' ({arch}) sets unknown cpu_caps bits 0x{unknown_bits:016x}"
            ),
            Self::InputTooLarge { bytes, max_bytes } => write!(
                f,
                "catalog JSON input size {bytes} bytes exceeds limit of {max_bytes} bytes"
            ),
            Self::JsonParse { offset, detail } => {
                write!(f, "catalog JSON parse error at byte {offset}: {detail}")
            }
            Self::Registry(err) => write!(f, "machine registry construction failed: {err}"),
        }
    }
}

impl std::error::Error for CatalogError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Registry(err) => Some(err),
            _ => None,
        }
    }
}

impl MachineCatalogSnapshot {
    /// Construct a snapshot from an existing [`MachineRegistry`].
    pub fn from_registry(registry: &MachineRegistry, generated_at_unix_secs: u64) -> Self {
        Self {
            schema_version: CATALOG_SCHEMA_VERSION,
            generated_at_unix_secs,
            profiles: registry.entries().cloned().collect(),
        }
    }

    /// Validate schema version, profile count, key uniqueness, and every individual profile.
    pub fn validate(&self) -> Result<(), CatalogError> {
        validate::validate_snapshot(self)
    }

    /// Serialize this snapshot into deterministic, sorted-key canonical JSON.
    ///
    /// Profiles are emitted in deterministic `(machine_type, provider)` order and every JSON
    /// object emits its keys in ASCII lexicographical order.
    pub fn to_canonical_json(&self) -> String {
        parse::to_canonical_json(self)
    }

    /// Parse and validate a [`MachineCatalogSnapshot`] from canonical or pretty-printed JSON.
    ///
    /// Rejects inputs exceeding [`MAX_CATALOG_JSON_BYTES`], malformed JSON, unknown fields, and
    /// any profile failing [`Self::validate`].
    pub fn from_json(input: &str) -> Result<Self, CatalogError> {
        let snapshot = parse::from_json_unvalidated(input)?;
        snapshot.validate()?;
        Ok(snapshot)
    }

    /// Validate and convert this snapshot into a frozen [`MachineRegistry`].
    pub fn into_registry(self) -> Result<MachineRegistry, CatalogError> {
        self.validate()?;
        MachineRegistry::new(self.profiles).map_err(CatalogError::Registry)
    }
}

// ============================================================================
// Signed AMI Artifact Bundle & Atomic Rollout Admission Gate
// ============================================================================

/// Error returned by AMI bundle signing, verification, or rollout admission.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AmiGateError {
    /// Generating or loading an Ed25519 signing key failed.
    KeyError(String),
    /// Signer key identifier was empty or whitespace-only.
    EmptyKeyId,
    /// Underlying [`AmiManifest`] failed validation.
    InvalidManifest(AmiManifestError),
    /// Bundle `binary_version` was invalid (`v0`).
    InvalidBinaryVersion(BinaryVersion),
    /// Bundle `arch` was unsupported or disagreed with `manifest.arch`.
    InvalidArch {
        bundle_arch: String,
        manifest_arch: String,
    },
    /// `artifact_sha256_hex` was not 64 lowercase hex characters or was all zeroes.
    InvalidArtifactDigest(String),
    /// `signer_key_id` was not present in the configured trusted key set.
    UntrustedSignerKey(String),
    /// Ed25519 signature verification failed (tampered bundle or wrong key).
    InvalidSignature,
    /// Candidate `binary_version` violated the active [`VersionRolloutWindow`].
    VersionSkew(VersionSkewError),
    /// Boot hillclimbing preconditions failed (e.g., empty traces or arch/region mismatch).
    Hillclimb(HillclimbError),
    /// Boot hillclimbing rejected the candidate due to latency regressions or budget violations.
    BootRegression { reasons: Vec<String> },
}

impl fmt::Display for AmiGateError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::KeyError(detail) => write!(f, "AMI signer key error: {detail}"),
            Self::EmptyKeyId => f.write_str("AMI signer key_id must not be empty"),
            Self::InvalidManifest(err) => write!(f, "invalid AMI manifest: {err}"),
            Self::InvalidBinaryVersion(v) => write!(f, "invalid AMI binary version {v}"),
            Self::InvalidArch {
                bundle_arch,
                manifest_arch,
            } => write!(
                f,
                "invalid AMI bundle arch '{bundle_arch}' (manifest arch '{manifest_arch}')"
            ),
            Self::InvalidArtifactDigest(digest) => write!(
                f,
                "invalid AMI artifact SHA-256 hex digest '{digest}' (expected 64 non-zero lowercase hex chars)"
            ),
            Self::UntrustedSignerKey(key_id) => {
                write!(f, "AMI signer key '{key_id}' is not in the trusted key set")
            }
            Self::InvalidSignature => {
                f.write_str("AMI bundle Ed25519 signature verification failed")
            }
            Self::VersionSkew(err) => write!(f, "AMI binary version skew violation: {err}"),
            Self::Hillclimb(err) => write!(f, "AMI boot hillclimbing error: {err}"),
            Self::BootRegression { reasons } => {
                write!(f, "AMI boot regression rejected: {}", reasons.join("; "))
            }
        }
    }
}

impl std::error::Error for AmiGateError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::InvalidManifest(err) => Some(err),
            Self::VersionSkew(err) => Some(err),
            Self::Hillclimb(err) => Some(err),
            _ => None,
        }
    }
}

/// Trusted Ed25519 public key used to verify [`SignedAmiBundle`] signatures.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AmiTrustedKey {
    /// Logical key identifier matching [`SignedAmiBundle::signer_key_id`].
    pub key_id: String,
    /// Raw 32-byte Ed25519 public key.
    pub public_key: [u8; 32],
}

/// Ed25519 PKCS#8 signing keypair for producing [`SignedAmiBundle`] artifacts.
///
/// Private key material is redacted in [`fmt::Debug`].
pub struct AmiSignerKey {
    /// Logical key identifier embedded in signed bundles.
    pub key_id: String,
    key_pair: Ed25519KeyPair,
    public_key: [u8; 32],
}

impl fmt::Debug for AmiSignerKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AmiSignerKey")
            .field("key_id", &self.key_id)
            .field("public_key", &self.public_key)
            .field("private_key", &"<redacted>")
            .finish()
    }
}

impl AmiSignerKey {
    /// Generate a fresh ephemeral Ed25519 signing keypair using the OS CSPRNG.
    pub fn generate_ephemeral(key_id: impl Into<String>) -> Result<Self, AmiGateError> {
        let key_id = key_id.into();
        if key_id.trim().is_empty() {
            return Err(AmiGateError::EmptyKeyId);
        }
        let rng = SystemRandom::new();
        let pkcs8 = Ed25519KeyPair::generate_pkcs8(&rng)
            .map_err(|_| AmiGateError::KeyError("failed to generate Ed25519 PKCS#8 key".into()))?;
        Self::from_pkcs8(key_id, pkcs8.as_ref())
    }

    /// Load an Ed25519 signing keypair from PKCS#8 DER bytes.
    pub fn from_pkcs8(key_id: impl Into<String>, pkcs8_der: &[u8]) -> Result<Self, AmiGateError> {
        let key_id = key_id.into();
        if key_id.trim().is_empty() {
            return Err(AmiGateError::EmptyKeyId);
        }
        let key_pair = Ed25519KeyPair::from_pkcs8(pkcs8_der)
            .map_err(|err| AmiGateError::KeyError(format!("invalid Ed25519 PKCS#8 key: {err}")))?;
        let pub_slice = key_pair.public_key().as_ref();
        let public_key: [u8; 32] = pub_slice.try_into().map_err(|_| {
            AmiGateError::KeyError(format!(
                "unexpected Ed25519 public key length {}",
                pub_slice.len()
            ))
        })?;
        Ok(Self {
            key_id,
            key_pair,
            public_key,
        })
    }

    /// Raw 32-byte Ed25519 public key.
    pub const fn public_key_bytes(&self) -> [u8; 32] {
        self.public_key
    }

    /// Export the corresponding [`AmiTrustedKey`] for verification.
    pub fn trusted_key(&self) -> AmiTrustedKey {
        AmiTrustedKey {
            key_id: self.key_id.clone(),
            public_key: self.public_key,
        }
    }

    fn sign_bytes(&self, payload: &[u8]) -> [u8; 64] {
        let sig = self.key_pair.sign(payload);
        let mut out = [0u8; 64];
        out.copy_from_slice(sig.as_ref());
        out
    }
}

/// Cryptographically signed worker AMI artifact bundle.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SignedAmiBundle {
    /// Immutable AMI manifest describing the baked image.
    pub manifest: AmiManifest,
    /// Release `vN` binary version carried by this AMI bundle.
    pub binary_version: BinaryVersion,
    /// Target CPU architecture (`"x86_64"` or `"aarch64"`).
    pub arch: String,
    /// 64-character lowercase SHA-256 hex digest of the baked AMI artifact.
    pub artifact_sha256_hex: String,
    /// Identifier of the signing key in the trusted key set.
    pub signer_key_id: String,
    /// Unix timestamp (seconds) when the bundle was signed.
    pub signed_at_unix_secs: u64,
    /// Ed25519 signature over domain-separated canonical bundle bytes.
    pub signature: [u8; 64],
}

impl SignedAmiBundle {
    /// Validate bundle fields and sign them with `signer`.
    pub fn sign(
        manifest: AmiManifest,
        binary_version: BinaryVersion,
        arch: impl Into<String>,
        artifact_sha256_hex: impl Into<String>,
        signed_at_unix_secs: u64,
        signer: &AmiSignerKey,
    ) -> Result<Self, AmiGateError> {
        let arch = arch.into();
        let artifact_sha256_hex = artifact_sha256_hex.into();

        validate_bundle_fields(
            &manifest,
            binary_version,
            &arch,
            &artifact_sha256_hex,
            &signer.key_id,
        )?;

        let payload = canonical_bundle_signing_bytes(
            &manifest,
            binary_version,
            &arch,
            &artifact_sha256_hex,
            &signer.key_id,
            signed_at_unix_secs,
        );
        let signature = signer.sign_bytes(&payload);

        Ok(Self {
            manifest,
            binary_version,
            arch,
            artifact_sha256_hex,
            signer_key_id: signer.key_id.clone(),
            signed_at_unix_secs,
            signature,
        })
    }

    /// Verify structural validity and the Ed25519 signature against `trusted_keys`.
    pub fn verify(&self, trusted_keys: &[AmiTrustedKey]) -> Result<(), AmiGateError> {
        validate_bundle_fields(
            &self.manifest,
            self.binary_version,
            &self.arch,
            &self.artifact_sha256_hex,
            &self.signer_key_id,
        )?;

        let Some(trusted) = trusted_keys.iter().find(|k| k.key_id == self.signer_key_id) else {
            return Err(AmiGateError::UntrustedSignerKey(self.signer_key_id.clone()));
        };

        let payload = canonical_bundle_signing_bytes(
            &self.manifest,
            self.binary_version,
            &self.arch,
            &self.artifact_sha256_hex,
            &self.signer_key_id,
            self.signed_at_unix_secs,
        );

        UnparsedPublicKey::new(&ED25519, &trusted.public_key)
            .verify(&payload, &self.signature)
            .map_err(|_| AmiGateError::InvalidSignature)
    }
}

fn validate_bundle_fields(
    manifest: &AmiManifest,
    binary_version: BinaryVersion,
    arch: &str,
    artifact_sha256_hex: &str,
    signer_key_id: &str,
) -> Result<(), AmiGateError> {
    manifest.validate().map_err(AmiGateError::InvalidManifest)?;
    if !binary_version.is_valid() {
        return Err(AmiGateError::InvalidBinaryVersion(binary_version));
    }
    if (arch != ARCH_X86_64 && arch != ARCH_AARCH64) || arch != manifest.arch {
        return Err(AmiGateError::InvalidArch {
            bundle_arch: arch.to_owned(),
            manifest_arch: manifest.arch.clone(),
        });
    }
    if !is_valid_sha256_hex(artifact_sha256_hex) {
        return Err(AmiGateError::InvalidArtifactDigest(
            artifact_sha256_hex.to_owned(),
        ));
    }
    if signer_key_id.trim().is_empty() {
        return Err(AmiGateError::EmptyKeyId);
    }
    Ok(())
}

fn is_valid_sha256_hex(s: &str) -> bool {
    s.len() == 64
        && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
        && s.bytes().any(|b| b != b'0')
}

fn canonical_bundle_signing_bytes(
    manifest: &AmiManifest,
    binary_version: BinaryVersion,
    arch: &str,
    artifact_sha256_hex: &str,
    signer_key_id: &str,
    signed_at_unix_secs: u64,
) -> Vec<u8> {
    let mut out = Vec::with_capacity(
        AMI_BUNDLE_SIGNATURE_DOMAIN.len()
            + 32
            + 8
            + 8
            + arch.len()
            + 8
            + artifact_sha256_hex.len()
            + 8
            + signer_key_id.len()
            + 8,
    );
    out.extend_from_slice(AMI_BUNDLE_SIGNATURE_DOMAIN);
    out.extend_from_slice(&manifest.manifest_digest());
    out.extend_from_slice(&binary_version.raw().to_le_bytes());
    push_len_prefixed(&mut out, arch.as_bytes());
    push_len_prefixed(&mut out, artifact_sha256_hex.as_bytes());
    push_len_prefixed(&mut out, signer_key_id.as_bytes());
    out.extend_from_slice(&signed_at_unix_secs.to_le_bytes());
    out
}

fn push_len_prefixed(out: &mut Vec<u8>, bytes: &[u8]) {
    out.extend_from_slice(&(bytes.len() as u64).to_le_bytes());
    out.extend_from_slice(bytes);
}

/// Decision returned by [`AmiRolloutGate::admit_candidate`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AmiRolloutDecision {
    /// Candidate passed cryptographic signature verification, version rollout window checks, and
    /// boot latency hillclimbing.
    Admitted {
        /// Admitted candidate binary version.
        binary_version: BinaryVersion,
        /// Hillclimbing verdict (`Promote` or `Hold`).
        hillclimb_verdict: HillclimbVerdict,
    },
    /// Candidate was rejected by one of the admission gates.
    Rejected(AmiGateError),
}

impl AmiRolloutDecision {
    /// Returns `true` if the candidate was admitted.
    pub const fn is_admitted(&self) -> bool {
        matches!(self, Self::Admitted { .. })
    }

    /// Returns the rejection reason if this decision is [`Self::Rejected`].
    pub const fn rejection_reason(&self) -> Option<&AmiGateError> {
        match self {
            Self::Admitted { .. } => None,
            Self::Rejected(err) => Some(err),
        }
    }
}

/// Atomic rollout admission gate combining cryptographic authenticity, bounded `vN`/`vN-1`
/// version skew, and launch-to-join boot latency hillclimbing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AmiRolloutGate {
    /// Trusted Ed25519 public keys allowed to sign AMI bundles.
    pub trusted_keys: Vec<AmiTrustedKey>,
    /// Active monotonic binary version rollout window (`vN`/`vN-1`).
    pub rollout_window: VersionRolloutWindow,
    /// Per-stage launch-to-join p95 latency budget.
    pub boot_budget: BootStageBudget,
    /// Regression/improvement thresholds for boot hillclimbing.
    pub hillclimb_policy: HillclimbPolicy,
}

impl AmiRolloutGate {
    /// Construct a new [`AmiRolloutGate`].
    pub const fn new(
        trusted_keys: Vec<AmiTrustedKey>,
        rollout_window: VersionRolloutWindow,
        boot_budget: BootStageBudget,
        hillclimb_policy: HillclimbPolicy,
    ) -> Self {
        Self {
            trusted_keys,
            rollout_window,
            boot_budget,
            hillclimb_policy,
        }
    }

    /// Evaluate a candidate [`SignedAmiBundle`] against all three admission gates:
    ///
    /// 1. [`SignedAmiBundle::verify`] against [`Self::trusted_keys`],
    /// 2. [`VersionRolloutWindow::check`] on `bundle.binary_version`,
    /// 3. [`evaluate_ami_candidate`] comparing `baseline_traces` against `candidate_traces`.
    ///
    /// Returns `Err(AmiGateError)` for invalid evaluation preconditions (for example empty trace
    /// slices or an invalid baseline manifest), `Ok(AmiRolloutDecision::Rejected(_))` when a gate
    /// rejects the candidate, and `Ok(AmiRolloutDecision::Admitted { .. })` when all gates pass.
    pub fn admit_candidate(
        &self,
        bundle: &SignedAmiBundle,
        baseline_manifest: &AmiManifest,
        baseline_traces: &[BootTrace],
        candidate_traces: &[BootTrace],
    ) -> Result<AmiRolloutDecision, AmiGateError> {
        // Gate 1: Cryptographic authenticity & bundle integrity.
        if let Err(err) = bundle.verify(&self.trusted_keys) {
            return Ok(AmiRolloutDecision::Rejected(err));
        }

        // Gate 2: Bounded vN / vN-1 binary version skew.
        if let Err(err) = self.rollout_window.check(bundle.binary_version) {
            return Ok(AmiRolloutDecision::Rejected(AmiGateError::VersionSkew(err)));
        }

        // Gate 3: Launch-to-join boot latency hillclimbing.
        let baseline_summary = BootTrace::summarize(baseline_traces).ok_or(
            AmiGateError::Hillclimb(HillclimbError::EmptyBaselineSummary),
        )?;
        let candidate_summary = BootTrace::summarize(candidate_traces).ok_or(
            AmiGateError::Hillclimb(HillclimbError::EmptyCandidateSummary),
        )?;

        let report = evaluate_ami_candidate(
            baseline_manifest,
            &baseline_summary,
            &bundle.manifest,
            &candidate_summary,
            &self.boot_budget,
            &self.hillclimb_policy,
        )
        .map_err(AmiGateError::Hillclimb)?;

        if report.verdict == HillclimbVerdict::Reject {
            return Ok(AmiRolloutDecision::Rejected(AmiGateError::BootRegression {
                reasons: report.reasons,
            }));
        }

        Ok(AmiRolloutDecision::Admitted {
            binary_version: bundle.binary_version,
            hillclimb_verdict: report.verdict,
        })
    }
}
