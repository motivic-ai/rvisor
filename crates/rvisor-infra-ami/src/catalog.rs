//! Offline Machine Catalog JSON import/export & validation, plus Ed25519-signed AMI artifact
//! bundles and the atomic AMI rollout admission gate.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::{self, Write as _};
use std::str::FromStr;

use ring::rand::SystemRandom;
use ring::signature::{ED25519, Ed25519KeyPair, KeyPair, UnparsedPublicKey};

use crate::hillclimb::{HillclimbError, HillclimbPolicy, HillclimbVerdict, evaluate_ami_candidate};
use crate::manifest::{AmiManifest, AmiManifestError, BootStageBudget, BootTrace};
use crate::registry::{
    ARCH_AARCH64, ARCH_X86_64, CloudProvider, MachineCatalogEntry, MachineProfile, MachineRegistry,
    NumaGeometry, RegistryError, cpu_caps,
};
use crate::version::{BinaryVersion, VersionRolloutWindow, VersionSkewError};

/// Supported schema version for [`MachineCatalogSnapshot`] JSON serialization.
pub const CATALOG_SCHEMA_VERSION: u32 = 1;

/// Maximum accepted byte length for [`MachineCatalogSnapshot::from_json`] inputs (4 MiB).
pub const MAX_CATALOG_JSON_BYTES: usize = 4 * 1024 * 1024;

/// Maximum number of profiles allowed in a single [`MachineCatalogSnapshot`].
pub const MAX_CATALOG_PROFILES: usize = 16_384;

/// Minimum allowed RAM per machine profile in MiB.
pub const MIN_MEMORY_MIB: u64 = 256;

/// Maximum JSON nesting depth accepted by the bounded catalog parser.
const MAX_JSON_DEPTH: usize = 16;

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

/// Validate a single [`MachineCatalogEntry`] for structural, NUMA, GPU, and strict arch-specific
/// `cpu_caps` hygiene.
pub fn validate_profile(entry: &MachineCatalogEntry) -> Result<(), CatalogError> {
    let p = &entry.profile;
    let mt = p.machine_type.as_str();
    let err = |reason| CatalogError::InvalidProfile {
        machine_type: mt.to_owned(),
        reason,
    };

    if mt.trim().is_empty() {
        return Err(err("machine_type must not be empty"));
    }
    if p.arch != ARCH_X86_64 && p.arch != ARCH_AARCH64 {
        return Err(err("arch must be 'x86_64' or 'aarch64'"));
    }
    if p.cpu_millis < 1000 || !p.cpu_millis.is_multiple_of(1000) {
        return Err(err("cpu_millis must be a positive multiple of 1000"));
    }
    if p.ram_mib < MIN_MEMORY_MIB {
        return Err(err("ram_mib must be at least 256 MiB"));
    }
    if p.disk_mib == 0 {
        return Err(err("disk_mib must be greater than zero"));
    }
    if !p.cpu_perf_score.is_finite() || p.cpu_perf_score <= 0.0 {
        return Err(err("cpu_perf_score must be finite and positive"));
    }
    if p.numa_nodes == 0 {
        return Err(err("numa_nodes must be at least 1"));
    }
    if entry.numa_topology.nodes != p.numa_nodes {
        return Err(err("numa_topology.nodes must match profile.numa_nodes"));
    }
    if entry.numa_topology.cores_per_node == 0 || entry.numa_topology.ram_mib_per_node == 0 {
        return Err(err("numa_topology per-node cores and RAM must be positive"));
    }
    if entry.numa_topology.chiplets_per_node == 0 || entry.chiplet_count == 0 {
        return Err(err("chiplet counts must be at least 1"));
    }

    let vcpus = p.vcpus();
    let nodes_u32 = u32::from(entry.numa_topology.nodes);
    if !vcpus.is_multiple_of(nodes_u32)
        || nodes_u32.checked_mul(u32::from(entry.numa_topology.cores_per_node)) != Some(vcpus)
    {
        return Err(err(
            "numa_topology.nodes * cores_per_node must equal profile vcpus",
        ));
    }
    if u64::from(entry.numa_topology.nodes).checked_mul(entry.numa_topology.ram_mib_per_node)
        != Some(p.ram_mib)
    {
        return Err(err(
            "numa_topology.nodes * ram_mib_per_node must equal profile ram_mib",
        ));
    }
    if entry.numa_topology.total_chiplets() != entry.chiplet_count {
        return Err(err(
            "numa_topology.nodes * chiplets_per_node must equal chiplet_count",
        ));
    }
    if entry.cpu_class.trim().is_empty() {
        return Err(err("cpu_class must not be empty"));
    }

    match (&p.gpu_kind, p.gpu_count) {
        (Some(kind), count) if kind.trim().is_empty() || count == 0 => {
            return Err(err("gpu_kind requires non-empty name and gpu_count > 0"));
        }
        (None, count) if count > 0 => {
            return Err(err("gpu_count > 0 requires gpu_kind"));
        }
        _ => {}
    }

    validate_cpu_caps_for_arch(mt, &p.arch, entry.cpu_caps_mask)?;

    Ok(())
}

/// Enforce strict architecture isolation and known-bit hygiene for `cpu_caps_mask`.
fn validate_cpu_caps_for_arch(
    machine_type: &str,
    arch: &str,
    mask: u64,
) -> Result<(), CatalogError> {
    const LOWER_32: u64 = 0x0000_0000_FFFF_FFFF;
    const UPPER_32: u64 = 0xFFFF_FFFF_0000_0000;

    match arch {
        ARCH_X86_64 => {
            let cross_arch = mask & UPPER_32;
            if cross_arch != 0 {
                return Err(CatalogError::CrossArchCpuCaps {
                    machine_type: machine_type.to_owned(),
                    arch: arch.to_owned(),
                    unexpected_bits: cross_arch,
                });
            }
            let unknown = mask & !KNOWN_X86_CPU_CAPS_MASK;
            if unknown != 0 {
                return Err(CatalogError::UnknownCpuCapsBits {
                    machine_type: machine_type.to_owned(),
                    arch: arch.to_owned(),
                    unknown_bits: unknown,
                });
            }
        }
        ARCH_AARCH64 => {
            let cross_arch = mask & LOWER_32;
            if cross_arch != 0 {
                return Err(CatalogError::CrossArchCpuCaps {
                    machine_type: machine_type.to_owned(),
                    arch: arch.to_owned(),
                    unexpected_bits: cross_arch,
                });
            }
            let unknown = mask & !KNOWN_ARM64_CPU_CAPS_MASK;
            if unknown != 0 {
                return Err(CatalogError::UnknownCpuCapsBits {
                    machine_type: machine_type.to_owned(),
                    arch: arch.to_owned(),
                    unknown_bits: unknown,
                });
            }
        }
        _ => {
            return Err(CatalogError::InvalidProfile {
                machine_type: machine_type.to_owned(),
                reason: "arch must be 'x86_64' or 'aarch64'",
            });
        }
    }

    Ok(())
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
        if self.schema_version != CATALOG_SCHEMA_VERSION {
            return Err(CatalogError::UnsupportedSchemaVersion {
                expected: CATALOG_SCHEMA_VERSION,
                observed: self.schema_version,
            });
        }
        if self.profiles.is_empty() {
            return Err(CatalogError::EmptyCatalog);
        }
        if self.profiles.len() > MAX_CATALOG_PROFILES {
            return Err(CatalogError::TooManyProfiles {
                count: self.profiles.len(),
                max: MAX_CATALOG_PROFILES,
            });
        }

        let mut seen_machine_types = BTreeSet::new();
        for entry in &self.profiles {
            validate_profile(entry)?;
            if !seen_machine_types.insert(entry.profile.machine_type.as_str()) {
                return Err(CatalogError::DuplicateMachineType {
                    provider: entry.provider,
                    machine_type: entry.profile.machine_type.clone(),
                });
            }
        }

        Ok(())
    }

    /// Serialize this snapshot into deterministic, sorted-key canonical JSON.
    ///
    /// Profiles are emitted in deterministic `(machine_type, provider)` order and every JSON
    /// object emits its keys in ASCII lexicographical order.
    pub fn to_canonical_json(&self) -> String {
        let mut sorted: Vec<&MachineCatalogEntry> = self.profiles.iter().collect();
        sorted.sort_by(|a, b| {
            a.profile
                .machine_type
                .cmp(&b.profile.machine_type)
                .then_with(|| a.provider.cmp(&b.provider))
        });

        let mut out = String::with_capacity(256 + sorted.len() * 384);
        out.push_str("{\"generated_at_unix_secs\":");
        let _ = write!(out, "{}", self.generated_at_unix_secs);
        out.push_str(",\"profiles\":[");

        for (idx, entry) in sorted.iter().enumerate() {
            if idx > 0 {
                out.push(',');
            }
            write_catalog_entry_json(&mut out, entry);
        }

        out.push_str("],\"schema_version\":");
        let _ = write!(out, "{}", self.schema_version);
        out.push('}');
        out
    }

    /// Parse and validate a [`MachineCatalogSnapshot`] from canonical or pretty-printed JSON.
    ///
    /// Rejects inputs exceeding [`MAX_CATALOG_JSON_BYTES`], malformed JSON, duplicate object keys,
    /// unknown fields, and any profile failing [`Self::validate`].
    pub fn from_json(input: &str) -> Result<Self, CatalogError> {
        if input.len() > MAX_CATALOG_JSON_BYTES {
            return Err(CatalogError::InputTooLarge {
                bytes: input.len(),
                max_bytes: MAX_CATALOG_JSON_BYTES,
            });
        }
        let mut parser = JsonParser::new(input);
        let root = parser.parse_value(0)?;
        parser.skip_ws();
        if !parser.is_eof() {
            return Err(parser.err("unexpected trailing content after JSON root"));
        }

        let snapshot = decode_snapshot(root)?;
        snapshot.validate()?;
        Ok(snapshot)
    }

    /// Validate and convert this snapshot into a frozen [`MachineRegistry`].
    pub fn into_registry(self) -> Result<MachineRegistry, CatalogError> {
        self.validate()?;
        MachineRegistry::new(self.profiles).map_err(CatalogError::Registry)
    }
}

fn write_catalog_entry_json(out: &mut String, entry: &MachineCatalogEntry) {
    let p = &entry.profile;
    out.push('{');

    out.push_str("\"arch\":");
    write_json_str(out, &p.arch);

    out.push_str(",\"chiplet_count\":");
    let _ = write!(out, "{}", entry.chiplet_count);

    out.push_str(",\"cpu_caps_mask\":");
    let _ = write!(out, "{}", entry.cpu_caps_mask);

    out.push_str(",\"cpu_class\":");
    write_json_str(out, &entry.cpu_class);

    out.push_str(",\"cpu_millis\":");
    let _ = write!(out, "{}", p.cpu_millis);

    out.push_str(",\"cpu_perf_score\":");
    write_json_f32(out, p.cpu_perf_score);

    out.push_str(",\"disk_mib\":");
    let _ = write!(out, "{}", p.disk_mib);

    out.push_str(",\"gpu_count\":");
    let _ = write!(out, "{}", p.gpu_count);

    out.push_str(",\"gpu_kind\":");
    match &p.gpu_kind {
        Some(kind) => write_json_str(out, kind),
        None => out.push_str("null"),
    }

    out.push_str(",\"hourly_on_demand_millicents\":");
    let _ = write!(out, "{}", entry.hourly_on_demand_millicents);

    out.push_str(",\"hourly_spot_millicents\":");
    let _ = write!(out, "{}", entry.hourly_spot_millicents);

    out.push_str(",\"machine_type\":");
    write_json_str(out, &p.machine_type);

    out.push_str(",\"numa_nodes\":");
    let _ = write!(out, "{}", p.numa_nodes);

    out.push_str(",\"numa_topology\":{\"chiplets_per_node\":");
    let _ = write!(out, "{}", entry.numa_topology.chiplets_per_node);
    out.push_str(",\"cores_per_node\":");
    let _ = write!(out, "{}", entry.numa_topology.cores_per_node);
    out.push_str(",\"nodes\":");
    let _ = write!(out, "{}", entry.numa_topology.nodes);
    out.push_str(",\"ram_mib_per_node\":");
    let _ = write!(out, "{}", entry.numa_topology.ram_mib_per_node);
    out.push('}');

    out.push_str(",\"provider\":");
    write_json_str(out, entry.provider.as_str());

    out.push_str(",\"ram_mib\":");
    let _ = write!(out, "{}", p.ram_mib);

    out.push_str(",\"sensitive_pool_eligible\":");
    out.push_str(if entry.sensitive_pool_eligible {
        "true"
    } else {
        "false"
    });

    out.push('}');
}

fn write_json_str(out: &mut String, s: &str) {
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\u{08}' => out.push_str("\\b"),
            '\u{0C}' => out.push_str("\\f"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

fn write_json_f32(out: &mut String, v: f32) {
    if !v.is_finite() {
        out.push_str("null");
        return;
    }
    let formatted = v.to_string();
    out.push_str(&formatted);
    if !formatted.contains('.') && !formatted.contains('e') && !formatted.contains('E') {
        out.push_str(".0");
    }
}

// ============================================================================
// Bounded stdlib JSON parser (no external dependencies)
// ============================================================================

#[derive(Debug)]
enum JsonValue {
    Null,
    Bool(bool),
    Number(String),
    String(String),
    Array(Vec<JsonValue>),
    Object(BTreeMap<String, JsonValue>),
}

struct JsonParser<'a> {
    src: &'a str,
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> JsonParser<'a> {
    fn new(src: &'a str) -> Self {
        Self {
            src,
            bytes: src.as_bytes(),
            pos: 0,
        }
    }

    fn is_eof(&self) -> bool {
        self.pos >= self.bytes.len()
    }

    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    fn err(&self, detail: impl Into<String>) -> CatalogError {
        CatalogError::JsonParse {
            offset: self.pos,
            detail: detail.into(),
        }
    }

    fn skip_ws(&mut self) {
        while let Some(b) = self.peek() {
            if matches!(b, b' ' | b'\t' | b'\n' | b'\r') {
                self.pos += 1;
            } else {
                break;
            }
        }
    }

    fn parse_value(&mut self, depth: usize) -> Result<JsonValue, CatalogError> {
        if depth > MAX_JSON_DEPTH {
            return Err(self.err("JSON nesting depth exceeded"));
        }
        self.skip_ws();
        let Some(b) = self.peek() else {
            return Err(self.err("unexpected end of JSON input"));
        };
        match b {
            b'{' => self.parse_object(depth + 1),
            b'[' => self.parse_array(depth + 1),
            b'"' => self.parse_string().map(JsonValue::String),
            b't' => self.expect_literal(b"true", JsonValue::Bool(true)),
            b'f' => self.expect_literal(b"false", JsonValue::Bool(false)),
            b'n' => self.expect_literal(b"null", JsonValue::Null),
            b'-' | b'0'..=b'9' => self.parse_number().map(JsonValue::Number),
            other => Err(self.err(format!("unexpected byte 0x{other:02x}"))),
        }
    }

    fn expect_literal(
        &mut self,
        expected: &[u8],
        value: JsonValue,
    ) -> Result<JsonValue, CatalogError> {
        if self.bytes[self.pos..].starts_with(expected) {
            self.pos += expected.len();
            Ok(value)
        } else {
            Err(self.err("invalid JSON literal"))
        }
    }

    fn parse_object(&mut self, depth: usize) -> Result<JsonValue, CatalogError> {
        self.pos += 1; // '{'
        self.skip_ws();
        let mut map = BTreeMap::new();
        if self.peek() == Some(b'}') {
            self.pos += 1;
            return Ok(JsonValue::Object(map));
        }

        loop {
            self.skip_ws();
            if self.peek() != Some(b'"') {
                return Err(self.err("expected object key string"));
            }
            let key_offset = self.pos;
            let key = self.parse_string()?;
            self.skip_ws();
            if self.peek() != Some(b':') {
                return Err(self.err("expected ':' after object key"));
            }
            self.pos += 1;
            let val = self.parse_value(depth)?;
            if map.insert(key.clone(), val).is_some() {
                return Err(CatalogError::JsonParse {
                    offset: key_offset,
                    detail: format!("duplicate JSON object key '{key}'"),
                });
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
                _ => return Err(self.err("expected ',' or '}' in JSON object")),
            }
        }
    }

    fn parse_array(&mut self, depth: usize) -> Result<JsonValue, CatalogError> {
        self.pos += 1; // '['
        self.skip_ws();
        let mut items = Vec::new();
        if self.peek() == Some(b']') {
            self.pos += 1;
            return Ok(JsonValue::Array(items));
        }

        loop {
            if items.len() >= MAX_CATALOG_PROFILES {
                return Err(self.err(format!(
                    "JSON array length exceeds maximum of {MAX_CATALOG_PROFILES}"
                )));
            }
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
                _ => return Err(self.err("expected ',' or ']' in JSON array")),
            }
        }
    }

    fn parse_string(&mut self) -> Result<String, CatalogError> {
        self.pos += 1; // opening '"'
        let mut out = String::new();
        while let Some(b) = self.peek() {
            match b {
                b'"' => {
                    self.pos += 1;
                    return Ok(out);
                }
                b'\\' => {
                    self.pos += 1;
                    let Some(esc) = self.peek() else {
                        return Err(self.err("unterminated escape sequence"));
                    };
                    self.pos += 1;
                    match esc {
                        b'"' => out.push('"'),
                        b'\\' => out.push('\\'),
                        b'/' => out.push('/'),
                        b'b' => out.push('\u{08}'),
                        b'f' => out.push('\u{0C}'),
                        b'n' => out.push('\n'),
                        b'r' => out.push('\r'),
                        b't' => out.push('\t'),
                        b'u' => {
                            let code = self.parse_hex4()?;
                            let ch = if (0xD800..=0xDBFF).contains(&code) {
                                // High surrogate: must be followed by \uXXXX low surrogate.
                                if !self.bytes[self.pos..].starts_with(b"\\u") {
                                    return Err(self.err("unpaired UTF-16 high surrogate"));
                                }
                                self.pos += 2;
                                let low = self.parse_hex4()?;
                                if !(0xDC00..=0xDFFF).contains(&low) {
                                    return Err(self.err("invalid UTF-16 low surrogate"));
                                }
                                let combined = 0x10000
                                    + (((u32::from(code) - 0xD800) << 10)
                                        | (u32::from(low) - 0xDC00));
                                char::from_u32(combined)
                                    .ok_or_else(|| self.err("invalid unicode scalar"))?
                            } else {
                                char::from_u32(u32::from(code))
                                    .ok_or_else(|| self.err("invalid unicode scalar"))?
                            };
                            out.push(ch);
                        }
                        _ => return Err(self.err("invalid escape sequence in JSON string")),
                    }
                }
                0x00..=0x1F => {
                    return Err(self.err("unescaped control character in JSON string"));
                }
                _ => {
                    let rest = &self.src[self.pos..];
                    let Some(ch) = rest.chars().next() else {
                        return Err(self.err("unterminated JSON string"));
                    };
                    out.push(ch);
                    self.pos += ch.len_utf8();
                }
            }
        }
        Err(self.err("unterminated JSON string"))
    }

    fn parse_hex4(&mut self) -> Result<u16, CatalogError> {
        if self.pos + 4 > self.bytes.len() {
            return Err(self.err("truncated \\uXXXX escape"));
        }
        let hex = &self.src[self.pos..self.pos + 4];
        if !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(self.err("invalid hex digit in \\uXXXX escape"));
        }
        self.pos += 4;
        u16::from_str_radix(hex, 16).map_err(|_| self.err("invalid \\uXXXX value"))
    }

    fn parse_number(&mut self) -> Result<String, CatalogError> {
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
            _ => return Err(self.err("invalid JSON number")),
        }

        if self.peek() == Some(b'.') {
            self.pos += 1;
            if !matches!(self.peek(), Some(b'0'..=b'9')) {
                return Err(self.err("missing fractional digits in JSON number"));
            }
            while matches!(self.peek(), Some(b'0'..=b'9')) {
                self.pos += 1;
            }
        }

        if matches!(self.peek(), Some(b'e' | b'E')) {
            self.pos += 1;
            if matches!(self.peek(), Some(b'+' | b'-')) {
                self.pos += 1;
            }
            if !matches!(self.peek(), Some(b'0'..=b'9')) {
                return Err(self.err("missing exponent digits in JSON number"));
            }
            while matches!(self.peek(), Some(b'0'..=b'9')) {
                self.pos += 1;
            }
        }

        Ok(self.src[start..self.pos].to_owned())
    }
}

fn decode_snapshot(root: JsonValue) -> Result<MachineCatalogSnapshot, CatalogError> {
    let mut obj = expect_object(root, "root")?;
    let schema_version = take_u32(&mut obj, "schema_version")?;
    let generated_at_unix_secs = take_u64(&mut obj, "generated_at_unix_secs")?;
    let profiles_val = take_required(&mut obj, "profiles")?;
    reject_unknown_fields(&obj, "root")?;

    let JsonValue::Array(items) = profiles_val else {
        return Err(json_schema_err("field 'profiles' must be an array"));
    };

    let mut profiles = Vec::with_capacity(items.len());
    for item in items {
        profiles.push(decode_catalog_entry(item)?);
    }

    Ok(MachineCatalogSnapshot {
        schema_version,
        generated_at_unix_secs,
        profiles,
    })
}

fn decode_catalog_entry(val: JsonValue) -> Result<MachineCatalogEntry, CatalogError> {
    let mut obj = expect_object(val, "profile")?;

    let machine_type = take_string(&mut obj, "machine_type")?;
    let arch = take_string(&mut obj, "arch")?;
    let cpu_millis = take_u32(&mut obj, "cpu_millis")?;
    let ram_mib = take_u64(&mut obj, "ram_mib")?;
    let disk_mib = take_u64(&mut obj, "disk_mib")?;
    let cpu_perf_score = take_f32(&mut obj, "cpu_perf_score")?;
    let numa_nodes = take_u16(&mut obj, "numa_nodes")?;
    let gpu_kind = take_optional_string(&mut obj, "gpu_kind")?;
    let gpu_count = take_u16(&mut obj, "gpu_count")?;

    let provider_str = take_string(&mut obj, "provider")?;
    let provider = CloudProvider::from_str(&provider_str).map_err(CatalogError::Registry)?;
    let cpu_class = take_string(&mut obj, "cpu_class")?;
    let cpu_caps_mask = take_u64(&mut obj, "cpu_caps_mask")?;

    let numa_val = take_required(&mut obj, "numa_topology")?;
    let numa_topology = decode_numa_geometry(numa_val)?;

    let chiplet_count = take_u16(&mut obj, "chiplet_count")?;
    let sensitive_pool_eligible = take_bool(&mut obj, "sensitive_pool_eligible")?;
    let hourly_on_demand_millicents = take_u64(&mut obj, "hourly_on_demand_millicents")?;
    let hourly_spot_millicents = take_u64(&mut obj, "hourly_spot_millicents")?;

    reject_unknown_fields(&obj, "profile")?;

    Ok(MachineCatalogEntry {
        profile: MachineProfile {
            machine_type,
            arch,
            cpu_millis,
            ram_mib,
            disk_mib,
            cpu_perf_score,
            numa_nodes,
            gpu_kind,
            gpu_count,
        },
        provider,
        cpu_class,
        cpu_caps_mask,
        numa_topology,
        chiplet_count,
        sensitive_pool_eligible,
        hourly_on_demand_millicents,
        hourly_spot_millicents,
    })
}

fn decode_numa_geometry(val: JsonValue) -> Result<NumaGeometry, CatalogError> {
    let mut obj = expect_object(val, "numa_topology")?;
    let nodes = take_u16(&mut obj, "nodes")?;
    let cores_per_node = take_u16(&mut obj, "cores_per_node")?;
    let ram_mib_per_node = take_u64(&mut obj, "ram_mib_per_node")?;
    let chiplets_per_node = take_u16(&mut obj, "chiplets_per_node")?;
    reject_unknown_fields(&obj, "numa_topology")?;

    Ok(NumaGeometry {
        nodes,
        cores_per_node,
        ram_mib_per_node,
        chiplets_per_node,
    })
}

fn json_schema_err(detail: impl Into<String>) -> CatalogError {
    CatalogError::JsonParse {
        offset: 0,
        detail: detail.into(),
    }
}

fn expect_object(
    val: JsonValue,
    context: &str,
) -> Result<BTreeMap<String, JsonValue>, CatalogError> {
    match val {
        JsonValue::Object(map) => Ok(map),
        _ => Err(json_schema_err(format!("{context} must be a JSON object"))),
    }
}

fn take_required(
    obj: &mut BTreeMap<String, JsonValue>,
    field: &str,
) -> Result<JsonValue, CatalogError> {
    obj.remove(field)
        .ok_or_else(|| json_schema_err(format!("missing required field '{field}'")))
}

fn reject_unknown_fields(
    obj: &BTreeMap<String, JsonValue>,
    context: &str,
) -> Result<(), CatalogError> {
    if let Some(key) = obj.keys().next() {
        return Err(json_schema_err(format!(
            "unknown field '{key}' in {context}"
        )));
    }
    Ok(())
}

fn take_string(obj: &mut BTreeMap<String, JsonValue>, field: &str) -> Result<String, CatalogError> {
    match take_required(obj, field)? {
        JsonValue::String(s) => Ok(s),
        _ => Err(json_schema_err(format!("field '{field}' must be a string"))),
    }
}

fn take_optional_string(
    obj: &mut BTreeMap<String, JsonValue>,
    field: &str,
) -> Result<Option<String>, CatalogError> {
    match take_required(obj, field)? {
        JsonValue::Null => Ok(None),
        JsonValue::String(s) => Ok(Some(s)),
        _ => Err(json_schema_err(format!(
            "field '{field}' must be a string or null"
        ))),
    }
}

fn take_bool(obj: &mut BTreeMap<String, JsonValue>, field: &str) -> Result<bool, CatalogError> {
    match take_required(obj, field)? {
        JsonValue::Bool(b) => Ok(b),
        _ => Err(json_schema_err(format!(
            "field '{field}' must be a boolean"
        ))),
    }
}

fn take_u16(obj: &mut BTreeMap<String, JsonValue>, field: &str) -> Result<u16, CatalogError> {
    let raw = take_number_raw(obj, field)?;
    raw.parse::<u16>()
        .map_err(|_| json_schema_err(format!("field '{field}' is not a valid u16: '{raw}'")))
}

fn take_u32(obj: &mut BTreeMap<String, JsonValue>, field: &str) -> Result<u32, CatalogError> {
    let raw = take_number_raw(obj, field)?;
    raw.parse::<u32>()
        .map_err(|_| json_schema_err(format!("field '{field}' is not a valid u32: '{raw}'")))
}

fn take_u64(obj: &mut BTreeMap<String, JsonValue>, field: &str) -> Result<u64, CatalogError> {
    let raw = take_number_raw(obj, field)?;
    raw.parse::<u64>()
        .map_err(|_| json_schema_err(format!("field '{field}' is not a valid u64: '{raw}'")))
}

fn take_f32(obj: &mut BTreeMap<String, JsonValue>, field: &str) -> Result<f32, CatalogError> {
    let raw = take_number_raw(obj, field)?;
    let parsed = raw
        .parse::<f32>()
        .map_err(|_| json_schema_err(format!("field '{field}' is not a valid f32: '{raw}'")))?;
    if !parsed.is_finite() {
        return Err(json_schema_err(format!(
            "field '{field}' must be finite: '{raw}'"
        )));
    }
    Ok(parsed)
}

fn take_number_raw(
    obj: &mut BTreeMap<String, JsonValue>,
    field: &str,
) -> Result<String, CatalogError> {
    match take_required(obj, field)? {
        JsonValue::Number(raw) => Ok(raw),
        _ => Err(json_schema_err(format!("field '{field}' must be a number"))),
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

#[cfg(test)]
mod tests {
    use super::*;

    /// Lock exact `cpu_caps::ARM64_*` bit positions so they remain aligned with
    /// `rvisor-kernel-platform::arm64_ami_cpu_caps_mask` (#976).
    #[test]
    fn arm64_cpu_caps_bit_positions_locked() {
        assert_eq!(cpu_caps::ARM64_NEON, 1 << 32);
        assert_eq!(cpu_caps::ARM64_CRYPTO_AES, 1 << 33);
        assert_eq!(cpu_caps::ARM64_LSE, 1 << 34);
        assert_eq!(cpu_caps::ARM64_DOTPROD, 1 << 35);
        assert_eq!(cpu_caps::ARM64_BF16, 1 << 36);
        assert_eq!(cpu_caps::ARM64_SVE, 1 << 37);
        assert_eq!(cpu_caps::ARM64_SVE2, 1 << 38);

        assert_eq!(
            KNOWN_ARM64_CPU_CAPS_MASK,
            (1 << 32) | (1 << 33) | (1 << 34) | (1 << 35) | (1 << 36) | (1 << 37) | (1 << 38)
        );
        assert_eq!(KNOWN_X86_CPU_CAPS_MASK, 0x0000_0000_0000_00FF);
        assert_eq!(KNOWN_X86_CPU_CAPS_MASK & KNOWN_ARM64_CPU_CAPS_MASK, 0);
    }

    #[test]
    fn signer_key_debug_redacts_private_material() {
        let signer = AmiSignerKey::generate_ephemeral("ami-release-key-1").expect("ephemeral key");
        let dbg = format!("{signer:?}");
        assert!(dbg.contains("ami-release-key-1"));
        assert!(dbg.contains("<redacted>"));
    }

    #[test]
    fn json_parser_rejects_oversized_and_malformed_inputs() {
        let huge = " ".repeat(MAX_CATALOG_JSON_BYTES + 1);
        assert!(matches!(
            MachineCatalogSnapshot::from_json(&huge),
            Err(CatalogError::InputTooLarge { .. })
        ));

        assert!(matches!(
            MachineCatalogSnapshot::from_json("{"),
            Err(CatalogError::JsonParse { .. })
        ));
        assert!(matches!(
            MachineCatalogSnapshot::from_json("{\"schema_version\":1,\"schema_version\":1}"),
            Err(CatalogError::JsonParse { .. })
        ));
        assert!(matches!(
            MachineCatalogSnapshot::from_json(
                "{\"schema_version\":1,\"generated_at_unix_secs\":1,\"profiles\":[],\"extra\":true}"
            ),
            Err(CatalogError::JsonParse { .. })
        ));
    }
}
